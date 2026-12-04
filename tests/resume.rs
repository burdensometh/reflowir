//! End-to-end tests for the durable, resumable multi-step rewrite journal.
//!
//! Each test maps to one acceptance clause of the resume contract:
//! - `full_run_matches_production_engine` / restart tests: continue from the
//!   last *verified* (fully gated) result after a simulated restart.
//! - `only_confirmed_steps_are_resume_points`: a step without completed
//!   behavior comparison has no durable resume state.
//! - `truncated_tail_*` / `corrupt_confirmed_*`: distinguish a torn tail that
//!   rolls back to the last confirmed version from damage to confirmed steps.
//! - `identity_mismatch_*`: changed original function, step order or
//!   verification/comparison contract refuses resume.
//! - `lost_receipt_retry_*`: retrying a committed step only returns the
//!   original report; canonical text and journal bytes stay unchanged.
//! - `session_service_*` / `cli_*`: the same guarantees through the service
//!   `Session` protocol and the operations CLI.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use reflowir::compare::ComparisonOptions;
use reflowir::ir::Function;
use reflowir::parse::parse_program;
use reflowir::rewrite::{Pass, PassContext, PassError};
use reflowir::service::{ProtocolError, Request, Response, Session};
use reflowir::verify::VerificationOptions;
use reflowir::{
    builtin_pass, standard_steps, IdentityMismatch, JobSpec, PassBuilder, ResumableJob,
    ResumeError, StepSpec,
};

const DEMO: &str = include_str!("../examples/resume-demo.rir");
const DIAMOND: &str = include_str!("../examples/diamond.rir");
const JOB_ID: &str = "resume-contract-job";

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "reflowir-resume-{label}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn function_from(source: &str, name: &str) -> Function {
    parse_program(source)
        .unwrap_or_else(|errors| panic!("parse failed: {errors:?}"))
        .functions
        .into_iter()
        .find(|function| function.name == name)
        .expect("named function")
}

fn demo_function() -> Function {
    function_from(DEMO, "main")
}

fn diamond_function() -> Function {
    function_from(DIAMOND, "main")
}

fn spec_with(original: Function) -> JobSpec {
    JobSpec::new(
        JOB_ID,
        original,
        standard_steps(),
        VerificationOptions::default(),
        ComparisonOptions::default(),
    )
}

fn demo_spec() -> JobSpec {
    spec_with(demo_function())
}

fn truncate_file(path: &Path, new_len: u64) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(new_len)
        .unwrap();
}

fn flip_byte(path: &Path, offset: usize, mask: u8) {
    let mut bytes = fs::read(path).unwrap();
    assert!(offset < bytes.len());
    bytes[offset] ^= mask;
    fs::write(path, bytes).unwrap();
}

/// A pass wrapper that counts how many times the underlying pass executes.
struct CountingPass {
    inner: Box<dyn Pass>,
    calls: Arc<AtomicUsize>,
}

impl Pass for CountingPass {
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn run(
        &self,
        function: &mut reflowir::ir::Function,
        context: &mut PassContext,
    ) -> Result<bool, PassError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.run(function, context)
    }
}

fn counting_builder(calls: Arc<AtomicUsize>) -> Arc<PassBuilder> {
    Arc::new(
        move |spec: &StepSpec| -> Result<Box<dyn Pass>, ResumeError> {
            let inner = builtin_pass(spec)?;
            Ok(Box::new(CountingPass {
                inner,
                calls: calls.clone(),
            }))
        },
    )
}

fn assert_valid_journal(path: &Path, confirmed: usize) {
    let inspection = ResumableJob::inspect(path).expect("inspect journal");
    assert!(inspection.manifest.is_some(), "manifest must be present");
    let confirmed_records: Vec<_> = inspection
        .records
        .iter()
        .filter(|record| record.kind_name == "step-confirmed")
        .collect();
    assert_eq!(confirmed_records.len(), confirmed);
    for (position, record) in confirmed_records.iter().enumerate() {
        assert_eq!(record.step_index, Some(position));
    }
    assert!(inspection.tail.is_none(), "healthy journal has no tail");
}

// ---------------------------------------------------------------------------
// Happy path + parity with the production engine
// ---------------------------------------------------------------------------

