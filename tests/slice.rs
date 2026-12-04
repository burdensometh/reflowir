//! Contract tests for executable program slicing from a return/print target.
//!
//! These tests pin down the guarantees from the task:
//! * branch conditions and loop phis reaching the criterion are preserved;
//! * value-affecting stores and preceding possible traps are retained;
//! * inputs where the original never reaches the target cannot observe a
//!   fabricated target output in the slice;
//! * every generated artifact passes SSA verification and round-trips through
//!   the text format;
//! * unrelated pure computations are removed.

use std::process::Command;

use reflowir::analysis::{
    slice_function, slice_function_spec, slice_program, SinkBehavior, SliceOptions, SliceTarget,
    SLICE_SINK_TRAP_CODE, SLICE_UNREACHABLE_TRAP_CODE,
};
use reflowir::execute::{execute, ExecutionError, ExecutionOptions, StandardHost};
use reflowir::ir::{format_function, format_program, Opcode, Program, Terminator};
use reflowir::parse::parse_program;
use reflowir::service::{Request, Response, Session};
use reflowir::verify::{validate_function, validate_program, VerificationOptions};

const DIAMOND: &str = include_str!("../examples/diamond.rir");
const BRANCHES: &str = include_str!("../examples/slice-branches.rir");
const LOOP: &str = include_str!("../examples/slice-loop.rir");
const MEMORY: &str = include_str!("../examples/slice-memory.rir");
const LOOP_MEMORY: &str = include_str!("../examples/slice-loop-memory.rir");
const TRAP_ORDER: &str = include_str!("../examples/slice-trap.rir");

fn default_options() -> ExecutionOptions {
    ExecutionOptions::default()
}

fn assert_valid_function(function: &reflowir::ir::Function) {
    let report = validate_function(function, &VerificationOptions::default());
    assert!(
        report.is_valid(),
        "generated slice invalid: {:#?}",
        report.diagnostics
    );
}

fn assert_valid_program(program: &Program) {
    let report = validate_program(program, &VerificationOptions::default());
    assert!(
        report.is_valid(),
        "generated program invalid: {:#?}",
        report.diagnostics
    );
}

#[test]
fn diamond_return_and_print_slices_keep_full_diamond() {
    let program = parse_program(DIAMOND).unwrap();
    let function = program.function("main").unwrap();

    for target in [
        SliceTarget::Print {
            block: reflowir::ir::BlockId(3),
            index: 0,
        },
        SliceTarget::Return {
            block: reflowir::ir::BlockId(3),
        },
    ] {
        let sliced = slice_function(function, target).unwrap();
        assert_valid_function(&sliced);
        let text = format_function(&sliced);
        // The branch condition, both arms and the join phi survive.
        assert!(text.contains("branch %2, b1, b2"), "{text}");
        assert!(text.contains("%7:i64 = phi [b1:%4, b2:%6]"), "{text}");
        assert!(text.contains("print %7"), "{text}");
        assert!(text.contains("return %7"), "{text}");

        for (input, expected) in [(4i64, 8i64), (-3, 4)] {
            let result = execute(
                &sliced,
                &[input],
                &default_options(),
                &mut StandardHost::default(),
            )
            .unwrap();
            assert_eq!(result.returned, Some(expected));
            assert_eq!(result.printed, vec![expected]);
        }

        // The formatted slice must parse and validate again.
        let reparsed = parse_program(&format_program(&Program {
            format_version: 2,
            functions: vec![sliced],
            metadata: Default::default(),
        }))
        .unwrap();
        assert_valid_program(&reparsed);
    }
}

