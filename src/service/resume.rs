//! Durable, crash-resilient resume for multi-step rewrites.
//!
//! A [`ResumableJob`] drives an ordered plan of rewrite steps over one
//! [`Function`].  A step becomes a *resume point* only after all three gates
//! of the product contract have succeeded **and** its record is durable:
//!
//! 1. the pass transforms the function;
//! 2. [`validate_function`](crate::verify::validate_function) accepts the result;
//! 3. [`compare_functions`] finds no observable behavioral difference
//!    (return values, printed values, memory, host traces and failures).
//!
//! Only then is a `StepConfirmed` frame containing the original
//! [`PassReport`], the comparison evidence and the canonical result text
//! appended to the checksummed journal and fsynced.  A transformation that
//! finished but whose behavioral comparison has not completed is never
//! persisted as a resumable state: the in-memory step is rolled back on a
//! failed gate and no confirmed record exists for it.
//!
//! ## Journal framing and recovery
//!
//! The journal is an append-only sequence of little-endian frames:
//!
//! ```text
//! magic b"RFRJ" | version u8 = 1 | kind u8 | seq u32 LE | payload_len u32 LE
//! payload bytes | crc32 u32 LE (over header + payload)
//! ```
//!
//! Recovery scans frames from the beginning and classifies every failure:
//!
//! * An **incomplete frame at EOF** (partial header/body/checksum, or a
//!   declared extent past the end of the file) is a torn tail from a process
//!   killed mid-append.  It is discarded by truncating the file to the end of
//!   the last fully valid frame; execution resumes from the last confirmed
//!   step.  When the torn header already identifies a `StepConfirmed` frame,
//!   the report names the step that is rolled back.
//! * A **complete frame with a bad checksum / bad sequence / undecodable
//!   confirmed payload** is damage to committed history.  Recovery returns
//!   [`ResumeError::CorruptConfirmedStep`] (or another corruption variant) and
//!   never mutates the journal; the caller must inspect the artifact rather
//!   than silently restarting over it.
//!
//! ## Identity contract
//!
//! The first frame is a `Manifest` recording the job id, the function name,
//! the canonical text of the original function, the exact ordered
//! [`StepSpec`] plan and the canonical verification/comparison contracts.
//! Opening an existing journal with a different original function, step order
//! (or step set) or verification/comparison contract fails with
//! [`ResumeError::IdentityMismatch`] before any recovery write.
//!
//! ## Lost receipts
//!
//! `run_step(index)` is idempotent.  If `index` is already present as a
//! confirmed frame, the call returns the journaled [`ConfirmedStep`] (the
//! original report and canonical text) with `replayed = true`; the pass is
//! not executed and the journal is not appended to.  A retried submission
//! therefore retrieves the original report instead of producing a new
//! canonical text.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::compare::{compare_functions, ComparisonOptions};
use crate::ir::{format_function, Function};
use crate::parse::parse_program;
use crate::rewrite::{
    Canonicalize, DeadCodeElimination, GlobalValueNumbering, LocalConstantFolding, Pass,
    PassContext, PassError, PassReport, SimplifyCfg,
};
use crate::verify::{validate_function, VerificationOptions};

// ---------------------------------------------------------------------------
// Identity / plan / contracts
// ---------------------------------------------------------------------------

/// One ordered step of a resume plan.  `id` is the stable pass name exposed by
/// [`Pass::name`]; `config` is a deterministic encoding of pass parameters
/// (empty for parameter-less passes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepSpec {
    pub id: String,
    pub config: String,
}

impl StepSpec {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            config: String::new(),
        }
    }

    pub fn canonicalize() -> Self {
        Self::new("canonicalize")
    }

    pub fn global_value_numbering() -> Self {
        Self::new("global-value-numbering")
    }

    /// The engine default `DeadCodeElimination`: trap instructions and their
    /// traps are preserved, reads may be removed.
    pub fn dead_code_elimination(preserve_traps: bool, preserve_reads: bool) -> Self {
        Self {
            id: "dead-code-elimination".to_string(),
            config: format!(
                "preserve_traps={};preserve_reads={}",
                bool_tag(preserve_traps),
                bool_tag(preserve_reads)
            ),
        }
    }

    pub fn simplify_cfg() -> Self {
        Self::new("simplify-cfg")
    }

    pub fn local_constant_folding() -> Self {
        Self::new("local-constant-folding")
    }

    fn dce_options(&self) -> Result<(bool, bool), ResumeError> {
        if self.id != "dead-code-elimination" {
            return Err(ResumeError::UnknownStep(self.id.clone()));
        }
        let mut traps = true;
        let mut reads = false;
        for pair in self.config.split(';') {
            if pair.is_empty() {
                continue;
            }
            let (key, value) = pair
                .split_once('=')
                .ok_or_else(|| ResumeError::BadStepConfig { spec: self.clone() })?;
            let flag = match value {
                "0" => false,
                "1" => true,
                _ => return Err(ResumeError::BadStepConfig { spec: self.clone() }),
            };
            match key {
                "preserve_traps" => traps = flag,
                "preserve_reads" => reads = flag,
                _ => return Err(ResumeError::BadStepConfig { spec: self.clone() }),
            }
        }
        Ok((traps, reads))
    }
}

fn bool_tag(value: bool) -> u8 {
    if value {
        1
    } else {
        0
    }
}

/// The exact ordered plan used by [`crate::Engine::rewrite`] for every
/// function: canonicalize, GVN, default DCE, CFG simplification,
/// canonicalize again.
pub fn standard_steps() -> Vec<StepSpec> {
    vec![
        StepSpec::canonicalize(),
        StepSpec::global_value_numbering(),
        StepSpec::dead_code_elimination(true, false),
        StepSpec::simplify_cfg(),
        StepSpec::canonicalize(),
    ]
}

/// Build the built-in pass instance for a plan step.  Custom drivers can be
/// supplied to [`ResumableJob`] via [`ResumableJob::create_with_builder`].
pub fn builtin_pass(spec: &StepSpec) -> Result<Box<dyn Pass>, ResumeError> {
    match spec.id.as_str() {
        "canonicalize" => Ok(Box::new(Canonicalize)),
        "global-value-numbering" => Ok(Box::new(GlobalValueNumbering)),
        "dead-code-elimination" => {
            let (preserve_traps, preserve_reads) = spec.dce_options()?;
            Ok(Box::new(DeadCodeElimination {
                preserve_traps,
                preserve_reads,
            }))
        }
        "simplify-cfg" => Ok(Box::new(SimplifyCfg)),
        "local-constant-folding" => Ok(Box::new(LocalConstantFolding)),
        other => Err(ResumeError::UnknownStep(other.to_string())),
    }
}

/// A factory that constructs the pass driving one plan step.  The default
/// factory is [`builtin_pass`].
pub type PassBuilder = dyn Fn(&StepSpec) -> Result<Box<dyn Pass>, ResumeError> + Send + Sync;

/// The immutable identity and contract of one resumable rewrite run.
#[derive(Clone, Debug)]
pub struct JobSpec {
    pub job_id: String,
    pub function: String,
    pub original: Function,
    pub steps: Vec<StepSpec>,
    pub verification: VerificationOptions,
    pub comparison: ComparisonOptions,
}

impl JobSpec {
    pub fn new(
        job_id: impl Into<String>,
        original: Function,
        steps: Vec<StepSpec>,
        verification: VerificationOptions,
        comparison: ComparisonOptions,
    ) -> Self {
        let function = original.name.clone();
        Self {
            job_id: job_id.into(),
            function,
            original,
            steps,
            verification,
            comparison,
        }
    }