#[test]
fn full_run_commits_all_five_gated_steps_and_matches_engine() {
    let dir = temp_dir("full");
    let path = dir.join("job.rfrj");
    let original = demo_function();

    let mut job = ResumableJob::create(spec_with(original.clone()), &path).unwrap();
    let run = job.run_all().unwrap();

    assert_eq!(run.total_steps, 5);
    assert!(run.replayed_indices.is_empty());
    assert_eq!(run.committed_indices, vec![0, 1, 2, 3, 4]);
    assert_eq!(run.reports.len(), 5);
    assert_eq!(run.evidence.len(), 5);
    // The demo is crafted so the first canonicalize actually rewrites values.
    assert!(run.reports[0].changed, "first step should change the demo");
    assert!(
        !run.reports[0].changes.is_empty(),
        "change records preserved"
    );
    // Every confirmed step carries completed behavioral-comparison evidence.
    assert!(run.evidence.iter().all(|evidence| evidence.equivalent));
    assert!(run
        .evidence
        .iter()
        .all(|evidence| evidence.checked_cases >= 5));

    // The durable journal contains manifest + five confirmed records.
    assert_valid_journal(&path, 5);

    // The resumable runner produces exactly the production Engine rewrite text
    // (same ordered plan, same verification/comparison contracts).
    let engine = reflowir::Engine::default();
    let program = parse_program(DEMO).unwrap();
    let engine_report = engine.rewrite(&program).unwrap();
    let expected_prefix = "reflow 2\nmeta purpose=resume-recovery-demo\n\n";
    assert_eq!(
        engine_report.text,
        format!("{expected_prefix}{}", run.final_text)
    );

    // Independent differential oracle agrees with the stored evidence.
    let final_program = parse_program(&format!("reflow 2\n{}", run.final_text)).unwrap();
    let final_function = &final_program.functions[0];
    let comparison = reflowir::compare::compare_functions(
        &original,
        final_function,
        &ComparisonOptions::default(),
    );
    assert!(comparison.equivalent, "{:#?}", comparison.counterexample);
}

#[test]
fn diamond_noop_steps_still_become_confirmed_and_resume() {
    let dir = temp_dir("diamond");
    let path = dir.join("diamond.rfrj");
    let original = diamond_function();
    let original_text = reflowir::ir::format_function(&original);

    let mut job = ResumableJob::create(spec_with(original), &path).unwrap();
    let run = job.run_all().unwrap();
    assert_eq!(run.total_steps, 5);
    assert!(run.evidence.iter().all(|e| e.equivalent));
    // Diamond is already canonical: the final text is the canonical original.
    assert_eq!(run.final_text, original_text);

    // Restart with the same diamond identity: everything replays and the
    // canonical text is preserved.
    let spec = spec_with(diamond_function());
    let mut restarted = ResumableJob::resume(spec, &path).unwrap();
    let replay = restarted.run_all().unwrap();
    assert_eq!(replay.replayed_indices, vec![0, 1, 2, 3, 4]);
    assert_eq!(replay.final_text, run.final_text);
}

// ---------------------------------------------------------------------------
// Clause 1 + 2: restart continues from the last fully verified result;
// a transform/verify-only step is never a resume point.
// ---------------------------------------------------------------------------

#[test]
fn mid_run_restart_replays_confirmed_prefix_and_continues() {
    let dir = temp_dir("mid");
    let path = dir.join("job.rfrj");
    let spec = demo_spec();

    let mut first = ResumableJob::create(spec.clone(), &path).unwrap();
    let step0 = first.run_step(0).unwrap();
    let step1 = first.run_step(1).unwrap();
    assert!(!step0.replayed && !step1.replayed);
    let original_reports = vec![step0.report.clone(), step1.report.clone()];
    drop(first); // simulate process exit after two confirmed steps

    // A brand-new runner (the "restarted service") opens the same journal.
    let mut restarted = ResumableJob::resume(spec.clone(), &path).unwrap();
    assert_eq!(restarted.confirmed_steps().len(), 2);
    assert_eq!(restarted.recovery().confirmed_steps, 2);
    assert!(restarted.recovery().discarded_tail.is_none());

    let run = restarted.run_all().unwrap();
    assert_eq!(run.replayed_indices, vec![0, 1]);
    assert_eq!(run.committed_indices, vec![2, 3, 4]);
    // The replayed steps return the exact reports captured before restart.
    assert_eq!(run.reports[0], original_reports[0]);
    assert_eq!(run.reports[1], original_reports[1]);

    // A one-shot clean run over the same plan reaches the same final text and
    // the same per-step reports.
    let clean_path = dir.join("clean.rfrj");
    let mut clean = ResumableJob::create(demo_spec(), &clean_path).unwrap();
    let clean_run = clean.run_all().unwrap();
    assert_eq!(run.final_text, clean_run.final_text);
    assert_eq!(run.reports, clean_run.reports);
}

#[test]
fn unconfirmed_prefix_has_no_resume_record() {
    // After a fresh create (manifest only) there is nothing confirmed; the
    // resume cursor is zero and run_all drives every step fresh.
    let dir = temp_dir("empty-journal");
    let path = dir.join("job.rfrj");
    let mut job = ResumableJob::create(demo_spec(), &path).unwrap();
    assert_eq!(job.confirmed_steps().len(), 0);
    let inspection = ResumableJob::inspect(&path).unwrap();
    assert_eq!(
        inspection
            .records
            .iter()
            .filter(|r| r.kind_name == "step-confirmed")
            .count(),
        0
    );
    let run = job.run_all().unwrap();
    assert_eq!(run.committed_indices, vec![0, 1, 2, 3, 4]);
}

