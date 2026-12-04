//! Per-function integer arithmetic contracts (`IntegerRule`).
//!
//! These tests pin the product contract from the task: one IR file may mix
//! wrapping and strict functions; each function publicly carries its rule
//! through parse/print/save-reopen/extraction; division by zero and illegal
//! shifts remain dedicated errors in both modes; optimization folds with the
//! containing function's rule only; and differential reports explain both
//! sides' contracts.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use reflowir::compare::{compare_functions, ComparisonOptions, InputDomain};
use reflowir::execute::{execute, ExecutionError, ExecutionOptions, StandardHost};
use reflowir::ir::{
    diff_functions, format_function, format_program, DifferenceKind, IntegerRule, Opcode,
    ValueId,
};
use reflowir::parse::{format_v1, parse_program};
use reflowir::rewrite::{LocalConstantFolding, Pass, PassContext};
use reflowir::service::{Request, Response, Session};
use reflowir::Engine;

const MIXED_EXAMPLE: &str = include_str!("../examples/integer-contracts.rir");
const STRICT_PAIR: &str = include_str!("../examples/contract-strict.rir");
const WRAP_PAIR: &str = include_str!("../examples/contract-wrap.rir");
const LEGACY_V1: &str = include_str!("../examples/legacy-diamond.rir1");

const FOLD_MIXED: &str = r#"reflow 2

func wrap_const() -> i64 integer=wrap entry b0 {
  block b0 "entry":
    %0:i64 = const 9223372036854775807
    %1:i64 = const 1
    %2:i64 = add %0, %1
    return %2
}

func strict_const() -> i64 integer=strict entry b0 {
  block b0 "entry":
    %0:i64 = const 9223372036854775807
    %1:i64 = const 1
    %2:i64 = add %0, %1
    return %2
}

func wrap_div0() -> i64 integer=wrap entry b0 {
  block b0 "entry":
    %0:i64 = const 42
    %1:i64 = const 0
    %2:i64 = div %0, %1
    return %2
}

func wrap_bad_shift() -> i64 integer=wrap entry b0 {
  block b0 "entry":
    %0:i64 = const 1
    %1:i64 = const 64
    %2:i64 = shl %0, %1
    return %2
}
"#;

const STRICT_TRAPS: &str = r#"reflow 2

func strict_div0(%0:i64) -> i64 integer=strict entry b0 {
  block b0 "entry":
    %1:i64 = const 0
    %2:i64 = div %0, %1
    return %2
}

func strict_bad_shift(%0:i64) -> i64 integer=strict entry b0 {
  block b0 "entry":
    %1:i64 = const 64
    %2:i64 = shr %0, %1
    return %2
}

func strict_rem0(%0:i64) -> i64 integer=strict entry b0 {
  block b0 "entry":
    %1:i64 = const 0
    %2:i64 = rem %0, %1
    return %2
}
"#;

fn parse(source: &str) -> reflowir::ir::Program {
    parse_program(source).expect("valid IR")
}

fn run(function: &reflowir::ir::Function, args: &[i64]) -> Result<reflowir::execute::ExecutionResult, ExecutionError> {
    execute(
        function,
        args,
        &ExecutionOptions::default(),
        &mut StandardHost::default(),
    )
}

fn temp_path(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "reflowir-contract-{label}-{}-{}.rir",
        std::process::id(),
        label
    ))
}

#[test]
fn mixed_file_declares_each_function_rule() {
    let program = parse(MIXED_EXAMPLE);
    assert_eq!(program.function("main").unwrap().integer_rule, IntegerRule::Wrap);
    assert_eq!(program.function("wrap_add").unwrap().integer_rule, IntegerRule::Wrap);
    assert_eq!(program.function("strict_add").unwrap().integer_rule, IntegerRule::Strict);
    // Omitting the attribute defaults to the historical checked behavior.
    assert_eq!(program.function("legacy_add").unwrap().integer_rule, IntegerRule::Strict);
    assert_eq!(program.function("wrap_div_zero").unwrap().integer_rule, IntegerRule::Wrap);

    let report = Engine::default().validate(&program);
    assert!(report.is_valid(), "{:#?}", report.diagnostics);
}