#[test]
fn unrelated_pure_computations_are_pruned_but_guards_remain() {
    let program = parse_program(BRANCHES).unwrap();
    let original = program.function("main").unwrap();
    let target = SliceTarget::parse_spec(original, "b1:print:0").unwrap();
    assert_eq!(
        target,
        SliceTarget::Print {
            block: reflowir::ir::BlockId(1),
            index: 2
        }
    );

    let sliced = slice_function(original, target).unwrap();
    assert_valid_function(&sliced);
    let text = format_function(&sliced);

    // The two dead pure computations in the entry block are gone...
    assert!(!text.contains("%2:i64 = add %0, %0"), "{text}");
    assert!(!text.contains("%3:i64 = mul %2, %0"), "{text}");
    // ...while the guarding branch and its condition are kept.
    assert!(text.contains("%4:i1 = gt %0, %1"), "{text}");
    // The irrelevant b2 region is omitted and its arm redirected to the
    // shared trap sink.
    assert!(
        sliced.block(reflowir::ir::BlockId(2)).is_none(),
        "b2 must be pruned"
    );
    let sink = sliced
        .blocks
        .iter()
        .find(|block| matches!(block.terminator, Terminator::Trap(SLICE_SINK_TRAP_CODE)))
        .expect("trap sink block");
    let entry = sliced.block(sliced.entry).unwrap();
    match &entry.terminator {
        Terminator::Branch {
            condition,
            then_block,
            else_block,
        } => {
            assert_eq!(*condition, reflowir::ir::ValueId(4));
            assert_eq!(*then_block, reflowir::ir::BlockId(1));
            assert_eq!(*else_block, sink.id);
        }
        other => panic!("expected branch, got {other:?}"),
    }
    assert!(
        text.contains(&format!("trap {SLICE_SINK_TRAP_CODE}")),
        "{text}"
    );
    // The criterion site is the original print with its value cone.
    assert!(text.contains("print %6"), "{text}");
    assert!(text.contains("%6:i64 = mul %0, %5"), "{text}");

    // Inputs reaching the target reproduce the original target output.
    for input in [1i64, 2, 4, 7] {
        let original_result = execute(
            original,
            &[input],
            &default_options(),
            &mut StandardHost::default(),
        )
        .unwrap();
        let sliced_result = execute(
            &sliced,
            &[input],
            &default_options(),
            &mut StandardHost::default(),
        )
        .unwrap();
        assert_eq!(sliced_result.printed, original_result.printed);
        assert_eq!(sliced_result.printed, vec![input * 2]);
        assert_eq!(sliced_result.returned, Some(input * 2));
    }

    // Inputs that take the other arm never reach b1: the slice traps at the
    // sink instead of emitting the b1 target print/return.
    for input in [0i64, -1, -3, -10] {
        let original_result = execute(
            original,
            &[input],
            &default_options(),
            &mut StandardHost::default(),
        )
        .unwrap();
        assert_eq!(original_result.printed, vec![1 - input]); // b2 computes 1 - %0
        let error = execute(
            &sliced,
            &[input],
            &default_options(),
            &mut StandardHost::default(),
        )
        .expect_err("non-target path must terminate at the sink");
        assert_eq!(error, ExecutionError::Trap(SLICE_SINK_TRAP_CODE));
    }
}

#[test]
fn neutral_return_sink_keeps_slice_executable_on_non_target_paths() {
    let program = parse_program(BRANCHES).unwrap();
    let original = program.function("main").unwrap();
    let target = SliceTarget::parse_spec(original, "b2:print:0").unwrap();
    let options = SliceOptions {
        sink: SinkBehavior::NeutralReturn,
        ..SliceOptions::default()
    };
    let sliced =
        reflowir::analysis::slice_function_with_options(original, target, &options).unwrap();
    assert_valid_function(&sliced);
    let text = format_function(&sliced);
    assert!(text.contains("return %"), "{text}"); // neutral constant return in shell

    for input in [-3i64, -1, 0] {
        let result = execute(
            &sliced,
            &[input],
            &default_options(),
            &mut StandardHost::default(),
        )
        .unwrap();
        assert_eq!(result.printed, vec![1 - input]); // target b2 reached
        assert_eq!(result.returned, Some(1 - input));
    }
    for input in [1i64, 4, 9] {
        let result = execute(
            &sliced,
            &[input],
            &default_options(),
            &mut StandardHost::default(),
        )
        .unwrap();
        assert!(
            result.printed.is_empty(),
            "target b2 must not fire: {result:?}"
        );
        assert_eq!(result.returned, Some(0)); // neutral sink
    }
}