/// A pass that rewrites the sole return to `%4` (const 42), changing the
/// observable result: validation passes but behavioral comparison must reject.
struct BadReturnPass;

impl Pass for BadReturnPass {
    fn name(&self) -> &'static str {
        "bad-return"
    }

    fn run(&self, function: &mut Function, _context: &mut PassContext) -> Result<bool, PassError> {
        use reflowir::ir::{Terminator, ValueId};
        for block in &mut function.blocks {
            if let Terminator::Return(value) = &mut block.terminator {
                *value = Some(ValueId(4));
            }
        }
        Ok(true)
    }
}

/// A pass that feeds the i64 parameter `%0` to an i1 branch condition: the
/// post-transform verification gate must reject it.
struct BadTypeBranchPass;

impl Pass for BadTypeBranchPass {
    fn name(&self) -> &'static str {
        "bad-type-branch"
    }

    fn run(&self, function: &mut Function, _context: &mut PassContext) -> Result<bool, PassError> {
        use reflowir::ir::{Terminator, ValueId};
        for block in &mut function.blocks {
            if let Terminator::Branch { condition, .. } = &mut block.terminator {
                *condition = ValueId(0);
            }
        }
        Ok(true)
    }
}

fn single_step_spec(step_id: &str) -> JobSpec {
    JobSpec::new(
        JOB_ID,
        demo_function(),
        vec![StepSpec::new(step_id)],
        VerificationOptions::default(),
        ComparisonOptions::default(),
    )
}

#[test]
fn comparison_failure_creates_no_confirmed_record_and_rolls_back() {
    let dir = temp_dir("gate-compare-fail");
    let path = dir.join("job.rfrj");
    let builder: Arc<PassBuilder> =
        Arc::new(|_spec: &StepSpec| Ok(Box::new(BadReturnPass) as Box<dyn Pass>));
    let original_text = reflowir::ir::format_function(&demo_function());

    let mut job =
        ResumableJob::create_with_builder(single_step_spec("bad-return"), &path, builder).unwrap();
    let error = job.run_all().unwrap_err();
    match error {
        ResumeError::GateFailed { index, error } => {
            assert_eq!(index, 0);
            assert!(
                matches!(error, PassError::NotEquivalent { .. }),
                "expected NotEquivalent, got {error:?}"
            );
        }
        other => panic!("expected GateFailed, got {other:?}"),
    }

    // No confirmed record exists: a transform+verify-only step is not a
    // resume point.
    let inspection = ResumableJob::inspect(&path).unwrap();
    assert_eq!(inspection.records.len(), 1, "only the manifest frame");
    assert_eq!(job.confirmed_steps().len(), 0);
    // The in-memory function was rolled back to the step input.
    assert_eq!(reflowir::ir::format_function(job.current()), original_text);

    // Retrying the same unconfirmed index re-drives the step and fails again
    // deterministically; still nothing is committed.
    let retry = job.run_step(0).unwrap_err();
    assert!(matches!(retry, ResumeError::GateFailed { .. }));
    assert_eq!(job.confirmed_steps().len(), 0);
}

#[test]
fn validation_failure_after_transform_rolls_back_without_record() {
    let dir = temp_dir("gate-verify-fail");
    let path = dir.join("job.rfrj");
    let builder: Arc<PassBuilder> =
        Arc::new(|_spec: &StepSpec| Ok(Box::new(BadTypeBranchPass) as Box<dyn Pass>));
    let original_text = reflowir::ir::format_function(&demo_function());

    let mut job =
        ResumableJob::create_with_builder(single_step_spec("bad-type-branch"), &path, builder)
            .unwrap();
    let error = job.run_all().unwrap_err();
    match error {
        ResumeError::GateFailed { index, error } => {
            assert_eq!(index, 0);
            assert!(
                matches!(error, PassError::InvalidAfter { .. }),
                "expected InvalidAfter, got {error:?}"
            );
        }
        other => panic!("expected GateFailed, got {other:?}"),
    }
    assert_eq!(ResumableJob::inspect(&path).unwrap().records.len(), 1);
    assert_eq!(reflowir::ir::format_function(job.current()), original_text);
}

// ---------------------------------------------------------------------------
// Clause 5: committed-but-receipt-lost retry fetches the original report;
// canonical text and journal bytes are invariant.
// ---------------------------------------------------------------------------