#[test]
fn wrap_function_wraps_overflow_while_strict_and_default_trap() {
    let program = parse(MIXED_EXAMPLE);
    let max = i64::MAX;

    let wrap = program.function("wrap_add").unwrap();
    assert_eq!(run(wrap, &[max]).unwrap().returned, Some(i64::MIN));
    assert_eq!(run(wrap, &[0]).unwrap().returned, Some(1));
    assert_eq!(run(wrap, &[-1]).unwrap().returned, Some(0));

    let strict = program.function("strict_add").unwrap();
    assert!(matches!(run(strict, &[max]), Err(ExecutionError::ArithmeticOverflow)));
    assert_eq!(run(strict, &[41]).unwrap().returned, Some(42));

    // Old file style (rule omitted) behaves exactly like strict today.
    let legacy = program.function("legacy_add").unwrap();
    assert!(matches!(run(legacy, &[max]), Err(ExecutionError::ArithmeticOverflow)));
    assert_eq!(run(legacy, &[41]).unwrap().returned, Some(42));

    // Wrapping also covers the signed division overflow edge.
    let min_div = program.function("wrap_min_div").unwrap();
    assert_eq!(run(min_div, &[i64::MIN]).unwrap().returned, Some(i64::MIN));
}

#[test]
fn division_by_zero_and_illegal_shift_are_dedicated_errors_in_both_rules() {
    let mixed = parse(MIXED_EXAMPLE);

    let wrap_div0 = mixed.function("wrap_div_zero").unwrap();
    assert!(matches!(run(wrap_div0, &[42]), Err(ExecutionError::DivisionByZero)));

    let wrap_bad = mixed.function("wrap_bad_shift").unwrap();
    assert!(matches!(run(wrap_bad, &[1]), Err(ExecutionError::InvalidShift(64))));

    let strict = parse(STRICT_TRAPS);
    assert!(matches!(
        run(strict.function("strict_div0").unwrap(), &[7]),
        Err(ExecutionError::DivisionByZero)
    ));
    assert!(matches!(
        run(strict.function("strict_rem0").unwrap(), &[7]),
        Err(ExecutionError::DivisionByZero)
    ));
    assert!(matches!(
        run(strict.function("strict_bad_shift").unwrap(), &[1]),
        Err(ExecutionError::InvalidShift(64))
    ));
}