    /// Standard engine plan and default contracts for `original`.
    pub fn standard(job_id: impl Into<String>, original: Function) -> Self {
        Self::new(
            job_id,
            original,
            standard_steps(),
            VerificationOptions::default(),
            ComparisonOptions::default(),
        )
    }

    fn original_text(&self) -> String {
        format_function(&self.original)
    }

    fn verification_text(&self) -> String {
        verification_contract(&self.verification)
    }

    fn comparison_text(&self) -> String {
        comparison_contract(&self.comparison)
    }
}

/// Canonical, versioned encoding of the verification contract so a restart can
/// detect a changed contract byte-for-byte.
pub fn verification_contract(options: &VerificationOptions) -> String {
    format!(
        "reflowir.verify@1;reject_unreachable={};require_explicit_effects={};require_all_results={}",
        bool_tag(options.reject_unreachable),
        bool_tag(options.require_explicit_effects),
        bool_tag(options.require_all_results),
    )
}

fn parse_verification_contract(text: &str) -> Result<VerificationOptions, String> {
    let mut options = VerificationOptions::default();
    let prefix = "reflowir.verify@1;";
    let rest = text
        .strip_prefix(prefix)
        .ok_or_else(|| format!("bad verification contract prefix: {text:?}"))?;
    for pair in rest.split(';') {
        let (key, value) = pair
            .split_once('=')
            .ok_or_else(|| format!("bad verification contract pair: {pair:?}"))?;
        let flag = match value {
            "0" => false,
            "1" => true,
            _ => return Err(format!("bad bool in verification contract: {value:?}")),
        };
        match key {
            "reject_unreachable" => options.reject_unreachable = flag,
            "require_explicit_effects" => options.require_explicit_effects = flag,
            "require_all_results" => options.require_all_results = flag,
            other => return Err(format!("unknown verification contract field `{other}`")),
        }
    }
    Ok(options)
}

/// Canonical, versioned encoding of the full comparison/execution contract.
pub fn comparison_contract(options: &ComparisonOptions) -> String {
    let domains = options
        .domains
        .iter()
        .map(|domain| {
            let interesting = domain
                .interesting
                .iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(",");
            format!("{}:{}:{}", domain.minimum, domain.maximum, interesting)
        })
        .collect::<Vec<_>>()
        .join("~");
    let faults = options
        .execution
        .faults
        .points()
        .map(|(point, action)| {
            let point = match point {
                crate::execute::FaultPoint::Step(value) => format!("step:{value}"),
                crate::execute::FaultPoint::LoadNumber(value) => format!("load:{value}"),
                crate::execute::FaultPoint::StoreNumber(value) => format!("store:{value}"),
                crate::execute::FaultPoint::CallNumber(value) => format!("call:{value}"),
            };
            let action = match action {
                crate::execute::FaultAction::Trap(code) => format!("trap:{code}"),
                crate::execute::FaultAction::Fail(message) => {
                    format!("fail:{}:{}", message.len(), message)
                }
                crate::execute::FaultAction::ReplaceValue(value) => format!("replace:{value}"),
            };
            format!("{point}={action}")
        })
        .collect::<Vec<_>>()
        .join("~");
    format!(
        "reflowir.compare@1;domains={domains};fuel={};memory_cells={};trace_definitions={};compare_memory={};compare_trace={};max_cases={};faults={faults}",
        options.execution.fuel,
        options.execution.memory_cells,
        bool_tag(options.execution.trace_definitions),
        bool_tag(options.compare_memory),
        bool_tag(options.compare_trace),
        options.max_cases,
    )
}

fn parse_comparison_contract(text: &str) -> Result<ComparisonOptions, String> {
    use crate::compare::InputDomain;
    use crate::execute::FaultPlan;

    let prefix = "reflowir.compare@1;";
    let rest = text
        .strip_prefix(prefix)
        .ok_or_else(|| format!("bad comparison contract prefix: {text:?}"))?;
    let mut options = ComparisonOptions::default();
    let mut faults = FaultPlan::new();
    for pair in rest.split(';') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair
            .split_once('=')
            .ok_or_else(|| format!("bad comparison contract pair: {pair:?}"))?;
        match key {
            "domains" => {
                options.domains = if value.is_empty() {
                    Vec::new()
                } else {
                    value
                        .split('~')
                        .map(|domain| {
                            let mut parts = domain.split(':');
                            let minimum = parts
                                .next()
                                .ok_or("missing domain minimum")?
                                .parse::<i64>()
                                .map_err(|e| e.to_string())?;
                            let maximum = parts
                                .next()
                                .ok_or("missing domain maximum")?
                                .parse::<i64>()
                                .map_err(|e| e.to_string())?;
                            let interesting_text = parts.next().unwrap_or("");
                            let interesting = if interesting_text.is_empty() {
                                Vec::new()
                            } else {
                                interesting_text
                                    .split(',')
                                    .map(|v| v.parse::<i64>())
                                    .collect::<Result<Vec<_>, _>>()
                                    .map_err(|e| e.to_string())?
                            };
                            Ok::<_, String>(InputDomain {
                                minimum,
                                maximum,
                                interesting,
                            })
                        })
                        .collect::<Result<Vec<_>, _>>()?
                };
            }
            "fuel" => {
                options.execution.fuel = value
                    .parse()
                    .map_err(|e: std::num::ParseIntError| e.to_string())?
            }
            "memory_cells" => {
                options.execution.memory_cells = value
                    .parse()
                    .map_err(|e: std::num::ParseIntError| e.to_string())?
            }
            "trace_definitions" => options.execution.trace_definitions = parse_bool(value)?,
            "compare_memory" => options.compare_memory = parse_bool(value)?,
            "compare_trace" => options.compare_trace = parse_bool(value)?,
            "max_cases" => {
                options.max_cases = value
                    .parse()
                    .map_err(|e: std::num::ParseIntError| e.to_string())?
            }
            "faults" => {
                if !value.is_empty() {
                    for entry in value.split('~') {
                        let (point_text, action_text) = entry
                            .split_once('=')
                            .ok_or_else(|| format!("bad fault entry: {entry:?}"))?;
                        let point = parse_fault_point(point_text)?;
                        let action = parse_fault_action(action_text)?;
                        faults.insert(point, action);
                    }
                }
            }
            other => return Err(format!("unknown comparison contract field `{other}`")),
        }
    }
    options.execution.faults = faults;
    Ok(options)
}

fn parse_bool(value: &str) -> Result<bool, String> {
    match value {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(format!("bad bool: {value:?}")),
    }
}

fn parse_fault_point(text: &str) -> Result<crate::execute::FaultPoint, String> {
    let (tag, value) = text
        .split_once(':')
        .ok_or_else(|| format!("bad fault point: {text:?}"))?;
    let number = value.parse::<u64>().map_err(|e| e.to_string())?;
    Ok(match tag {
        "step" => crate::execute::FaultPoint::Step(number),
        "load" => crate::execute::FaultPoint::LoadNumber(number),
        "store" => crate::execute::FaultPoint::StoreNumber(number),
        "call" => crate::execute::FaultPoint::CallNumber(number),
        other => return Err(format!("unknown fault point tag `{other}`")),
    })
}