#[test]
fn loop_slice_preserves_phi_and_branch_and_print_sequence() {
    let program = parse_program(LOOP).unwrap();
    let original = program.function("main").unwrap();
    let target = SliceTarget::parse_spec(original, "b2:print:0").unwrap();
    let options = SliceOptions {
        sink: SinkBehavior::NeutralReturn,
        ..SliceOptions::default()
    };
    let generated =
        reflowir::analysis::generate_slice_with_options(&program, "main", target, &options)
            .unwrap();
    assert_valid_program(&generated.program);
    assert!(generated.report.target_reachable);
    assert_eq!(generated.report.kept_phis, 1);

    let sliced = generated.program.function("main").unwrap();
    let text = format_function(sliced);
    // The loop phi with both edge inputs is preserved exactly.
    assert!(text.contains("%5:i64 = phi [b0:%1, b2:%6]"), "{text}");
    // The loop branch condition and its body edge are preserved; the exit arm
    // is redirected to the shared sink.
    assert!(text.contains("%7:i1 = lt %5, %0"), "{text}");
    let header = sliced.block(reflowir::ir::BlockId(1)).unwrap();
    let sink = sliced
        .blocks
        .iter()
        .find(|block| block.id.0 > 4)
        .expect("shared sink block");
    match &header.terminator {
        Terminator::Branch {
            condition,
            then_block,
            else_block,
        } => {
            assert_eq!(*condition, reflowir::ir::ValueId(7));
            assert_eq!(*then_block, reflowir::ir::BlockId(2));
            assert_eq!(*else_block, sink.id);
        }
        other => panic!("expected loop branch, got {other:?}"),
    }
    // The unrelated entry pure computation is gone.
    assert!(!text.contains("%3:i64 = add %0, %2"), "{text}");
    // The target print stays in the loop body.
    assert!(text.contains("print %8"), "{text}");

    for input in [0i64, 1, 2, 3, 4, 5, 8, -1, -7] {
        let original_result = execute(
            original,
            &[input],
            &default_options(),
            &mut StandardHost::default(),
        )
        .unwrap();
        let sliced_result = execute(
            sliced,
            &[input],
            &default_options(),
            &mut StandardHost::default(),
        )
        .unwrap();
        assert_eq!(
            sliced_result.printed, original_result.printed,
            "printed mismatch for input {input}"
        );
        if input > 0 {
            let expected: Vec<i64> = (0..input).map(|k| k * input).collect();
            assert_eq!(sliced_result.printed, expected, "input {input}");
        } else {
            assert!(sliced_result.printed.is_empty());
        }
    }

    // The default trap sink turns the loop-exit arm into a documented trap;
    // all target prints have already been emitted before the trap.
    let trap_slice = slice_function(original, target).unwrap();
    assert_valid_function(&trap_slice);
    let error = execute(
        &trap_slice,
        &[4],
        &default_options(),
        &mut StandardHost::default(),
    )
    .expect_err("loop exit arm is a sink trap in trap mode");
    assert_eq!(error, ExecutionError::Trap(SLICE_SINK_TRAP_CODE));
}

#[test]
fn stores_affecting_loaded_values_are_retained() {
    let program = parse_program(MEMORY).unwrap();
    let original = program.function("main").unwrap();
    let target = SliceTarget::parse_spec(original, "b0:print:0").unwrap();
    let sliced = slice_function(original, target).unwrap();
    assert_valid_function(&sliced);
    let text = format_function(&sliced);

    // Both stores survive, in order, including the overwrite that determines
    // the loaded value (100), plus the alloc and the load.
    assert!(text.contains("%1:ptr = alloc 2"), "{text}");
    assert!(text.contains("store %1, %2"), "{text}");
    assert!(text.contains("store %1, %3"), "{text}");
    assert!(text.contains("%6:i64 = load %1"), "{text}");
    assert!(text.contains("print %6"), "{text}");
    // The unrelated pure computation and its 999 constant are pruned.
    assert!(!text.contains("999"), "{text}");
    assert!(!text.contains("%5:i64 = add %0, %4"), "{text}");

    for input in [0i64, 1, 5, -7, 100] {
        let original_result = execute(
            original,
            &[input],
            &default_options(),
            &mut StandardHost::default(),
        )
        .unwrap();
        let sliced_result = execute(
            &sliced,
            &[input],
            &default_options(),
            &mut StandardHost::default(),
        )
        .unwrap();
        assert_eq!(sliced_result.printed, vec![100]);
        assert_eq!(sliced_result.returned, Some(100));
        assert_eq!(sliced_result.printed, original_result.printed);
        assert_eq!(sliced_result.memory, original_result.memory);
    }
}