#[test]
fn rule_survives_text_roundtrip_and_file_reopen() {
    let program = parse(MIXED_EXAMPLE);
    let text = format_program(&program);

    // Save -> reopen through the public parser.  Spans are source-location
    // metadata and are not part of the canonical printed form, so the stable
    // round-trip invariant is: formatting the reparsed program reproduces the
    // saved text byte-for-byte (the rule is semantic data and travels with it).
    let reopened = parse(&text);
    assert_eq!(format_program(&reopened), text);
    for name in ["main", "wrap_add", "strict_add", "legacy_add", "wrap_div_zero"] {
        assert_eq!(
            program.function(name).unwrap().integer_rule,
            reopened.function(name).unwrap().integer_rule,
            "rule for `{name}` must survive parse/print roundtrip"
        );
    }

    // Save to a real file and reload through the Engine (the product path).
    let path = temp_path("roundtrip");
    fs::write(&path, &text).unwrap();
    let loaded = Engine::default().load(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(loaded.function("wrap_add").unwrap().integer_rule, IntegerRule::Wrap);
    assert_eq!(loaded.function("strict_add").unwrap().integer_rule, IntegerRule::Strict);
    assert_eq!(
        Engine::default()
            .execute(&loaded, "wrap_add", &[i64::MAX])
            .unwrap()
            .returned,
        Some(i64::MIN)
    );
    assert!(matches!(
        Engine::default().execute(&loaded, "strict_add", &[i64::MAX]),
        Err(reflowir::EngineError::Execute(ExecutionError::ArithmeticOverflow))
    ));
    let _ = fs::remove_file(&path);
}

#[test]
fn rule_survives_independent_function_extraction() {
    let program = parse(MIXED_EXAMPLE);

    // `format_function` emits the rule in the header; the bare function text
    // (no `reflow 2` header) must parse as a standalone extracted function.
    let wrap_text = format_function(program.function("wrap_add").unwrap());
    assert!(wrap_text.contains("integer=wrap"), "extracted text: {wrap_text}");
    let extracted_wrap = parse(&wrap_text);
    let extracted_fn = extracted_wrap.function("wrap_add").unwrap();
    assert_eq!(extracted_fn.integer_rule, IntegerRule::Wrap);
    assert_eq!(run(extracted_fn, &[i64::MAX]).unwrap().returned, Some(i64::MIN));

    let strict_text = format_function(program.function("strict_add").unwrap());
    assert!(strict_text.contains("integer=strict"));
    let extracted_strict = parse(&strict_text);
    assert_eq!(
        extracted_strict.function("strict_add").unwrap().integer_rule,
        IntegerRule::Strict
    );
    assert!(matches!(
        run(extracted_strict.function("strict_add").unwrap(), &[i64::MAX]),
        Err(ExecutionError::ArithmeticOverflow)
    ));

    // Rust-level extraction: cloning/moving the Function carries the field.
    let cloned = program.function("wrap_div_zero").unwrap().clone();
    assert_eq!(cloned.integer_rule, IntegerRule::Wrap);
    assert!(matches!(run(&cloned, &[1]), Err(ExecutionError::DivisionByZero)));
}

#[test]
fn legacy_v1_migration_keeps_strict_contract() {
    let program = parse(LEGACY_V1);
    for function in &program.functions {
        assert_eq!(function.integer_rule, IntegerRule::Strict, "v1 `{}`", function.name);
    }
    let text = format_program(&program);
    assert!(text.contains("integer=strict"));
    // The saved v2 text reopens with the same canonical form and rule.
    let reopened = parse(&text);
    assert_eq!(format_program(&reopened), text);
    for function in &reopened.functions {
        assert_eq!(function.integer_rule, IntegerRule::Strict);
    }
}

#[test]
fn v1_emitter_refuses_to_drop_a_wrapping_contract() {
    // The mixed example's first function (`main`) is already wrapping.
    let program = parse(MIXED_EXAMPLE);
    let error = format_v1(&program).expect_err("v1 cannot encode the wrap rule");
    assert!(error.message.contains("integer rule"), "{}", error.message);
    assert!(error.message.contains("`wrap`"), "{}", error.message);

    // The guard scans every function, not just the first.
    let ordered = parse(
        r#"reflow 2

func strict_first() -> i64 integer=strict entry b0 {
  block b0 "e":
    %0:i64 = const 0
    return %0
}

func wrap_second() -> i64 integer=wrap entry b0 {
  block b0 "e":
    %0:i64 = const 1
    return %0
}
"#,
    );
    let error = format_v1(&ordered).expect_err("a later wrap function must be rejected");
    assert!(error.message.contains("wrap_second"), "{}", error.message);

    // A strict-only program still emits v1 exactly as before.
    let strict_only = parse(STRICT_PAIR);
    assert!(format_v1(&strict_only).is_ok());
}

#[test]
fn parser_accepts_rule_aliases_and_rejects_unknown_rule() {
    let aliases = [
        ("integer=wrap", IntegerRule::Wrap),
        ("arith=wrapping", IntegerRule::Wrap),
        ("overflow=wrap-around", IntegerRule::Wrap),
        ("contract=checked", IntegerRule::Strict),
        ("int-rule=strict", IntegerRule::Strict),
        ("integer_rule=wrap", IntegerRule::Wrap),
        ("wrap", IntegerRule::Wrap),
        ("checked", IntegerRule::Strict),
    ];
    for (attribute, expected) in aliases {
        let source = format!(
            "reflow 2\nfunc f(%0:i64) -> i64 {attribute} entry b0 {{\n  block b0 \"e\":\n    return %0\n}}\n"
        );
        let program = parse(&source);
        assert_eq!(program.function("f").unwrap().integer_rule, expected, "{attribute}");
    }

    let bad = "reflow 2\nfunc f() -> i64 integer=bogus entry b0 {\n  block b0 \"e\":\n    %0:i64 = const 0\n    return %0\n}\n";
    assert!(parse_program(bad).is_err(), "unknown rule value must be a parse error");

    let unknown_attr = "reflow 2\nfunc f() -> i64 color=blue entry b0 {\n  block b0 \"e\":\n    %0:i64 = const 0\n    return %0\n}\n";
    assert!(parse_program(unknown_attr).is_err(), "unknown header attribute must error");
}

#[test]
fn constant_folding_uses_each_function_rule_and_never_crosses() {
    let mut program = parse(FOLD_MIXED);

    // Wrap function: the overflowing constant add folds to the wrapped const.
    let wrap = program.function_mut("wrap_const").unwrap();
    let mut context = PassContext::default();
    assert!(LocalConstantFolding.run(wrap, &mut context).unwrap());
    let folded = wrap
        .blocks[0]
        .instructions
        .iter()
        .find(|inst| inst.result == Some(ValueId(2)))
        .expect("result %2");
    assert!(matches!(&folded.opcode, Opcode::Const(value) if *value == i64::MIN));
    assert_eq!(run(wrap, &[]).unwrap().returned, Some(i64::MIN));

    // Strict function: checked overflow cannot fold; the add remains and the
    // interpreter still raises the dedicated overflow error.
    let strict = program.function_mut("strict_const").unwrap();
    let changed = LocalConstantFolding.run(strict, &mut context).unwrap();
    assert!(!changed, "strict overflow must not be folded");
    let add = strict
        .blocks[0]
        .instructions
        .iter()
        .find(|inst| inst.result == Some(ValueId(2)))
        .expect("result %2");
    assert!(matches!(&add.opcode, Opcode::Binary { .. }));
    assert!(matches!(run(strict, &[]), Err(ExecutionError::ArithmeticOverflow)));

    // Trap-producing constant expressions are never folded away.
    for (name, expected) in [
        ("wrap_div0", ExecutionError::DivisionByZero),
        ("wrap_bad_shift", ExecutionError::InvalidShift(64)),
    ] {
        let function = program.function_mut(name).unwrap();
        LocalConstantFolding.run(function, &mut context).unwrap();
        let result = run(function, &[]);
        assert_eq!(result.err(), Some(expected), "{name} trap must survive folding");
    }
}

#[test]
fn engine_rewrite_preserves_contracts_and_folds_safely() {
    let program = parse(FOLD_MIXED);
    let report = Engine::default().rewrite(&program).expect("rewrite pipeline succeeds");

    // Every function keeps its declared rule after the full pass pipeline.
    assert_eq!(report.program.function("wrap_const").unwrap().integer_rule, IntegerRule::Wrap);
    assert_eq!(report.program.function("strict_const").unwrap().integer_rule, IntegerRule::Strict);

    // The folded wrapped constant is only ever present in wrap-flagged
    // functions: a fold produced under one contract cannot be misused by the
    // strict function in the same file.
    for function in &report.program.functions {
        let has_wrapped_const = function.blocks.iter().flat_map(|b| &b.instructions).any(|inst| {
            matches!(inst.opcode, Opcode::Const(value) if value == i64::MIN)
        });
        if has_wrapped_const {
            assert_eq!(
                function.integer_rule,
                IntegerRule::Wrap,
                "wrapped fold leaked into `{}` ({:?})",
                function.name,
                function.integer_rule
            );
        }
    }

    let engine = Engine::default();
    assert_eq!(engine.execute(&report.program, "wrap_const", &[]).unwrap().returned, Some(i64::MIN));
    assert!(matches!(
        engine.execute(&report.program, "strict_const", &[]),
        Err(reflowir::EngineError::Execute(ExecutionError::ArithmeticOverflow))
    ));
    assert!(matches!(
        engine.execute(&report.program, "wrap_div0", &[]),
        Err(reflowir::EngineError::Execute(ExecutionError::DivisionByZero))
    ));
    assert!(matches!(
        engine.execute(&report.program, "wrap_bad_shift", &[]),
        Err(reflowir::EngineError::Execute(ExecutionError::InvalidShift(64)))
    ));

    // The rewrite report text carries the rules for later save/reopen.
    assert!(report.text.contains("func wrap_const") && report.text.contains("integer=wrap"));
    assert!(report.text.contains("func strict_const") && report.text.contains("integer=strict"));
}

fn wide_options() -> ComparisonOptions {
    ComparisonOptions {
        domains: vec![InputDomain {
            minimum: i64::MIN,
            maximum: i64::MAX,
            interesting: vec![i64::MAX, i64::MIN, -1, 0, 1],
        }],
        ..ComparisonOptions::default()
    }
}

#[test]
fn differential_report_carries_and_explains_both_contracts() {
    let program = parse(MIXED_EXAMPLE);
    let strict = program.function("strict_add").unwrap();
    let wrap = program.function("wrap_add").unwrap();

    // Different contracts over a domain that reaches overflow -> divergence,
    // and the report names both sides' rules.
    let comparison = compare_functions(strict, wrap, &wide_options());
    assert!(!comparison.equivalent);
    let counterexample = comparison.counterexample.as_ref().expect("counterexample");
    assert_eq!(counterexample.input, vec![i64::MAX]);
    assert_eq!(comparison.contracts.baseline, IntegerRule::Strict);
    assert_eq!(comparison.contracts.candidate, IntegerRule::Wrap);
    assert!(!comparison.contracts.matching());
    let note = comparison.contracts.mismatch_note().expect("note");
    assert!(note.contains("strict") && note.contains("wrap"));
    let report = comparison.contract_report();
    assert!(report.contains("baseline integer rule `strict`"));
    assert!(report.contains("candidate integer rule `wrap`"));

    // Same contract on both sides stays equivalent even at overflow extremes:
    // strict-vs-strict traps identically, wrap-vs-wrap wraps identically.
    let strict_again = strict.clone();
    let same_strict = compare_functions(strict, &strict_again, &wide_options());
    assert!(same_strict.equivalent, "{:#?}", same_strict.counterexample);
    assert!(same_strict.contracts.matching());

    let wrap_again = wrap.clone();
    let same_wrap = compare_functions(wrap, &wrap_again, &wide_options());
    assert!(same_wrap.equivalent, "{:#?}", same_wrap.counterexample);
    assert!(same_wrap.contracts.matching());
    assert!(comparison.contracts.mismatch_note().is_some());
    assert!(same_wrap.contracts.mismatch_note().is_none());
}

#[test]
fn differential_compare_of_paramless_const_pair_reports_contracts() {
    let strict_program = parse(STRICT_PAIR);
    let wrap_program = parse(WRAP_PAIR);
    let strict_main = strict_program.function("main").unwrap();
    let wrap_main = wrap_program.function("main").unwrap();

    let comparison = compare_functions(strict_main, wrap_main, &ComparisonOptions::default());
    assert_eq!(comparison.checked_cases, 1);
    assert!(!comparison.equivalent);
    assert_eq!(comparison.contracts.baseline, IntegerRule::Strict);
    assert_eq!(comparison.contracts.candidate, IntegerRule::Wrap);
    assert!(comparison.counterexample.is_some());
}

#[test]
fn structural_diff_reports_integer_rule_change() {
    let strict_program = parse(STRICT_PAIR);
    let wrap_program = parse(WRAP_PAIR);
    let differences = diff_functions(
        strict_program.function("main").unwrap(),
        wrap_program.function("main").unwrap(),
    );
    let rule_diff = differences
        .iter()
        .find(|difference| difference.kind == DifferenceKind::IntegerRule)
        .expect("an IntegerRule difference must be reported");
    assert!(rule_diff.detail.contains("strict"));
    assert!(rule_diff.detail.contains("wrap"));

    let program_diff = reflowir::ir::diff_programs(&strict_program, &wrap_program);
    assert!(program_diff.iter().any(|d| d.kind == DifferenceKind::IntegerRule));
}

fn binary() -> Command {
    Command::new(env!("CARGO_BIN_EXE_reflowir"))
}

fn example_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples").join(name)
}