fn parse_fault_action(text: &str) -> Result<crate::execute::FaultAction, String> {
    use crate::execute::FaultAction;
    if let Some(code) = text.strip_prefix("trap:") {
        Ok(FaultAction::Trap(
            code.parse()
                .map_err(|e: std::num::ParseIntError| e.to_string())?,
        ))
    } else if let Some(value) = text.strip_prefix("replace:") {
        Ok(FaultAction::ReplaceValue(
            value
                .parse()
                .map_err(|e: std::num::ParseIntError| e.to_string())?,
        ))
    } else if let Some(rest) = text.strip_prefix("fail:") {
        let (len_text, message) = rest
            .split_once(':')
            .ok_or_else(|| format!("bad fail action: {text:?}"))?;
        let len = len_text.parse::<usize>().map_err(|e| e.to_string())?;
        if message.len() != len {
            return Err(format!("fault fail message length mismatch: {text:?}"));
        }
        Ok(FaultAction::Fail(message.to_string()))
    } else {
        Err(format!("bad fault action: {text:?}"))
    }
}

// ---------------------------------------------------------------------------
// Errors and recovery reports
// ---------------------------------------------------------------------------

/// Every way opening or driving a resumable job can fail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResumeError {
    /// Underlying filesystem failure.
    Io { path: PathBuf, message: String },
    /// `create` was asked for a journal path that already exists.
    JournalExists(PathBuf),
    /// `resume`/`inspect` was asked for a journal path that does not exist.
    JournalNotFound(PathBuf),
    /// The journal contains no usable manifest frame.
    ManifestMissing,
    /// The manifest frame itself is structurally or semantically invalid.
    ManifestInvalid { offset: u64, reason: String },
    /// The requested job identity/contract does not match the journal.
    IdentityMismatch(IdentityMismatch),
    /// A complete frame fails its checksum or violates framing invariants.
    CorruptFrame {
        offset: u64,
        seq: Option<u32>,
        kind: Option<u8>,
        reason: String,
    },
    /// A durable `StepConfirmed` record (committed history) is damaged.
    CorruptConfirmedStep {
        index: usize,
        offset: u64,
        reason: String,
    },
    /// A CRC-valid frame uses a record kind this build does not understand.
    UnsupportedRecordKind { kind: u8, offset: u64 },
    /// Frame sequence numbers are not contiguous from the manifest.
    SequenceBroken {
        expected: u32,
        found: u32,
        offset: u64,
    },
    /// A frame payload cannot be decoded.
    PayloadDecode { offset: u64, reason: String },
    /// A confirmed record's plan step differs from the manifest plan.
    StepSpecMismatch {
        index: usize,
        expected: StepSpec,
        stored: StepSpec,
    },
    /// A plan step id has no built-in pass and no custom builder supplied.
    UnknownStep(String),
    /// A `StepSpec.config` string is malformed.
    BadStepConfig { spec: StepSpec },
    /// The requested step index is outside the plan.
    InvalidStepIndex { index: usize, total: usize },
    /// The original function failed the verification contract before the run.
    InvalidOriginal { diagnostics: Vec<String> },
    /// One of the three per-step gates failed (transform/pass, verify, or
    /// behavioral comparison).  The function was rolled back to the step
    /// input.
    GateFailed { index: usize, error: PassError },
    /// A confirmed canonical text could not be restored into a [`Function`].
    StateRestore { reason: String },
}

impl fmt::Display for ResumeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { path, message } => write!(f, "journal I/O error at {}: {message}", path.display()),
            Self::JournalExists(path) => write!(f, "journal already exists: {}", path.display()),
            Self::JournalNotFound(path) => write!(f, "journal not found: {}", path.display()),
            Self::ManifestMissing => write!(f, "journal has no manifest record"),
            Self::ManifestInvalid { offset, reason } => {
                write!(f, "invalid manifest at byte offset {offset}: {reason}")
            }
            Self::IdentityMismatch(mismatch) => write!(f, "resume rejected: {mismatch}"),
            Self::CorruptFrame { offset, seq, kind, reason } => write!(
                f,
                "corrupt journal frame at offset {offset} (seq={seq:?}, kind={kind:?}): {reason}"
            ),
            Self::CorruptConfirmedStep { index, offset, reason } => write!(
                f,
                "confirmed step {index} is damaged at journal offset {offset}: {reason}; refusing to roll over committed history"
            ),
            Self::UnsupportedRecordKind { kind, offset } => {
                write!(f, "unsupported journal record kind {kind} at offset {offset}")
            }
            Self::SequenceBroken { expected, found, offset } => write!(
                f,
                "journal sequence broken at offset {offset}: expected seq {expected}, found {found}"
            ),
            Self::PayloadDecode { offset, reason } => {
                write!(f, "undecodable journal payload at offset {offset}: {reason}")
            }
            Self::StepSpecMismatch { index, expected, stored } => write!(
                f,
                "step {index} plan mismatch: expected {expected:?}, journal stores {stored:?}"
            ),
            Self::UnknownStep(id) => write!(f, "unknown rewrite step `{id}`"),
            Self::BadStepConfig { spec } => write!(f, "malformed config for step `{}`: {:?}", spec.id, spec.config),
            Self::InvalidStepIndex { index, total } => {
                write!(f, "step index {index} out of range for plan of {total} steps")
            }
            Self::InvalidOriginal { diagnostics } => write!(
                f,
                "original function failed verification: {}",
                diagnostics.join("; ")
            ),
            Self::GateFailed { index, error } => write!(f, "step {index} not confirmed: {error}"),
            Self::StateRestore { reason } => write!(f, "cannot restore confirmed function state: {reason}"),
        }
    }
}

impl std::error::Error for ResumeError {}

/// The exact field that changed between the requested job and the journal
/// manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdentityMismatch {
    JobId {
        expected: String,
        found: String,
    },
    Function {
        expected: String,
        found: String,
    },
    OriginalFunction {
        expected_digest: u64,
        found_digest: u64,
        expected_chars: usize,
        found_chars: usize,
    },
    StepCount {
        expected: usize,
        found: usize,
    },
    StepOrder {
        index: usize,
        expected: StepSpec,
        found: StepSpec,
    },
    VerificationContract {
        expected: String,
        found: String,
    },
    ComparisonContract {
        expected: String,
        found: String,
    },
}

impl fmt::Display for IdentityMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::JobId { expected, found } => {
                write!(f, "job id changed: requested `{expected}`, journal `{found}`")
            }
            Self::Function { expected, found } => {
                write!(f, "original function changed: requested `{expected}`, journal `{found}`")
            }
            Self::OriginalFunction { expected_digest, found_digest, expected_chars, found_chars } => {
                write!(f, "original function body changed (canonical digest {expected_digest:016x}/{found_digest:016x}, chars {expected_chars}/{found_chars})")
            }
            Self::StepCount { expected, found } => {
                write!(f, "step count changed: requested {expected}, journal {found}")
            }
            Self::StepOrder { index, expected, found } => write!(
                f,
                "step order/plan changed at position {index}: requested {expected:?}, journal {found:?}"
            ),
            Self::VerificationContract { expected, found } => {
                write!(f, "verification contract changed:\n  requested: {expected}\n  journal:   {found}")
            }
            Self::ComparisonContract { expected, found } => {
                write!(f, "comparison contract changed:\n  requested: {expected}\n  journal:   {found}")
            }
        }
    }
}

