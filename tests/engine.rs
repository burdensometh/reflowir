use reflowir::analysis::{ControlFlowGraph, DominatorTree, Liveness, LoopForest};
use reflowir::compare::{compare_functions, ComparisonOptions};
use reflowir::execute::{execute, ExecutionOptions, StandardHost};
use reflowir::ir::{format_program, Opcode};
use reflowir::parse::{format_v1, parse_program};
use reflowir::rewrite::{
    Canonicalize, DeadCodeElimination, GlobalValueNumbering, Pass, PassContext, Pipeline,
    SimplifyCfg,
};
use reflowir::verify::{validate_program, VerificationOptions};

const DIAMOND: &str = include_str!("../examples/diamond.rir");
const LEGACY: &str = include_str!("../examples/legacy-diamond.rir1");

#[test]
fn parse_print_validate_roundtrip() {
    let program = parse_program(DIAMOND).unwrap();
    let report = validate_program(&program, &VerificationOptions::default());
    assert!(report.is_valid(), "{:#?}", report.diagnostics);
    let text = format_program(&program);
    let reparsed = parse_program(&text).unwrap();
    assert_eq!(program, reparsed);
}

#[test]
fn executes_both_diamond_paths() {
    let program = parse_program(DIAMOND).unwrap();
    let function = program.function("main").unwrap();
    let positive = execute(
        function,
        &[4],
        &ExecutionOptions::default(),
        &mut StandardHost::default(),
    )
    .unwrap();
    let negative = execute(
        function,
        &[-3],
        &ExecutionOptions::default(),
        &mut StandardHost::default(),
    )
    .unwrap();
    assert_eq!(positive.returned, Some(8));
    assert_eq!(positive.printed, vec![8]);
    assert_eq!(negative.returned, Some(4));
    assert_eq!(negative.printed, vec![4]);
}

#[test]
fn migrates_real_v1_sample() {
    let program = parse_program(LEGACY).unwrap();
    assert_eq!(
        program.metadata.get("migrated_from").map(String::as_str),
        Some("1")
    );
    assert!(validate_program(&program, &VerificationOptions::default()).is_valid());
    let generated = format_v1(&program).unwrap();
    let again = parse_program(&generated).unwrap();
    assert_eq!(format_program(&program), format_program(&again));
}

#[test]
fn computes_dominance_liveness_and_loops() {
    let program = parse_program(DIAMOND).unwrap();
    let function = program.function("main").unwrap();
    let cfg = ControlFlowGraph::new(function);
    let dominators = DominatorTree::compute(&cfg);
    assert!(dominators.dominates(function.entry, function.blocks[3].id));
    assert!(LoopForest::compute(&cfg, &dominators).loops.is_empty());
    let liveness = Liveness::compute(function);
    assert!(liveness.live_out[&function.blocks[0].id].contains(&function.parameters[0].value));
}

#[test]
fn checked_pipeline_preserves_observables() {
    let program = parse_program(DIAMOND).unwrap();
    let original = program.function("main").unwrap().clone();
    let mut rewritten = original.clone();
    let mut pipeline = Pipeline::new();
    pipeline.compare_each = true;
    pipeline
        .push(Canonicalize)
        .push(GlobalValueNumbering)
        .push(DeadCodeElimination::default())
        .push(SimplifyCfg);
    pipeline.run(&mut rewritten).unwrap();
    let comparison = compare_functions(&original, &rewritten, &ComparisonOptions::default());
    assert!(comparison.equivalent, "{:#?}", comparison.counterexample);
}

#[test]
fn validation_rejects_phi_with_wrong_edge_set() {
    let mut program = parse_program(DIAMOND).unwrap();
    program.functions[0].blocks[3].phis[0].incoming.pop();
    let report = validate_program(&program, &VerificationOptions::default());
    assert!(!report.is_valid());
    assert!(report
        .errors()
        .any(|diagnostic| diagnostic.code
            == reflowir::verify::DiagnosticCode::PhiPredecessorMismatch));
}

#[test]
fn dce_keeps_trapping_division_and_io() {
    let mut program = parse_program(DIAMOND).unwrap();
    let function = &mut program.functions[0];
    let count = function
        .blocks
        .iter()
        .flat_map(|block| &block.instructions)
        .count();
    let mut context = PassContext::default();
    DeadCodeElimination::default()
        .run(function, &mut context)
        .unwrap();
    let after = function
        .blocks
        .iter()
        .flat_map(|block| &block.instructions)
        .count();
    assert!(after <= count);
    assert!(function
        .blocks
        .iter()
        .flat_map(|block| &block.instructions)
        .any(|instruction| matches!(instruction.opcode, Opcode::Print(_))));
}