#[test]
fn cli_run_reports_rule_and_behavior() {
    let output = binary()
        .arg("run")
        .arg(example_path("integer-contracts.rir"))
        .arg("wrap_add")
        .arg("9223372036854775807")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("integer_rule=wrap"), "{stdout}");
    assert!(stdout.contains("return=Some(-9223372036854775808)"), "{stdout}");

    let failing = binary()
        .arg("run")
        .arg(example_path("integer-contracts.rir"))
        .arg("strict_add")
        .arg("9223372036854775807")
        .output()
        .unwrap();
    assert!(!failing.status.success());
    let stderr = String::from_utf8_lossy(&failing.stderr);
    assert!(stderr.contains("ArithmeticOverflow"), "{stderr}");

    let div0 = binary()
        .arg("run")
        .arg(example_path("integer-contracts.rir"))
        .arg("wrap_div_zero")
        .arg("42")
        .output()
        .unwrap();
    assert!(!div0.status.success());
    assert!(String::from_utf8_lossy(&div0.stderr).contains("DivisionByZero"));
}

#[test]
fn cli_compare_prints_both_contracts_and_explains_mismatch() {
    let output = binary()
        .arg("compare")
        .arg(example_path("contract-strict.rir"))
        .arg(example_path("contract-wrap.rir"))
        .arg("main")
        .output()
        .unwrap();
    assert!(!output.status.success(), "contract-mismatch compare must fail");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("equivalent=false checked=1"), "{stdout}");
    assert!(stdout.contains("contracts: baseline=strict candidate=wrap"), "{stdout}");
    assert!(stdout.contains("contract-note:"), "{stdout}");
    assert!(stdout.contains("different integer contracts"), "{stdout}");
}