/// Classification of a torn suffix found during recovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TailTruncation {
    /// Byte offset where the incomplete suffix begins.
    pub offset: u64,
    /// Number of bytes remaining from [`TailTruncation::offset`] to EOF.
    pub available_bytes: usize,
    /// Frame kind byte read from the incomplete header, if the full header was
    /// present.
    pub frame_kind: Option<u8>,
    /// Frame sequence read from the incomplete header, if available.
    pub seq: Option<u32>,
    /// Declared payload length from the incomplete header, if available.
    pub declared_len: Option<u32>,
    pub reason: TailReason,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TailReason {
    /// Fewer than [`HEADER_LEN`] bytes remain for the frame header.
    PartialHeader { needed: usize },
    /// The header is complete but the payload does not fit in the file.
    PartialPayload { missing: usize },
    /// Payload is present but the trailing CRC bytes are missing.
    PartialChecksum { missing: usize },
}

/// What recovery did to the journal before resuming.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct RecoveryReport {
    /// Number of complete, CRC-valid frames found (manifest + confirmed).
    pub frames_found: usize,
    /// Number of contiguous confirmed steps recovered.
    pub confirmed_steps: usize,
    /// The discardable torn tail, if any.
    pub discarded_tail: Option<TailTruncation>,
    /// File length after truncating the torn tail, if a tail was removed.
    pub truncated_file_to: Option<u64>,
}

// ---------------------------------------------------------------------------
// Durable records exposed to callers
// ---------------------------------------------------------------------------

/// Evidence that a step's behavioral comparison completed and matched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BehaviorEvidence {
    pub checked_cases: usize,
    pub equivalent: bool,
}

/// One durably confirmed step: the only kind of record that can start a
/// resumed run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmedStep {
    pub index: usize,
    pub spec: StepSpec,
    /// The original per-step report captured on the confirming run.
    pub report: PassReport,
    pub evidence: BehaviorEvidence,
    /// Canonical `format_function` text of the function after this step.
    pub text: String,
    /// Byte offset of the frame in the journal.
    pub offset: u64,
}

/// Result of driving one step.  `replayed == true` means the outcome was
/// fetched from a committed journal record (lost-receipt retry) and no pass
/// ran.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepOutcome {
    pub index: usize,
    pub replayed: bool,
    pub report: PassReport,
    pub evidence: BehaviorEvidence,
    pub text: String,
}

impl StepOutcome {
    fn from_confirmed(step: &ConfirmedStep, replayed: bool) -> Self {
        Self {
            index: step.index,
            replayed,
            report: step.report.clone(),
            evidence: step.evidence.clone(),
            text: step.text.clone(),
        }
    }
}

/// The full result of [`ResumableJob::run_all`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumeRun {
    pub job_id: String,
    pub journal: PathBuf,
    pub function: String,
    pub total_steps: usize,
    /// One report per plan step, in plan order; journaled reports are never
    /// regenerated.
    pub reports: Vec<PassReport>,
    pub evidence: Vec<BehaviorEvidence>,
    /// Canonical text of the final confirmed function.
    pub final_text: String,
    pub replayed_indices: Vec<usize>,
    pub committed_indices: Vec<usize>,
    pub recovery: RecoveryReport,
}

/// A lightweight, read-only view of a journal for operations tooling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JournalInspection {
    pub path: PathBuf,
    pub bytes: u64,
    pub manifest: Option<ManifestInfo>,
    pub records: Vec<RecordInfo>,
    pub tail: Option<TailTruncation>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestInfo {
    pub job_id: String,
    pub function: String,
    pub steps: Vec<StepSpec>,
    pub verification_contract: String,
    pub comparison_contract: String,
    pub original_chars: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordInfo {
    pub kind: u8,
    pub kind_name: String,
    pub seq: u32,
    pub offset: u64,
    pub payload_len: u32,
    pub step_index: Option<usize>,
}

// ---------------------------------------------------------------------------
// Framed journal codec
// ---------------------------------------------------------------------------

const MAGIC: &[u8; 4] = b"RFRJ";
const FRAME_VERSION: u8 = 1;
const HEADER_LEN: usize = 14; // magic(4) + version(1) + kind(1) + seq(4) + len(4)
const CRC_LEN: usize = 4;

const KIND_MANIFEST: u8 = 1;
const KIND_STEP_CONFIRMED: u8 = 2;

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    crc ^ 0xFFFF_FFFF
}

/// Deterministic 64-bit digest used only to make identity mismatches readable;
/// frame CRCs provide the actual integrity guarantee.
fn digest64(text: &str) -> u64 {
    let mut hash = 0x9E37_79B9_7F4A_7C15u64;
    for byte in text.bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100_0000_01B3);
        hash = hash.rotate_left(5);
    }
    hash
}

struct Encoder {
    buf: Vec<u8>,
}

impl Encoder {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }
    fn u8(&mut self, value: u8) {
        self.buf.push(value);
    }
    fn bool(&mut self, value: bool) {
        self.u8(bool_tag(value));
    }
    fn u32(&mut self, value: u32) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }
    fn str(&mut self, value: &str) {
        let bytes = value.as_bytes();
        self.u32(bytes.len() as u32);
        self.buf.extend_from_slice(bytes);
    }
}

struct Decoder<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
    fn u8(&mut self) -> Result<u8, String> {
        let value = *self
            .data
            .get(self.pos)
            .ok_or_else(|| "unexpected end of payload (u8)".to_string())?;
        self.pos += 1;
        Ok(value)
    }
    fn bool(&mut self) -> Result<bool, String> {
        Ok(self.u8()? != 0)
    }
    fn u32(&mut self) -> Result<u32, String> {
        let bytes: [u8; 4] = self
            .data
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| "unexpected end of payload (u32)".to_string())?
            .try_into()
            .map_err(|_| "bad u32 bytes".to_string())?;
        self.pos += 4;
        Ok(u32::from_le_bytes(bytes))
    }
    fn str(&mut self) -> Result<&'a str, String> {
        let len = self.u32()? as usize;
        let bytes = self
            .data
            .get(self.pos..self.pos + len)
            .ok_or_else(|| "unexpected end of payload (string)".to_string())?;
        self.pos += len;
        std::str::from_utf8(bytes).map_err(|e| format!("invalid utf-8 string: {e}"))
    }
    fn finish(self) -> Result<(), String> {
        if self.pos == self.data.len() {
            Ok(())
        } else {
            Err(format!(
                "{} trailing payload bytes",
                self.data.len() - self.pos
            ))
        }
    }
}

struct ManifestRecord {
    job_id: String,
    function: String,
    original_text: String,
    steps: Vec<StepSpec>,
    verification: String,
    comparison: String,
}

impl ManifestRecord {
    fn from_spec(spec: &JobSpec) -> Self {
        Self {
            job_id: spec.job_id.clone(),
            function: spec.function.clone(),
            original_text: spec.original_text(),
            steps: spec.steps.clone(),
            verification: spec.verification_text(),
            comparison: spec.comparison_text(),
        }
    }

    fn encode(&self) -> Vec<u8> {
        let mut enc = Encoder::new();
        enc.u8(1); // schema
        enc.str(&self.job_id);
        enc.str(&self.function);
        enc.str(&self.original_text);
        enc.u32(self.steps.len() as u32);
        for step in &self.steps {
            enc.str(&step.id);
            enc.str(&step.config);
        }
        enc.str(&self.verification);
        enc.str(&self.comparison);
        enc.buf
    }