#[test]
fn lost_receipt_retry_returns_original_report_without_rerun_or_append() {
    let dir = temp_dir("receipt");
    let path = dir.join("job.rfrj");
    let calls_first = Arc::new(AtomicUsize::new(0));
    let spec = demo_spec();

    let mut job = ResumableJob::create_with_builder(
        spec.clone(),
        &path,
        counting_builder(calls_first.clone()),
    )
    .unwrap();
    let first = job.run_step(0).unwrap();
    assert!(!first.replayed);
    assert_eq!(calls_first.load(Ordering::SeqCst), 1);
    let bytes_after_commit = fs::read(&path).unwrap();

    // The receipt was lost: the caller retries the same step in the same
    // process.  It must retrieve the journaled report, not re-execute.
    let retry = job.run_step(0).unwrap();
    assert!(retry.replayed);
    assert_eq!(retry.report, first.report);
    assert_eq!(retry.evidence, first.evidence);
    assert_eq!(retry.text, first.text);
    assert_eq!(calls_first.load(Ordering::SeqCst), 1);
    assert_eq!(fs::read(&path).unwrap(), bytes_after_commit);

    // Complete the job: step 0 is served from the log; steps 1..4 execute.
    let completed = job.run_all().unwrap();
    assert_eq!(calls_first.load(Ordering::SeqCst), 5);
    assert_eq!(completed.reports[0], first.report);
    let completed_bytes = fs::read(&path).unwrap();

    // Simulate a service restart with a fresh pass counter and retry the whole
    // job: every step is replayed from the journal, zero passes execute.
    let calls_restart = Arc::new(AtomicUsize::new(0));
    let mut restarted =
        ResumableJob::resume_with_builder(spec, &path, counting_builder(calls_restart.clone()))
            .unwrap();
    let replay = restarted.run_all().unwrap();
    assert_eq!(replay.replayed_indices, vec![0, 1, 2, 3, 4]);
    assert!(replay.committed_indices.is_empty());
    assert_eq!(calls_restart.load(Ordering::SeqCst), 0);
    // Original reports and canonical text are returned unchanged.
    assert_eq!(replay.reports, completed.reports);
    assert_eq!(replay.evidence, completed.evidence);
    assert_eq!(replay.final_text, completed.final_text);
    assert_eq!(fs::read(&path).unwrap(), completed_bytes);

    // The explicit receipt API returns the stored original report.
    let receipt = restarted.receipt(2).expect("step 2 receipt");
    assert_eq!(receipt.report, completed.reports[2]);
    assert_eq!(receipt.spec, standard_steps()[2]);
    assert!(receipt.evidence.equivalent);
}

// ---------------------------------------------------------------------------
// Clause 3: truncated old records — torn tail vs damaged confirmed history.
// ---------------------------------------------------------------------------

fn build_completed_journal(label: &str) -> (PathBuf, String) {
    let dir = temp_dir(label);
    let path = dir.join("job.rfrj");
    let mut job = ResumableJob::create(demo_spec(), &path).unwrap();
    let run = job.run_all().unwrap();
    (path, run.final_text)
}

#[test]
fn truncated_tail_inside_last_confirmed_frame_rolls_back_one_step() {
    let (source_path, final_text) = build_completed_journal("trunc-last");
    let inspection = ResumableJob::inspect(&source_path).unwrap();
    let last_offset = inspection.records.last().unwrap().offset;
    let file_len = fs::metadata(&source_path).unwrap().len();

    for delta in [1u64, 3, 7, 20] {
        let case_dir = temp_dir(&format!("trunc-delta-{delta}"));
        let path = case_dir.join("job.rfrj");
        fs::copy(&source_path, &path).unwrap();
        truncate_file(&path, file_len - delta);

        let inspection_after = ResumableJob::inspect(&path).unwrap();
        let tail = inspection_after.tail.expect("torn tail classified");
        assert_eq!(tail.offset, last_offset);
        // The torn header identifies the committed frame of step index 4.
        assert_eq!(tail.frame_kind, Some(2));
        assert_eq!(tail.seq, Some(6));

        let mut job = ResumableJob::resume(demo_spec(), &path).unwrap();
        let recovery = job.recovery().clone();
        assert_eq!(job.confirmed_steps().len(), 4);
        assert!(recovery.discarded_tail.is_some());
        assert_eq!(recovery.truncated_file_to, Some(last_offset));

        let run = job.run_all().unwrap();
        assert_eq!(run.replayed_indices, vec![0, 1, 2, 3]);
        assert_eq!(run.committed_indices, vec![4]);
        assert_eq!(run.final_text, final_text);
        assert_valid_journal(&path, 5);
    }
}