#[test]
fn cli_extract_preserves_rule_in_a_reopenable_file() {
    let extracted = binary()
        .arg("extract")
        .arg(example_path("integer-contracts.rir"))
        .arg("wrap_add")
        .output()
        .unwrap();
    assert!(extracted.status.success(), "{}", String::from_utf8_lossy(&extracted.stderr));
    let text = String::from_utf8(extracted.stdout).unwrap();
    assert!(text.contains("func wrap_add"), "{text}");
    assert!(text.contains("integer=wrap"), "{text}");

    let path = temp_path("cli-extract");
    fs::write(&path, &text).unwrap();
    let run = binary()
        .arg("run")
        .arg(&path)
        .arg("wrap_add")
        .arg("9223372036854775807")
        .output()
        .unwrap();
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(stdout.contains("integer_rule=wrap"));
    assert!(stdout.contains("return=Some(-9223372036854775808)"), "{stdout}");
    let _ = fs::remove_file(&path);
}

#[test]
fn cli_check_accepts_mixed_contract_example() {
    let output = binary()
        .arg("check")
        .arg(example_path("integer-contracts.rir"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(String::from_utf8_lossy(&output.stdout).contains("valid functions=7"));
}

#[test]
fn service_session_carries_contracts_through_execute_compare_and_format() {
    let mut session = Session::default();

    session
        .handle(Request::Load { name: "mixed".into(), source: MIXED_EXAMPLE.into() })
        .unwrap();

    // Per-function rule is honored through the service execution path.
    let response = session
        .handle(Request::Execute {
            name: "mixed".into(),
            function: "wrap_add".into(),
            arguments: vec![i64::MAX],
        })
        .unwrap();
    match response {
        Response::Execution(result) => assert_eq!(result.returned, Some(i64::MIN)),
        other => panic!("expected Execution response, got {other:?}"),
    }

    session
        .handle(Request::Load { name: "strict".into(), source: STRICT_PAIR.into() })
        .unwrap();
    session
        .handle(Request::Load { name: "wrap".into(), source: WRAP_PAIR.into() })
        .unwrap();

    // The protocol Comparison response carries both contracts.
    let response = session
        .handle(Request::Compare {
            baseline: "strict".into(),
            candidate: "wrap".into(),
            function: "main".into(),
            options: None,
        })
        .unwrap();
    match response {
        Response::Comparison(comparison) => {
            assert!(!comparison.equivalent);
            assert_eq!(comparison.contracts.baseline, IntegerRule::Strict);
            assert_eq!(comparison.contracts.candidate, IntegerRule::Wrap);
            assert!(comparison.contracts.mismatch_note().is_some());
        }
        other => panic!("expected Comparison response, got {other:?}"),
    }

    // The formatted program exposed by the session keeps the rule text.
    let response = session.handle(Request::Format { name: "mixed".into() }).unwrap();
    match response {
        Response::Text(text) => {
            assert!(text.contains("integer=wrap"));
            assert!(text.contains("integer=strict"));
        }
        other => panic!("expected Text response, got {other:?}"),
    }
}