    fn decode(payload: &[u8]) -> Result<Self, String> {
        let mut dec = Decoder::new(payload);
        let schema = dec.u8()?;
        if schema != 1 {
            return Err(format!("unsupported manifest schema {schema}"));
        }
        let job_id = dec.str()?.to_string();
        let function = dec.str()?.to_string();
        let original_text = dec.str()?.to_string();
        let step_count = dec.u32()? as usize;
        let mut steps = Vec::with_capacity(step_count);
        for _ in 0..step_count {
            let id = dec.str()?.to_string();
            let config = dec.str()?.to_string();
            steps.push(StepSpec { id, config });
        }
        let verification = dec.str()?.to_string();
        let comparison = dec.str()?.to_string();
        dec.finish()?;
        Ok(Self {
            job_id,
            function,
            original_text,
            steps,
            verification,
            comparison,
        })
    }

    fn check_against(&self, spec: &JobSpec) -> Result<(), IdentityMismatch> {
        if self.job_id != spec.job_id {
            return Err(IdentityMismatch::JobId {
                expected: spec.job_id.clone(),
                found: self.job_id.clone(),
            });
        }
        if self.function != spec.function {
            return Err(IdentityMismatch::Function {
                expected: spec.function.clone(),
                found: self.function.clone(),
            });
        }
        let expected_original = spec.original_text();
        if self.original_text != expected_original {
            return Err(IdentityMismatch::OriginalFunction {
                expected_digest: digest64(&expected_original),
                found_digest: digest64(&self.original_text),
                expected_chars: expected_original.chars().count(),
                found_chars: self.original_text.chars().count(),
            });
        }
        if self.steps.len() != spec.steps.len() {
            return Err(IdentityMismatch::StepCount {
                expected: spec.steps.len(),
                found: self.steps.len(),
            });
        }
        for (index, (expected, found)) in spec.steps.iter().zip(self.steps.iter()).enumerate() {
            if expected != found {
                return Err(IdentityMismatch::StepOrder {
                    index,
                    expected: expected.clone(),
                    found: found.clone(),
                });
            }
        }
        let expected_verification = spec.verification_text();
        if self.verification != expected_verification {
            return Err(IdentityMismatch::VerificationContract {
                expected: expected_verification,
                found: self.verification.clone(),
            });
        }
        let expected_comparison = spec.comparison_text();
        if self.comparison != expected_comparison {
            return Err(IdentityMismatch::ComparisonContract {
                expected: expected_comparison,
                found: self.comparison.clone(),
            });
        }
        Ok(())
    }

    fn to_spec(&self) -> Result<JobSpec, ResumeError> {
        let original = parse_function_text(&self.original_text)?;
        let verification = parse_verification_contract(&self.verification)
            .map_err(|reason| ResumeError::ManifestInvalid { offset: 0, reason })?;
        let comparison = parse_comparison_contract(&self.comparison)
            .map_err(|reason| ResumeError::ManifestInvalid { offset: 0, reason })?;
        Ok(JobSpec {
            job_id: self.job_id.clone(),
            function: self.function.clone(),
            original,
            steps: self.steps.clone(),
            verification,
            comparison,
        })
    }
}

fn encode_confirmed(step: &ConfirmedStep) -> Vec<u8> {
    let mut enc = Encoder::new();
    enc.u8(1); // schema
    enc.u32(step.index as u32);
    enc.str(&step.spec.id);
    enc.str(&step.spec.config);
    enc.bool(step.report.changed);
    enc.u32(step.report.changes.len() as u32);
    for change in &step.report.changes {
        enc.str(&change.function);
        enc.str(&change.pass);
        enc.str(&change.summary);
    }
    enc.u32(step.evidence.checked_cases as u32);
    enc.bool(step.evidence.equivalent);
    enc.str(&step.text);
    enc.u32(crc32(step.text.as_bytes()));
    enc.buf
}

fn decode_confirmed(payload: &[u8], offset: u64) -> Result<ConfirmedStep, ResumeError> {
    let mut dec = Decoder::new(payload);
    let decode_error = |reason: String| ResumeError::PayloadDecode { offset, reason };
    let schema = dec.u8().map_err(decode_error)?;
    if schema != 1 {
        return Err(decode_error(format!(
            "unsupported confirmed schema {schema}"
        )));
    }
    let index = dec.u32().map_err(decode_error)? as usize;
    let id = dec.str().map_err(decode_error)?.to_string();
    let config = dec.str().map_err(decode_error)?.to_string();
    let changed = dec.bool().map_err(decode_error)?;
    let change_count = dec.u32().map_err(decode_error)? as usize;
    let mut changes = Vec::with_capacity(change_count);
    for _ in 0..change_count {
        let function = dec.str().map_err(decode_error)?.to_string();
        let pass = dec.str().map_err(decode_error)?.to_string();
        let summary = dec.str().map_err(decode_error)?.to_string();
        changes.push(crate::rewrite::Change {
            function,
            pass,
            summary,
        });
    }
    let checked_cases = dec.u32().map_err(decode_error)? as usize;
    let equivalent = dec.bool().map_err(decode_error)?;
    let text = dec.str().map_err(decode_error)?.to_string();
    let text_crc = dec.u32().map_err(decode_error)?;
    dec.finish().map_err(decode_error)?;
    if crc32(text.as_bytes()) != text_crc {
        return Err(ResumeError::CorruptConfirmedStep {
            index,
            offset,
            reason: "canonical result text fails its embedded checksum".to_string(),
        });
    }
    if !equivalent {
        return Err(ResumeError::CorruptConfirmedStep {
            index,
            offset,
            reason: "confirmed record records a non-equivalent comparison".to_string(),
        });
    }
    let spec = StepSpec {
        id: id.clone(),
        config,
    };
    let report = PassReport {
        pass: id,
        changed,
        changes,
    };
    Ok(ConfirmedStep {
        index,
        spec,
        report,
        evidence: BehaviorEvidence {
            checked_cases,
            equivalent,
        },
        text,
        offset,
    })
}

/// Parse a canonical [`format_function`] body (with the `reflow 2` header
/// added) back into a [`Function`].
fn parse_function_text(text: &str) -> Result<Function, ResumeError> {
    let source = format!("reflow 2\n{text}");
    let program = parse_program(&source).map_err(|errors| ResumeError::StateRestore {
        reason: errors
            .into_iter()
            .map(|error| error.to_string())
            .collect::<Vec<_>>()
            .join("; "),
    })?;
    program
        .functions
        .into_iter()
        .next()
        .ok_or_else(|| ResumeError::StateRestore {
            reason: "canonical function text contained no function".to_string(),
        })
}

// ---------------------------------------------------------------------------
// Physical journal
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct Frame {
    kind: u8,
    seq: u32,
    offset: u64,
    payload: Vec<u8>,
}

#[derive(Debug)]
struct Scan {
    frames: Vec<Frame>,
    good_end: u64,
    tail: Option<TailTruncation>,
}

#[derive(Debug)]
enum ScanError {
    BadMagic {
        offset: u64,
    },
    BadVersion {
        offset: u64,
        version: u8,
    },
    Checksum {
        offset: u64,
        kind: u8,
        seq: u32,
    },
    Sequence {
        expected: u32,
        found: u32,
        offset: u64,
    },
}