#[test]
fn truncation_at_record_boundary_resumes_without_tail() {
    let (source_path, final_text) = build_completed_journal("trunc-boundary");
    let inspection = ResumableJob::inspect(&source_path).unwrap();
    // Cut exactly at the start of the final confirmed frame: the prefix ends
    // cleanly after step 3.
    let last_offset = inspection.records.last().unwrap().offset;
    let path = temp_dir("trunc-boundary-case").join("job.rfrj");
    fs::copy(&source_path, &path).unwrap();
    truncate_file(&path, last_offset);

    let mut job = ResumableJob::resume(demo_spec(), &path).unwrap();
    assert_eq!(job.confirmed_steps().len(), 4);
    assert!(job.recovery().discarded_tail.is_none());
    let run = job.run_all().unwrap();
    assert_eq!(run.committed_indices, vec![4]);
    assert_eq!(run.final_text, final_text);
}

#[test]
fn truncated_header_bytes_of_last_frame_are_partial_header_tail() {
    let (source_path, final_text) = build_completed_journal("trunc-header");
    let last_offset = ResumableJob::inspect(&source_path)
        .unwrap()
        .records
        .last()
        .unwrap()
        .offset;
    let path = temp_dir("trunc-header-case").join("job.rfrj");
    fs::copy(&source_path, &path).unwrap();
    // Keep only 5 of the 14 header bytes of the final frame.
    truncate_file(&path, last_offset + 5);

    let inspection = ResumableJob::inspect(&path).unwrap();
    let tail = inspection.tail.expect("partial header tail");
    assert!(matches!(
        tail.reason,
        reflowir::service::TailReason::PartialHeader { .. }
    ));
    assert_eq!(tail.frame_kind, None);

    let mut job = ResumableJob::resume(demo_spec(), &path).unwrap();
    assert_eq!(job.confirmed_steps().len(), 4);
    let run = job.run_all().unwrap();
    assert_eq!(run.committed_indices, vec![4]);
    assert_eq!(run.final_text, final_text);
}

#[test]
fn truncation_inside_middle_confirmed_frame_rolls_back_to_earlier_version() {
    let (source_path, final_text) = build_completed_journal("trunc-middle");
    let inspection = ResumableJob::inspect(&source_path).unwrap();
    // records[0] is the manifest; records[3] is confirmed step index 2.
    let step2_offset = inspection.records[3].offset;
    let path = temp_dir("trunc-middle-case").join("job.rfrj");
    fs::copy(&source_path, &path).unwrap();
    // Clip into the payload of step 2's frame.
    truncate_file(&path, step2_offset + HEADER + 8);

    let mut job = ResumableJob::resume(demo_spec(), &path).unwrap();
    assert_eq!(job.confirmed_steps().len(), 2, "only steps 0 and 1 survive");
    let run = job.run_all().unwrap();
    assert_eq!(run.replayed_indices, vec![0, 1]);
    assert_eq!(run.committed_indices, vec![2, 3, 4]);
    assert_eq!(run.final_text, final_text);
    assert_valid_journal(&path, 5);
}

const HEADER: u64 = 14;

#[test]
fn complete_frame_checksum_damage_to_confirmed_step_is_hard_error_and_untouched() {
    let (source_path, _) = build_completed_journal("corrupt-step");
    let inspection = ResumableJob::inspect(&source_path).unwrap();
    let step2 = inspection.records[3].clone();
    let snapshot = fs::read(&source_path).unwrap();

    // 1) Flip a payload byte of confirmed step 2 while keeping the frame
    //    complete and its declared length.
    let path = temp_dir("corrupt-payload").join("job.rfrj");
    fs::copy(&source_path, &path).unwrap();
    flip_byte(&path, (step2.offset + HEADER + 10) as usize, 0x01);
    let damaged = fs::read(&path).unwrap();
    let error = ResumableJob::resume(demo_spec(), &path).unwrap_err();
    match error {
        ResumeError::CorruptConfirmedStep { index, offset, .. } => {
            assert_eq!(index, 2);
            assert_eq!(offset, step2.offset);
        }
        other => panic!("expected CorruptConfirmedStep, got {other:?}"),
    }
    // A rejected resume must not rewrite or truncate the damaged journal.
    assert_eq!(fs::read(&path).unwrap(), damaged);

    // 2) Flip a CRC byte of the LAST confirmed frame: a complete frame with a
    //    bad checksum is corruption, not a discardable truncation.
    let path = temp_dir("corrupt-crc").join("job.rfrj");
    fs::copy(&source_path, &path).unwrap();
    let len = fs::metadata(&path).unwrap().len() as usize;
    flip_byte(&path, len - 1, 0xFF);
    let damaged = fs::read(&path).unwrap();
    let error = ResumableJob::resume(demo_spec(), &path).unwrap_err();
    match error {
        ResumeError::CorruptConfirmedStep { index, .. } => assert_eq!(index, 4),
        other => panic!("expected CorruptConfirmedStep(4), got {other:?}"),
    }
    assert_eq!(fs::read(&path).unwrap(), damaged);
    assert_eq!(snapshot.len(), damaged.len()); // full frame length preserved

    // 3) Damage to the manifest frame is also a hard error, never a silent
    //    restart over an unknown identity.
    let path = temp_dir("corrupt-manifest").join("job.rfrj");
    fs::copy(&source_path, &path).unwrap();
    flip_byte(&path, (HEADER + 20) as usize, 0xFF);
    let damaged = fs::read(&path).unwrap();
    let error = ResumableJob::resume(demo_spec(), &path).unwrap_err();
    assert!(
        matches!(
            error,
            ResumeError::CorruptFrame { kind: Some(1), .. }
                | ResumeError::ManifestInvalid { .. }
                | ResumeError::CorruptConfirmedStep { .. }
        ),
        "expected manifest/frame corruption, got {error:?}"
    );
    assert_eq!(fs::read(&path).unwrap(), damaged);
}