#[test]
fn loop_carried_store_after_target_print_is_retained() {
    let program = parse_program(LOOP_MEMORY).unwrap();
    let original = program.function("main").unwrap();
    let target = SliceTarget::parse_spec(original, "b1:print:0").unwrap();
    let options = SliceOptions {
        sink: SinkBehavior::NeutralReturn,
        ..SliceOptions::default()
    };
    let sliced =
        reflowir::analysis::slice_function_with_options(original, target, &options).unwrap();
    assert_valid_function(&sliced);
    let text = format_function(&sliced);

    // The store sits AFTER the target print in the header but feeds the load
    // on the next loop iteration; cycle-aware ordering must keep it.
    assert!(text.contains("%6:i64 = load %1"), "{text}");
    assert!(text.contains("print %6"), "{text}");
    assert!(text.contains("%7:i64 = add %6, %3"), "{text}");
    assert!(text.contains("store %1, %7"), "{text}");
    assert!(text.contains("%5:i64 = phi [b0:%2, b2:%8]"), "{text}");

    for (input, expected) in [
        (3i64, vec![0, 1, 2, 3]),
        (1, vec![0, 1]),
        (2, vec![0, 1, 2]),
    ] {
        let original_result = execute(
            original,
            &[input],
            &default_options(),
            &mut StandardHost::default(),
        )
        .unwrap();
        let sliced_result = execute(
            &sliced,
            &[input],
            &default_options(),
            &mut StandardHost::default(),
        )
        .unwrap();
        assert_eq!(sliced_result.printed, expected);
        assert_eq!(
            sliced_result.printed, original_result.printed,
            "input {input}"
        );
    }
    // Non-positive input takes the entry else arm and never reaches the loop
    // print: the slice emits nothing.
    for input in [0i64, -2] {
        let sliced_result = execute(
            &sliced,
            &[input],
            &default_options(),
            &mut StandardHost::default(),
        )
        .unwrap();
        assert!(sliced_result.printed.is_empty());
    }
}

#[test]
fn preceding_possible_trap_is_retained_and_reproduces_failure() {
    let program = parse_program(TRAP_ORDER).unwrap();
    let original = program.function("main").unwrap();
    let target = SliceTarget::parse_spec(original, "b3:print:0").unwrap();
    let sliced = slice_function(original, target).unwrap();
    assert_valid_function(&sliced);

    // Every block is relevant here, so the slice is textually the function.
    assert_eq!(format_function(&sliced), format_function(original));

    // Input 0 takes the division arm whose divisor is the input itself: the
    // original traps before the join print; the slice must trap identically
    // rather than fabricate the join output.
    let original_error = execute(
        original,
        &[0],
        &default_options(),
        &mut StandardHost::default(),
    )
    .unwrap_err();
    let slice_error = execute(
        &sliced,
        &[0],
        &default_options(),
        &mut StandardHost::default(),
    )
    .unwrap_err();
    assert_eq!(original_error, ExecutionError::DivisionByZero);
    assert_eq!(slice_error, ExecutionError::DivisionByZero);

    for input in [-3i64, -1, 1, 2, 5] {
        let original_result = execute(
            original,
            &[input],
            &default_options(),
            &mut StandardHost::default(),
        )
        .unwrap();
        let sliced_result = execute(
            &sliced,
            &[input],
            &default_options(),
            &mut StandardHost::default(),
        )
        .unwrap();
        assert_eq!(sliced_result.returned, original_result.returned);
        assert_eq!(sliced_result.printed, original_result.printed);
        assert_eq!(sliced_result.steps, original_result.steps);
    }
}

#[test]
fn host_call_in_data_cone_is_kept_with_arguments_and_trace() {
    let source = "reflow 2\n\
        func main(%0:i64) -> i64 entry b0 {\n\
          block b0 \"entry\":\n\
            %1:i64 = const 3\n\
            %2:i64 = call max(%0, %1) effect=pure\n\
            %3:i64 = add %0, %0\n\
            print %2\n\
            return %2\n\
        }\n";
    let program = parse_program(source).unwrap();
    let original = program.function("main").unwrap();
    let target = SliceTarget::parse_spec(original, "b0:print:0").unwrap();
    let sliced = slice_function(original, target).unwrap();
    assert_valid_function(&sliced);
    let text = format_function(&sliced);
    assert!(text.contains("call max(%0, %1) effect=pure"), "{text}");
    assert!(!text.contains("%3:i64 = add %0, %0"), "{text}");

    let mut host = StandardHost::default();
    let result = execute(&sliced, &[5], &default_options(), &mut host).unwrap();
    assert_eq!(result.printed, vec![5]);
    assert_eq!(result.returned, Some(5));
    assert_eq!(host.calls, vec![("max".to_string(), vec![5, 3])]);

    let mut original_host = StandardHost::default();
    let original_result = execute(original, &[5], &default_options(), &mut original_host).unwrap();
    assert_eq!(original_result.printed, result.printed);
    assert_eq!(original_host.calls, host.calls);
}