fn scan_journal(bytes: &[u8]) -> Result<Scan, ScanError> {
    let mut pos = 0usize;
    let mut expected_seq = 1u32;
    let mut frames = Vec::new();
    let mut good_end = 0u64;

    loop {
        if pos == bytes.len() {
            return Ok(Scan {
                frames,
                good_end,
                tail: None,
            });
        }
        let offset = pos as u64;
        let remaining = bytes.len() - pos;

        if remaining < HEADER_LEN {
            return Ok(Scan {
                frames,
                good_end,
                tail: Some(TailTruncation {
                    offset,
                    available_bytes: remaining,
                    frame_kind: None,
                    seq: None,
                    declared_len: None,
                    reason: TailReason::PartialHeader {
                        needed: HEADER_LEN - remaining,
                    },
                }),
            });
        }

        if &bytes[pos..pos + 4] != MAGIC {
            return Err(ScanError::BadMagic { offset });
        }
        let version = bytes[pos + 4];
        let kind = bytes[pos + 5];
        let seq = u32::from_le_bytes(bytes[pos + 6..pos + 10].try_into().unwrap());
        let payload_len =
            u32::from_le_bytes(bytes[pos + 10..pos + 14].try_into().unwrap()) as usize;

        if version != FRAME_VERSION {
            return Err(ScanError::BadVersion { offset, version });
        }

        let payload_start = pos + HEADER_LEN;
        let payload_end = payload_start + payload_len;
        let frame_end = payload_end + CRC_LEN;

        if frame_end > bytes.len() {
            let reason = if bytes.len() < payload_end {
                TailReason::PartialPayload {
                    missing: payload_end - bytes.len(),
                }
            } else {
                TailReason::PartialChecksum {
                    missing: frame_end - bytes.len(),
                }
            };
            return Ok(Scan {
                frames,
                good_end,
                tail: Some(TailTruncation {
                    offset,
                    available_bytes: remaining,
                    frame_kind: Some(kind),
                    seq: Some(seq),
                    declared_len: Some(payload_len as u32),
                    reason,
                }),
            });
        }

        let stored_crc = u32::from_le_bytes(bytes[payload_end..frame_end].try_into().unwrap());
        let actual_crc = crc32(&bytes[pos..payload_end]);
        if stored_crc != actual_crc {
            return Err(ScanError::Checksum { offset, kind, seq });
        }

        if seq != expected_seq {
            return Err(ScanError::Sequence {
                expected: expected_seq,
                found: seq,
                offset,
            });
        }
        expected_seq = expected_seq.wrapping_add(1);

        frames.push(Frame {
            kind,
            seq,
            offset,
            payload: bytes[payload_start..payload_end].to_vec(),
        });
        pos = frame_end;
        good_end = pos as u64;
    }
}

fn encode_frame(kind: u8, seq: u32, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(HEADER_LEN + payload.len() + CRC_LEN);
    frame.extend_from_slice(MAGIC);
    frame.push(FRAME_VERSION);
    frame.push(kind);
    frame.extend_from_slice(&seq.to_le_bytes());
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(payload);
    let crc = crc32(&frame);
    frame.extend_from_slice(&crc.to_le_bytes());
    frame
}

struct ResumeJournal {
    path: PathBuf,
    file: File,
    next_seq: u32,
}

impl ResumeJournal {
    fn create_new(path: &Path) -> Result<Self, ResumeError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|error| io_error(path, error))?;
        Ok(Self {
            path: path.to_path_buf(),
            file,
            next_seq: 1,
        })
    }

    fn open_existing(path: &Path) -> Result<(Self, Vec<u8>), ResumeError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    ResumeError::JournalNotFound(path.to_path_buf())
                } else {
                    io_error(path, error)
                }
            })?;
        let mut bytes = Vec::new();
        let mut file = file;
        file.read_to_end(&mut bytes)
            .map_err(|error| io_error(path, error))?;
        Ok((
            Self {
                path: path.to_path_buf(),
                file,
                next_seq: 1,
            },
            bytes,
        ))
    }

    fn append(&mut self, kind: u8, payload: &[u8]) -> Result<u64, ResumeError> {
        let offset = self
            .file
            .seek(SeekFrom::End(0))
            .map_err(|error| io_error(&self.path, error))?;
        let frame = encode_frame(kind, self.next_seq, payload);
        self.file
            .write_all(&frame)
            .map_err(|error| io_error(&self.path, error))?;
        self.file
            .flush()
            .map_err(|error| io_error(&self.path, error))?;
        self.file
            .sync_all()
            .map_err(|error| io_error(&self.path, error))?;
        self.next_seq = self.next_seq.wrapping_add(1);
        Ok(offset)
    }

    fn truncate_to(&mut self, length: u64) -> Result<(), ResumeError> {
        self.file
            .set_len(length)
            .map_err(|error| io_error(&self.path, error))?;
        self.file
            .sync_all()
            .map_err(|error| io_error(&self.path, error))?;
        Ok(())
    }

    fn synchronize_sequence(&mut self, frame_count: usize) {
        self.next_seq = frame_count as u32 + 1;
    }
}

fn io_error(path: &Path, error: std::io::Error) -> ResumeError {
    ResumeError::Io {
        path: path.to_path_buf(),
        message: error.to_string(),
    }
}

fn map_scan_error(error: ScanError) -> ResumeError {
    match error {
        ScanError::BadMagic { offset } => ResumeError::CorruptFrame {
            offset,
            seq: None,
            kind: None,
            reason: "frame magic `RFRJ` not found at record boundary".to_string(),
        },
        ScanError::BadVersion { offset, version } => ResumeError::CorruptFrame {
            offset,
            seq: None,
            kind: None,
            reason: format!("unsupported frame version {version}"),
        },
        ScanError::Checksum { offset, kind, seq } if kind == KIND_STEP_CONFIRMED => {
            ResumeError::CorruptConfirmedStep {
                index: seq.saturating_sub(2) as usize,
                offset,
                reason: "crc32 mismatch on a committed StepConfirmed frame".to_string(),
            }
        }
        ScanError::Checksum { offset, kind, seq } => ResumeError::CorruptFrame {
            offset,
            seq: Some(seq),
            kind: Some(kind),
            reason: "crc32 mismatch: complete frame is damaged".to_string(),
        },
        ScanError::Sequence {
            expected,
            found,
            offset,
        } => ResumeError::SequenceBroken {
            expected,
            found,
            offset,
        },
    }
}

// ---------------------------------------------------------------------------
// Resumable job
// ---------------------------------------------------------------------------

/// A multi-step rewrite with a durable journal.  Drop and recreate the job
/// against the same path to simulate a service restart; confirmed steps are
/// replayed from the log and only unconfirmed steps execute.
pub struct ResumableJob {
    spec: JobSpec,
    journal: ResumeJournal,
    confirmed: Vec<ConfirmedStep>,
    current: Function,
    recovery: RecoveryReport,
    builder: Arc<PassBuilder>,
}

impl fmt::Debug for ResumableJob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResumableJob")
            .field("job_id", &self.spec.job_id)
            .field("function", &self.spec.function)
            .field("path", &self.journal.path)
            .field("steps", &self.spec.steps)
            .field("confirmed", &self.confirmed.len())
            .field("recovery", &self.recovery)
            .finish_non_exhaustive()
    }
}

impl ResumableJob {
    /// Create a new journal at `path` and write its manifest.  Fails if the
    /// path already exists; use [`ResumableJob::resume`] for an existing
    /// journal.
    pub fn create(spec: JobSpec, path: impl AsRef<Path>) -> Result<Self, ResumeError> {
        Self::create_with_builder(spec, path, Arc::new(builtin_pass))
    }