#[test]
fn bad_magic_at_record_boundary_is_corruption() {
    let (source_path, _) = build_completed_journal("bad-magic");
    let path = temp_dir("bad-magic-case").join("job.rfrj");
    fs::copy(&source_path, &path).unwrap();
    flip_byte(&path, 0, b'X' ^ b'R'); // corrupt the magic of the manifest
    let error = ResumableJob::resume(demo_spec(), &path).unwrap_err();
    assert!(
        matches!(error, ResumeError::CorruptFrame { offset: 0, .. }),
        "{error:?}"
    );
}

// ---------------------------------------------------------------------------
// Clause 4: identity contract changes refuse resume.
// ---------------------------------------------------------------------------

#[test]
fn identity_changes_refuse_resume_without_mutation() {
    let dir = temp_dir("identity");
    let path = dir.join("job.rfrj");
    let spec = demo_spec();
    let mut job = ResumableJob::create(spec.clone(), &path).unwrap();
    job.run_all().unwrap();
    let snapshot = fs::read(&path).unwrap();

    let attempt = |candidate: JobSpec| -> ResumeError {
        // Each attempt gets its own copy so a rejected open cannot touch the
        // pristine journal used by later attempts.
        let case = temp_dir(&format!(
            "identity-{}",
            DIR_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let case_path = case.join("job.rfrj");
        fs::copy(&path, &case_path).unwrap();
        ResumableJob::resume(candidate, &case_path).unwrap_err()
    };

    // Job id changed.
    let mut changed = spec.clone();
    changed.job_id = "a-different-job".into();
    assert!(matches!(
        attempt(changed),
        ResumeError::IdentityMismatch(IdentityMismatch::JobId { .. })
    ));

    // Function name changed.
    let mut changed = spec.clone();
    changed.function = "ghost".into();
    assert!(matches!(
        attempt(changed),
        ResumeError::IdentityMismatch(IdentityMismatch::Function { .. })
    ));

    // Original function body changed (different example program).
    let changed = spec_with(diamond_function());
    assert!(matches!(
        attempt(changed),
        ResumeError::IdentityMismatch(IdentityMismatch::OriginalFunction { .. })
    ));

    // Step order changed (swap the first two plan steps).
    let mut changed = spec.clone();
    changed.steps.swap(0, 1);
    assert!(matches!(
        attempt(changed),
        ResumeError::IdentityMismatch(IdentityMismatch::StepOrder { index: 0, .. })
    ));

    // Step set/count changed.
    let mut changed = spec.clone();
    changed.steps.truncate(2);
    assert!(matches!(
        attempt(changed),
        ResumeError::IdentityMismatch(IdentityMismatch::StepCount { .. })
    ));

    // Verification contract changed.
    let mut changed = spec.clone();
    changed.verification = VerificationOptions {
        require_all_results: false,
        ..VerificationOptions::default()
    };
    assert!(matches!(
        attempt(changed),
        ResumeError::IdentityMismatch(IdentityMismatch::VerificationContract { .. })
    ));

    // Comparison contract changed.
    let mut changed = spec.clone();
    changed.comparison = ComparisonOptions {
        max_cases: 1,
        ..ComparisonOptions::default()
    };
    assert!(matches!(
        attempt(changed),
        ResumeError::IdentityMismatch(IdentityMismatch::ComparisonContract { .. })
    ));

    // The original journal was never mutated by the rejected attempts.
    assert_eq!(fs::read(&path).unwrap(), snapshot);

    // Positive control: the exact original spec still resumes and replays.
    let mut ok = ResumableJob::resume(spec, &path).unwrap();
    let run = ok.run_all().unwrap();
    assert_eq!(run.replayed_indices, vec![0, 1, 2, 3, 4]);
}

#[test]
fn unknown_plan_step_is_reported_when_driving() {
    let dir = temp_dir("unknown-step");
    let path = dir.join("job.rfrj");
    let spec = JobSpec::new(
        JOB_ID,
        demo_function(),
        vec![StepSpec::new("quantum-rewrite")],
        VerificationOptions::default(),
        ComparisonOptions::default(),
    );
    let mut job = ResumableJob::create(spec, &path).unwrap();
    let error = job.run_all().unwrap_err();
    assert!(matches!(error, ResumeError::UnknownStep(id) if id == "quantum-rewrite"));
    let inspection = ResumableJob::inspect(&path).unwrap();
    assert_eq!(
        inspection
            .records
            .iter()
            .filter(|r| r.kind_name == "step-confirmed")
            .count(),
        0
    );
}

// ---------------------------------------------------------------------------
// Service Session integration (the "service restart" boundary)
// ---------------------------------------------------------------------------

fn resume_request(
    journal: &Path,
    source: Option<String>,
    loaded: Option<String>,
    verification: Option<VerificationOptions>,
) -> Request {
    Request::ResumeRewrite {
        journal: journal.to_string_lossy().into_owned(),
        source,
        loaded,
        function: "main".into(),
        steps: None,
        verification,
        comparison: None,
    }
}

#[test]
fn session_service_runs_restarts_mismatches_and_recovers() {
    let dir = temp_dir("session");
    let journal = dir.join("service-job.rfrj");
    let source = DEMO.to_string();

    // Session A: first run creates the journal and commits all steps.
    let mut session_a = Session::default();
    let response = session_a
        .handle(resume_request(&journal, Some(source.clone()), None, None))
        .unwrap();
    let first = match response {
        Response::ResumeJob(run) => run,
        other => panic!("expected ResumeJob, got {other:?}"),
    };
    assert_eq!(first.committed_indices, vec![0, 1, 2, 3, 4]);
    let final_text = first.final_text.clone();

    // Session B is a fresh process-sized session: load the source as a named
    // program, then resume via `loaded` (no inline source).
    let mut session_b = Session::default();
    session_b
        .handle(Request::Load {
            name: "demo".into(),
            source: source.clone(),
        })
        .unwrap();
    let response = session_b
        .handle(resume_request(&journal, None, Some("demo".into()), None))
        .unwrap();
    let second = match response {
        Response::ResumeJob(run) => run,
        other => panic!("expected ResumeJob, got {other:?}"),
    };
    assert_eq!(second.replayed_indices, vec![0, 1, 2, 3, 4]);
    assert!(second.committed_indices.is_empty());
    assert_eq!(second.final_text, final_text);

    // Session C: restart with neither source nor loaded program: adopt the
    // recorded manifest contract.
    let mut session_c = Session::default();
    let response = session_c
        .handle(resume_request(&journal, None, None, None))
        .unwrap();
    let third = match response {
        Response::ResumeJob(run) => run,
        other => panic!("expected ResumeJob, got {other:?}"),
    };
    assert_eq!(third.replayed_indices, vec![0, 1, 2, 3, 4]);
    assert_eq!(third.final_text, final_text);

    // A changed verification contract is rejected at the service boundary.
    let mut session_d = Session::default();
    let bad_contract = VerificationOptions {
        require_explicit_effects: false,
        ..VerificationOptions::default()
    };
    let error = session_d
        .handle(resume_request(
            &journal,
            Some(source.clone()),
            None,
            Some(bad_contract),
        ))
        .unwrap_err();
    assert!(
        matches!(
            error,
            ProtocolError::Resume(ResumeError::IdentityMismatch(
                IdentityMismatch::VerificationContract { .. }
            ))
        ),
        "{error:?}"
    );

    // Crash mid-append: clip the journal tail, then a fresh session recovers
    // the last confirmed version and re-commits only the missing step.
    let len = fs::metadata(&journal).unwrap().len();
    truncate_file(&journal, len - 4);
    let mut session_e = Session::default();
    let response = session_e
        .handle(resume_request(&journal, Some(source), None, None))
        .unwrap();
    let recovered = match response {
        Response::ResumeJob(run) => run,
        other => panic!("expected ResumeJob, got {other:?}"),
    };
    assert_eq!(recovered.replayed_indices, vec![0, 1, 2, 3]);
    assert_eq!(recovered.committed_indices, vec![4]);
    assert!(recovered.recovery.discarded_tail.is_some());
    assert_eq!(recovered.final_text, final_text);
    assert_valid_journal(&journal, 5);
}

#[test]
fn session_rejects_unknown_program_for_loaded_resume() {
    let dir = temp_dir("session-missing");
    let journal = dir.join("j.rfrj");
    // Create a healthy journal first.
    let mut job = ResumableJob::create(demo_spec(), &journal).unwrap();
    job.run_all().unwrap();

    let mut session = Session::default();
    let error = session
        .handle(resume_request(&journal, None, Some("absent".into()), None))
        .unwrap_err();
    assert!(matches!(error, ProtocolError::MissingProgram(name) if name == "absent"));
}

// ---------------------------------------------------------------------------
// CLI operations harness (real process restarts via repeated invocation)
// ---------------------------------------------------------------------------

fn run_cli(args: &[&str]) -> std::process::Output {
    let bin = env!("CARGO_BIN_EXE_reflowir");
    Command::new(bin)
        .args(args)
        .output()
        .expect("running reflowir CLI")
}

#[test]
fn cli_resume_is_idempotent_and_recovers_truncation_and_corruption() {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let demo_path = format!("{manifest_dir}/examples/resume-demo.rir");
    let dir = temp_dir("cli");
    let journal = dir.join("cli-job.rfrj");
    let journal_arg = journal.to_string_lossy().to_string();

    // First invocation creates and completes the job.
    let first = run_cli(&["resume", &journal_arg, &demo_path, "main"]);
    assert!(
        first.status.success(),
        "first run failed: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let stdout_first = String::from_utf8_lossy(&first.stdout).to_string();
    let stderr_first = String::from_utf8_lossy(&first.stderr).to_string();
    assert!(stdout_first.contains("func main"));
    assert!(stderr_first.contains("committed=[0, 1, 2, 3, 4]"));

    // Second invocation is a "restart + retry": everything replays and the
    // canonical stdout text is byte-identical.
    let second = run_cli(&["resume", &journal_arg, &demo_path, "main"]);
    assert!(
        second.status.success(),
        "retry failed: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    let stdout_second = String::from_utf8_lossy(&second.stdout).to_string();
    let stderr_second = String::from_utf8_lossy(&second.stderr).to_string();
    assert_eq!(stdout_first, stdout_second);
    assert!(stderr_second.contains("replayed=[0, 1, 2, 3, 4]"));
    assert!(stderr_second.contains("committed=[]"));

    // journal-inspect lists manifest plus five confirmed records.
    let inspect = run_cli(&["journal-inspect", &journal_arg]);
    assert!(inspect.status.success());
    let inspect_text = String::from_utf8_lossy(&inspect.stdout);
    assert_eq!(inspect_text.matches("kind=step-confirmed").count(), 5);
    assert!(inspect_text.contains("plan[4] = canonicalize"));

    // Truncate the tail and invoke again: CLI classifies the tail, rolls back
    // the last step, re-commits it, and prints the same canonical text.
    let len = fs::metadata(&journal).unwrap().len();
    truncate_file(&journal, len - 5);
    let recovered = run_cli(&["resume", &journal_arg, &demo_path, "main"]);
    assert!(
        recovered.status.success(),
        "recovery failed: {}",
        String::from_utf8_lossy(&recovered.stderr)
    );
    let stderr_recovered = String::from_utf8_lossy(&recovered.stderr).to_string();
    let stdout_recovered = String::from_utf8_lossy(&recovered.stdout).to_string();
    assert!(stderr_recovered.contains("tail=Some"));
    assert!(stderr_recovered.contains("committed=[4]"));
    assert_eq!(stdout_first, stdout_recovered);

    // A complete-but-checksum-bad confirmed journal is refused by the CLI.
    let corrupt_path = dir.join("corrupt.rfrj");
    fs::copy(&journal, &corrupt_path).unwrap();
    flip_byte(&corrupt_path, 1500, 0x01);
    let corrupt_arg = corrupt_path.to_string_lossy().to_string();
    let failed = run_cli(&["resume", &corrupt_arg, &demo_path, "main"]);
    assert!(!failed.status.success());
    let stderr_failed = String::from_utf8_lossy(&failed.stderr).to_string();
    assert!(
        stderr_failed.contains("damaged") || stderr_failed.contains("corrupt"),
        "unexpected error output: {stderr_failed}"
    );
}

#[test]
fn cli_rejects_plan_change_on_resume() {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let demo_path = format!("{manifest_dir}/examples/resume-demo.rir");
    let dir = temp_dir("cli-mismatch");
    let journal = dir.join("job.rfrj");
    let journal_arg = journal.to_string_lossy().to_string();

    let first = run_cli(&["resume", &journal_arg, &demo_path, "main"]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );

    let changed = run_cli(&[
        "resume",
        &journal_arg,
        &demo_path,
        "main",
        "--plan=canonicalize,gvn",
    ]);
    assert!(!changed.status.success());
    let stderr = String::from_utf8_lossy(&changed.stderr).to_string();
    assert!(stderr.contains("resume rejected"), "{stderr}");
}