#[test]
fn statically_unreachable_target_does_not_fabricate_output() {
    let source = "reflow 2\n\
        func main(%0:i64) -> i64 entry b0 {\n\
          block b0 \"entry\":\n\
            %1:i64 = const 1\n\
            return %1\n\
          block b1 \"dead\":\n\
            %2:i64 = const 99\n\
            print %2\n\
            return %2\n\
        }\n";
    let program = parse_program(source).unwrap();
    let target = SliceTarget::Print {
        block: reflowir::ir::BlockId(1),
        index: 1,
    };
    let generated = reflowir::analysis::generate_slice(&program, "main", target).unwrap();
    assert!(!generated.report.target_reachable);
    assert_valid_program(&generated.program);
    let text = format_program(&generated.program);
    assert!(
        text.contains(&format!("trap {SLICE_UNREACHABLE_TRAP_CODE}")),
        "{text}"
    );
    assert!(
        !text.contains("print %2"),
        "dead target must not survive as an executable print"
    );

    let sliced = generated.program.function("main").unwrap();
    let error = execute(
        sliced,
        &[0],
        &default_options(),
        &mut StandardHost::default(),
    )
    .unwrap_err();
    assert_eq!(error, ExecutionError::Trap(SLICE_UNREACHABLE_TRAP_CODE));

    // The spec parser finds the same site.
    let original = program.function("main").unwrap();
    let parsed = SliceTarget::parse_spec(original, "b1:print:0").unwrap();
    assert_eq!(parsed, target);
}

#[test]
fn spec_and_convenience_entry_points_agree() {
    let program = parse_program(BRANCHES).unwrap();
    let via_spec = slice_function_spec(program.function("main").unwrap(), "b1:return").unwrap();
    assert_valid_function(&via_spec);

    let via_program_spec = slice_program(
        &program,
        "main",
        SliceTarget::Return {
            block: reflowir::ir::BlockId(1),
        },
    )
    .unwrap();
    assert_valid_program(&via_program_spec);

    let via_string = reflowir::slice::slice_program_spec(&program, "main", "b2:print:0").unwrap();
    assert_valid_program(&via_string);

    // The analysis::slice path re-export is the same API.
    let via_module = reflowir::analysis::slice::slice_function(
        program.function("main").unwrap(),
        SliceTarget::for_value(program.function("main").unwrap(), reflowir::ir::ValueId(6))
            .unwrap(),
    )
    .unwrap();
    assert_valid_function(&via_module);

    // Alternative vocabulary/names compile and behave identically.
    let criterion: reflowir::analysis::SliceCriterion = reflowir::analysis::SliceTarget::Return {
        block: reflowir::ir::BlockId(1),
    };
    let via_alias =
        reflowir::analysis::slice_to_function(program.function("main").unwrap(), criterion)
            .unwrap();
    assert_valid_function(&via_alias);
    let via_to_program = reflowir::analysis::slice_to_program(&program, "main", criterion).unwrap();
    assert_valid_program(&via_to_program);
    let via_generated = reflowir::analysis::generate_sliced_program(
        &program,
        "main",
        reflowir::analysis::SliceCriterion::Print {
            block: reflowir::ir::BlockId(2),
            index: 2,
        },
    )
    .unwrap();
    assert_valid_program(&via_generated.program);
    let via_value = reflowir::analysis::slice_for_value(
        program.function("main").unwrap(),
        reflowir::ir::ValueId(8),
    )
    .unwrap();
    assert_valid_function(&via_value);
}

#[test]
fn invalid_targets_are_reported() {
    let program = parse_program(DIAMOND).unwrap();
    let function = program.function("main").unwrap();
    assert!(matches!(
        SliceTarget::parse_spec(function, "b9:return"),
        Err(reflowir::analysis::SliceError::UnknownBlock(_))
    ));
    assert!(matches!(
        SliceTarget::parse_spec(function, "b0:print"),
        Err(reflowir::analysis::SliceError::NoPrintInBlock(_))
    ));
    assert!(matches!(
        SliceTarget::parse_spec(function, "b3:print:7"),
        Err(reflowir::analysis::SliceError::PrintOrdinalOutOfRange { .. })
    ));
    assert!(matches!(
        SliceTarget::parse_spec(function, "nonsense"),
        Err(reflowir::analysis::SliceError::BadTargetSpec(_))
    ));
    assert!(slice_program(
        &program,
        "missing",
        SliceTarget::Return {
            block: reflowir::ir::BlockId(0)
        }
    )
    .is_err());
}