    /// As [`ResumableJob::create`], but with a custom pass factory (for
    /// instrumentation or alternate pass sets).
    pub fn create_with_builder(
        spec: JobSpec,
        path: impl AsRef<Path>,
        builder: Arc<PassBuilder>,
    ) -> Result<Self, ResumeError> {
        let path = path.as_ref().to_path_buf();
        if path.exists() {
            return Err(ResumeError::JournalExists(path));
        }
        let validation = validate_function(&spec.original, &spec.verification);
        if !validation.is_valid() {
            return Err(ResumeError::InvalidOriginal {
                diagnostics: validation.errors().map(ToString::to_string).collect(),
            });
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|error| io_error(&path, error))?;
            }
        }
        let mut journal = ResumeJournal::create_new(&path)?;
        let manifest = ManifestRecord::from_spec(&spec);
        journal.append(KIND_MANIFEST, &manifest.encode())?;
        let current = spec.original.clone();
        Ok(Self {
            spec,
            journal,
            confirmed: Vec::new(),
            current,
            recovery: RecoveryReport::default(),
            builder,
        })
    }

    /// Open an existing journal and require `spec` to match its manifest
    /// exactly (original function, step order/plan, verification and
    /// comparison contracts).  A discardable torn tail is truncated; damage
    /// to confirmed history is a hard error.
    pub fn resume(spec: JobSpec, path: impl AsRef<Path>) -> Result<Self, ResumeError> {
        Self::open(path.as_ref(), Some(spec), Arc::new(builtin_pass))
    }

    /// As [`ResumableJob::resume`] with a custom pass factory.
    pub fn resume_with_builder(
        spec: JobSpec,
        path: impl AsRef<Path>,
        builder: Arc<PassBuilder>,
    ) -> Result<Self, ResumeError> {
        Self::open(path.as_ref(), Some(spec), builder)
    }

    /// Restart without a caller-supplied contract: the manifest's recorded
    /// contract is adopted.  This is the normal service-restart entry point
    /// when the request does not resend the original source.
    pub fn reopen_recorded(path: impl AsRef<Path>) -> Result<Self, ResumeError> {
        Self::open(path.as_ref(), None, Arc::new(builtin_pass))
    }

    /// As [`ResumableJob::reopen_recorded`] with a custom pass factory.
    pub fn reopen_recorded_with_builder(
        path: impl AsRef<Path>,
        builder: Arc<PassBuilder>,
    ) -> Result<Self, ResumeError> {
        Self::open(path.as_ref(), None, builder)
    }

    fn open(
        path: &Path,
        expected: Option<JobSpec>,
        builder: Arc<PassBuilder>,
    ) -> Result<Self, ResumeError> {
        let (mut journal, bytes) = ResumeJournal::open_existing(path)?;
        let scan = scan_journal(&bytes).map_err(map_scan_error)?;

        let manifest_frame = scan.frames.first().ok_or(ResumeError::ManifestMissing)?;
        if manifest_frame.kind != KIND_MANIFEST {
            return Err(ResumeError::ManifestInvalid {
                offset: manifest_frame.offset,
                reason: format!(
                    "first frame has kind {} (expected manifest)",
                    manifest_frame.kind
                ),
            });
        }
        let manifest = ManifestRecord::decode(&manifest_frame.payload).map_err(|reason| {
            ResumeError::ManifestInvalid {
                offset: manifest_frame.offset,
                reason,
            }
        })?;

        // Identity check happens BEFORE any recovery write so a rejected
        // resume leaves the journal byte-for-byte untouched.
        let spec = match expected {
            Some(expected) => {
                manifest
                    .check_against(&expected)
                    .map_err(ResumeError::IdentityMismatch)?;
                expected
            }
            None => manifest.to_spec()?,
        };

        let mut recovery = RecoveryReport {
            frames_found: scan.frames.len(),
            confirmed_steps: 0,
            discarded_tail: scan.tail.clone(),
            truncated_file_to: None,
        };

        if scan.tail.is_some() {
            // The manifest is valid, so the suffix begins after committed
            // history (or inside the newest uncommitted frame).  Remove the
            // torn suffix and commit the truncation durably.
            journal.truncate_to(scan.good_end)?;
            recovery.truncated_file_to = Some(scan.good_end);
        }
        journal.synchronize_sequence(scan.frames.len());

        let baseline = parse_function_text(&manifest.original_text)?;
        let mut current = baseline;
        let mut confirmed = Vec::with_capacity(scan.frames.len().saturating_sub(1));

        for (position, frame) in scan.frames.iter().skip(1).enumerate() {
            if frame.kind != KIND_STEP_CONFIRMED {
                return Err(ResumeError::UnsupportedRecordKind {
                    kind: frame.kind,
                    offset: frame.offset,
                });
            }
            let step = decode_confirmed(&frame.payload, frame.offset)?;
            if step.index != position {
                return Err(ResumeError::PayloadDecode {
                    offset: frame.offset,
                    reason: format!(
                        "confirmed step index {} is out of contiguous sequence (expected {position})",
                        step.index
                    ),
                });
            }
            let plan_spec = spec
                .steps
                .get(position)
                .ok_or(ResumeError::InvalidStepIndex {
                    index: position,
                    total: spec.steps.len(),
                })?;
            if &step.spec != plan_spec {
                return Err(ResumeError::StepSpecMismatch {
                    index: position,
                    expected: plan_spec.clone(),
                    stored: step.spec.clone(),
                });
            }
            // Restore the live state from this confirmed version.
            current = parse_function_text(&step.text)?;
            confirmed.push(step);
        }
        recovery.confirmed_steps = confirmed.len();

        Ok(Self {
            spec,
            journal,
            confirmed,
            current,
            recovery,
            builder,
        })
    }

    /// Read-only inspection of a journal file, including tail classification.
    pub fn inspect(path: impl AsRef<Path>) -> Result<JournalInspection, ResumeError> {
        let path = path.as_ref().to_path_buf();
        let bytes = fs::read(&path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                ResumeError::JournalNotFound(path.clone())
            } else {
                io_error(&path, error)
            }
        })?;
        let scan = scan_journal(&bytes).map_err(map_scan_error)?;

        let manifest = scan.frames.first().and_then(|frame| {
            if frame.kind != KIND_MANIFEST {
                return None;
            }
            ManifestRecord::decode(&frame.payload)
                .ok()
                .map(|record| ManifestInfo {
                    job_id: record.job_id,
                    function: record.function,
                    steps: record.steps,
                    verification_contract: record.verification,
                    comparison_contract: record.comparison,
                    original_chars: record.original_text.chars().count(),
                })
        });

        let records = scan
            .frames
            .iter()
            .map(|frame| {
                let step_index = if frame.kind == KIND_STEP_CONFIRMED {
                    decode_confirmed(&frame.payload, frame.offset)
                        .ok()
                        .map(|step| step.index)
                } else {
                    None
                };
                RecordInfo {
                    kind: frame.kind,
                    kind_name: match frame.kind {
                        KIND_MANIFEST => "manifest".to_string(),
                        KIND_STEP_CONFIRMED => "step-confirmed".to_string(),
                        other => format!("kind-{other}"),
                    },
                    seq: frame.seq,
                    offset: frame.offset,
                    payload_len: frame.payload.len() as u32,
                    step_index,
                }
            })
            .collect();

        Ok(JournalInspection {
            path,
            bytes: bytes.len() as u64,
            manifest,
            records,
            tail: scan.tail,
        })
    }

    pub fn spec(&self) -> &JobSpec {
        &self.spec
    }

    pub fn path(&self) -> &Path {
        &self.journal.path
    }

    pub fn recovery(&self) -> &RecoveryReport {
        &self.recovery
    }

    /// All contiguous confirmed steps recovered from (or appended to) the
    /// journal, in plan order.
    pub fn confirmed_steps(&self) -> &[ConfirmedStep] {
        &self.confirmed
    }

    /// The live function state at the last confirmed step.
    pub fn current(&self) -> &Function {
        &self.current
    }

    /// Canonical text of the current confirmed function.
    pub fn canonical_text(&self) -> String {
        format_function(&self.current)
    }

    /// Fetch the original committed receipt for `index` without executing
    /// anything.  Returns `None` when the step has not been confirmed yet.
    pub fn receipt(&self, index: usize) -> Option<&ConfirmedStep> {
        self.confirmed.get(index)
    }

    /// Drive one plan step idempotently.  Already-confirmed indices are served
    /// from the journal (original report/text); the next unconfirmed index is
    /// transformed, verified and behavior-compared before its confirmed frame
    /// is appended and fsynced.
    pub fn run_step(&mut self, index: usize) -> Result<StepOutcome, ResumeError> {
        if index >= self.spec.steps.len() {
            return Err(ResumeError::InvalidStepIndex {
                index,
                total: self.spec.steps.len(),
            });
        }
        if let Some(step) = self.confirmed.get(index) {
            // Lost-receipt retry: return the original report, never re-run.
            return Ok(StepOutcome::from_confirmed(step, true));
        }
        // The resume cursor is the contiguous confirmed prefix; callers drive
        // indices in order via run_all or consecutive run_step calls.
        if index != self.confirmed.len() {
            return Err(ResumeError::InvalidStepIndex {
                index,
                total: self.spec.steps.len(),
            });
        }

        let spec = self.spec.steps[index].clone();
        let pass = (self.builder)(&spec)?;
        let gated = run_gated_step(
            &mut self.current,
            pass.as_ref(),
            index,
            &spec,
            &self.spec.verification,
            &self.spec.comparison,
        )?;

        let confirmed = ConfirmedStep {
            index,
            spec: spec.clone(),
            report: gated.report,
            evidence: gated.evidence,
            text: gated.text,
            offset: 0,
        };
        let offset = self
            .journal
            .append(KIND_STEP_CONFIRMED, &encode_confirmed(&confirmed))?;
        let confirmed = ConfirmedStep {
            offset,
            ..confirmed
        };
        let outcome = StepOutcome::from_confirmed(&confirmed, false);
        self.confirmed.push(confirmed);
        Ok(outcome)
    }

    /// Drive every remaining step, replaying confirmed ones from the journal.
    pub fn run_all(&mut self) -> Result<ResumeRun, ResumeError> {
        let total = self.spec.steps.len();
        let mut reports = Vec::with_capacity(total);
        let mut evidence = Vec::with_capacity(total);
        let mut replayed_indices = Vec::new();
        let mut committed_indices = Vec::new();

        for index in 0..total {
            let outcome = self.run_step(index)?;
            if outcome.replayed {
                replayed_indices.push(index);
            } else {
                committed_indices.push(index);
            }
            evidence.push(outcome.evidence.clone());
            reports.push(outcome.report);
        }

        Ok(ResumeRun {
            job_id: self.spec.job_id.clone(),
            journal: self.journal.path.clone(),
            function: self.spec.function.clone(),
            total_steps: total,
            reports,
            evidence,
            final_text: format_function(&self.current),
            replayed_indices,
            committed_indices,
            recovery: self.recovery.clone(),
        })
    }
}