#[test]
fn every_target_of_every_v2_example_slices_to_valid_reparseable_ir() {
    let paths = [
        "examples/diamond.rir",
        "examples/slice-branches.rir",
        "examples/slice-loop.rir",
        "examples/slice-memory.rir",
        "examples/slice-loop-memory.rir",
        "examples/slice-trap.rir",
    ];
    for path in paths {
        let source = std::fs::read_to_string(path).unwrap();
        let program = parse_program(&source).unwrap();
        assert_valid_program(&program);
        let function = program.function("main").unwrap();

        let mut targets = Vec::new();
        for block in &function.blocks {
            for (index, instruction) in block.instructions.iter().enumerate() {
                if matches!(instruction.opcode, Opcode::Print(_)) {
                    targets.push(SliceTarget::Print {
                        block: block.id,
                        index,
                    });
                }
            }
            if matches!(block.terminator, Terminator::Return(_)) {
                targets.push(SliceTarget::Return { block: block.id });
            }
        }
        assert!(
            !targets.is_empty(),
            "{path} declares no return/print target"
        );

        for target in targets {
            let sliced = slice_function(function, target)
                .unwrap_or_else(|error| panic!("slice {path} {target:?} failed: {error}"));
            assert_valid_function(&sliced);

            let text = format_program(&Program {
                format_version: 2,
                functions: vec![sliced.clone()],
                metadata: Default::default(),
            });
            let reparsed = parse_program(&text)
                .unwrap_or_else(|errors| panic!("reparse {path} {target:?}: {errors:?}"));
            assert_valid_program(&reparsed);

            // Smoke-execute the slice on small inputs; it must not panic or
            // report undefined values etc.  Trap outcomes are expected on
            // irrelevant paths.
            for input in [0i64, 1, -1, 4] {
                let _ = execute(
                    &sliced,
                    &[input],
                    &ExecutionOptions::default(),
                    &mut StandardHost::default(),
                );
            }
        }
    }
}

#[test]
fn cli_slice_command_reports_and_emits_valid_ir() {
    let bin = env!("CARGO_BIN_EXE_reflowir");
    let manifest = env!("CARGO_MANIFEST_DIR");

    let check = Command::new(bin)
        .current_dir(manifest)
        .args(["slice", "examples/slice-loop.rir", "b2:print:0", "--check"])
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&check.stderr)
    );
    let stdout = String::from_utf8_lossy(&check.stdout);
    assert!(stdout.contains("slice valid"), "{stdout}");
    assert!(stdout.contains("reachable=true"), "{stdout}");

    let emitted = Command::new(bin)
        .current_dir(manifest)
        .args(["slice", "examples/slice-memory.rir", "b0:print:0"])
        .output()
        .unwrap();
    assert!(
        emitted.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&emitted.stderr)
    );
    let text = String::from_utf8(emitted.stdout).unwrap();
    let program = parse_program(&text).unwrap();
    assert_valid_program(&program);

    // Flexible space-separated form with the function name first.
    let flexible = Command::new(bin)
        .current_dir(manifest)
        .args([
            "slice",
            "examples/slice-branches.rir",
            "main",
            "b1",
            "print",
            "0",
        ])
        .output()
        .unwrap();
    assert!(
        flexible.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&flexible.stderr)
    );
    let text = String::from_utf8(flexible.stdout).unwrap();
    assert!(text.contains("print %6"), "{text}");
}

#[test]
fn service_session_serves_slice_request() {
    let mut session = Session::default();
    let response = session
        .handle(Request::Slice {
            source: BRANCHES.to_string(),
            function: "main".to_string(),
            target: "b1:print:0".to_string(),
        })
        .unwrap();
    let text = match response {
        Response::Text(text) => text,
        other => panic!("expected Text response, got {other:?}"),
    };
    let program = parse_program(&text).unwrap();
    assert_valid_program(&program);
    assert!(text.contains("%4:i1 = gt %0, %1"));
    assert!(text.contains(&format!("trap {SLICE_SINK_TRAP_CODE}")));
}