struct GatedStep {
    report: PassReport,
    evidence: BehaviorEvidence,
    text: String,
}

/// Run one pass with the product's three gates.  On any gate failure the
/// function is restored to its pre-step state and the structured [`PassError`]
/// is returned, matching [`crate::rewrite::Pipeline`] transaction semantics.
fn run_gated_step(
    function: &mut Function,
    pass: &dyn Pass,
    index: usize,
    spec: &StepSpec,
    verification: &VerificationOptions,
    comparison: &ComparisonOptions,
) -> Result<GatedStep, ResumeError> {
    let before = function.clone();
    let mut context = PassContext::default();
    let changed = pass
        .run(function, &mut context)
        .map_err(|error| ResumeError::GateFailed { index, error })?;

    let validation = validate_function(function, verification);
    if !validation.is_valid() {
        *function = before;
        return Err(ResumeError::GateFailed {
            index,
            error: PassError::InvalidAfter {
                pass: spec.id.clone(),
                diagnostics: validation.errors().map(ToString::to_string).collect(),
            },
        });
    }

    // Behavioral comparison is a mandatory gate for every confirmed step,
    // including no-op passes, so the evidence record always exists.
    let comparison_result = compare_functions(&before, function, comparison);
    if let Some(counterexample) = comparison_result.counterexample {
        *function = before;
        return Err(ResumeError::GateFailed {
            index,
            error: PassError::NotEquivalent {
                pass: spec.id.clone(),
                counterexample,
            },
        });
    }

    let report = PassReport {
        pass: spec.id.clone(),
        changed,
        changes: context.changes,
    };
    let evidence = BehaviorEvidence {
        checked_cases: comparison_result.checked_cases,
        equivalent: comparison_result.equivalent,
    };
    let text = format_function(function);
    Ok(GatedStep {
        report,
        evidence,
        text,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_known_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF43926);
    }

    #[test]
    fn frame_codec_roundtrip_and_scan() {
        let payload = b"hello journal";
        let frame = encode_frame(KIND_STEP_CONFIRMED, 1, payload);
        let scan = scan_journal(&frame).unwrap();
        assert_eq!(scan.frames.len(), 1);
        assert_eq!(scan.frames[0].seq, 1);
        assert_eq!(scan.frames[0].payload, payload);
        assert!(scan.tail.is_none());
        assert_eq!(scan.good_end, frame.len() as u64);
    }

    #[test]
    fn partial_frame_is_classified_as_tail() {
        let frame = encode_frame(KIND_STEP_CONFIRMED, 2, b"abcdefgh");
        for cut in [
            1usize,
            HEADER_LEN - 1,
            HEADER_LEN,
            frame.len() - 1,
            frame.len() - 4,
        ] {
            let bytes = &frame[..cut];
            let scan = scan_journal(bytes).unwrap();
            assert!(scan.tail.is_some(), "cut={cut} should be a tail");
            if cut >= HEADER_LEN {
                let tail = scan.tail.unwrap();
                assert_eq!(tail.frame_kind, Some(KIND_STEP_CONFIRMED));
                assert_eq!(tail.seq, Some(2));
            }
        }
    }

    #[test]
    fn complete_frame_bad_crc_is_corruption_not_tail() {
        let mut frame = encode_frame(KIND_STEP_CONFIRMED, 2, b"abcdefgh");
        let last = frame.len() - 1;
        frame[last] ^= 0xFF;
        let error = scan_journal(&frame).unwrap_err();
        match error {
            ScanError::Checksum { kind, seq, .. } => {
                assert_eq!(kind, KIND_STEP_CONFIRMED);
                assert_eq!(seq, 2);
            }
            other => panic!("expected checksum error, got {other:?}"),
        }
    }

    #[test]
    fn contract_codecs_roundtrip_defaults() {
        let v = VerificationOptions::default();
        let text = verification_contract(&v);
        assert_eq!(parse_verification_contract(&text).unwrap(), v);
        let c = ComparisonOptions::default();
        let text = comparison_contract(&c);
        assert_eq!(parse_comparison_contract(&text).unwrap(), c);
    }
}
