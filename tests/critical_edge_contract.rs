//! Contract tests for targeted critical-edge splitting.
//!
//! These tests pin the product contract from the task:
//!   * the inserted block carries only the designated edge;
//!   * every merge phi keeps the original predecessor's value mapping;
//!   * block identities and source spans are stable across repeated runs;
//!   * return / print / memory / trap / host-trace behavior is preserved;
//!   * SimplifyCfg never collapses a deliberate relay, while still bypassing
//!     ordinary empty blocks.

use reflowir::analysis::ControlFlowGraph;
use reflowir::compare::{compare_functions, ComparisonOptions, InputDomain};
use reflowir::execute::{execute, Address, ExecutionOptions, ExecutionError, StandardHost};
use reflowir::ir::{format_program, BlockId, Function, SourceSpan};
use reflowir::parse::parse_program;
use reflowir::rewrite::{
    split_all_critical_edges, split_critical_edge, CriticalEdgeSplitPass, CriticalEdgeSplitter,
    Pass, PassContext, Pipeline, SimplifyCfg,
};
use reflowir::verify::validate_function;

const DIAMOND: &str = include_str!("../examples/diamond.rir");

/// Inline copy of the critical-edge topology (kept inside the test so the
/// contract suite does not depend on auxiliary example files).
const CRITICAL_DIAMOND: &str = r#"reflow 2
meta purpose=critical-diamond

func main(%0:i64) -> i64 entry b0 {
  block b0 "entry":
    %1:i64 = const 0
    %2:i1 = gt %0, %1
    branch %2, b3, b1
  block b1 "positive-arm":
    %3:i64 = const 2
    %4:i64 = mul %0, %3
    jump b3
  block b3 "join":
    %7:i64 = phi [b0:%0, b1:%4]
    print %7
    return %7
}
"#;

const CRITICAL_EFFECTS: &str = r#"reflow 2
meta purpose=critical-edge-effects

func main(%0:i64) -> i64 entry b0 {
  block b0 "entry":
    %1:i64 = const 0
    %2:i1 = gt %0, %1
    %3:ptr = alloc 4
    store %3, %0
    branch %2, b2, b1
  block b1 "div-arm":
    %4:i64 = const 7
    %5:i64 = div %4, %0
    jump b2
  block b2 "join":
    %6:i64 = phi [b0:%0, b1:%5]
    %7:i64 = load %3
    print %7
    return %6
}
"#;

fn function_of(source: &str, name: &str) -> Function {
    parse_program(source)
        .unwrap_or_else(|errors| panic!("parse failed: {errors:?}"))
        .functions
        .into_iter()
        .find(|function| function.name == name)
        .expect("function present")
}

fn valid(function: &Function) -> bool {
    validate_function(function, &Default::default()).is_valid()
}

fn phi_values_for_predecessor(function: &Function, merge: BlockId) -> Vec<(BlockId, u32)> {
    function
        .block(merge)
        .expect("merge block")
        .phis
        .iter()
        .flat_map(|phi| phi.incoming.iter().map(move |incoming| (incoming.predecessor, incoming.value.0)))
        .collect()
}

/// Observable outcome under the default interpreter; errors are rendered as
/// their debug form so trap/arithmetic failures compare exactly.
fn observe(function: &Function, input: &[i64]) -> Result<(Option<i64>, Vec<i64>, Vec<(Address, i64)>), String> {
    let mut host = StandardHost::default();
    match execute(function, input, &ExecutionOptions::default(), &mut host) {
        Ok(result) => Ok((result.returned, result.printed, result.memory)),
        Err(error) => Err(format!("{error:?}")),
    }
}

fn assert_observables_match(before: &Function, after: &Function, inputs: &[&[i64]]) {
    for input in inputs {
        let left = observe(before, input);
        let right = observe(after, input);
        assert_eq!(
            left.as_ref().map(|(r, p, m)| (*r, p.clone(), m.clone())),
            right.as_ref().map(|(r, p, m)| (*r, p.clone(), m.clone())),
            "observable mismatch for input {input:?}"
        );
        if let (Err(left), Err(right)) = (&left, &right) {
            assert_eq!(left, right, "failure kind mismatch for input {input:?}");
        }
    }
}

fn span_snapshot(function: &Function) -> Vec<(BlockId, SourceSpan, Vec<SourceSpan>, Vec<SourceSpan>)> {
    function
        .blocks
        .iter()
        .map(|block| {
            (
                block.id,
                block.span,
                block.phis.iter().map(|phi| phi.span).collect(),
                block.instructions.iter().map(|inst| inst.span).collect(),
            )
        })
        .collect()
}

#[test]
fn targeted_split_isolates_exactly_the_designated_edge() {
    let mut function = function_of(CRITICAL_DIAMOND, "main");
    let before = function.clone();

    let relay = split_critical_edge(&mut function, BlockId(0), BlockId(3)).expect("split succeeds");
    assert_eq!(relay, BlockId(4), "relay gets the next free block id");

    // The new block exists, is a pure relay, and carries the stable marker.
    let relay_block = function.block(relay).expect("relay block");
    assert!(relay_block.phis.is_empty());
    assert!(relay_block.instructions.is_empty());
    assert_eq!(relay_block.span, SourceSpan::UNKNOWN);
    assert_eq!(
        reflowir::rewrite::split_marker(&relay_block.name),
        Some((BlockId(0), BlockId(3)))
    );
    assert_eq!(relay_block.terminator, reflowir::ir::Terminator::Jump(BlockId(3)));

    // CFG shape: b0 -> relay -> b3, and the relay has exactly one edge in
    // each direction.  The other branch slot (b0 -> b1) is untouched.
    let cfg = ControlFlowGraph::new(&function);
    assert_eq!(cfg.predecessors(relay), &[BlockId(0)]);
    assert_eq!(cfg.successors(relay), &[BlockId(3)]);
    assert_eq!(cfg.successors(BlockId(0)), &[BlockId(4), BlockId(1)]);
    assert_eq!(cfg.predecessors(BlockId(3)), &[BlockId(1), BlockId(4)]);
    match &function.block(BlockId(0)).unwrap().terminator {
        reflowir::ir::Terminator::Branch { condition, then_block, else_block } => {
            assert_eq!(*condition, reflowir::ir::ValueId(2));
            assert_eq!(*then_block, BlockId(4), "the designated then edge is redirected");
            assert_eq!(*else_block, BlockId(1), "the other branch side is untouched");
        }
        other => panic!("expected branch, got {other:?}"),
    }

    // Every phi of the merge keeps the original predecessor's value; only the
    // predecessor label moves to the relay.
    assert_eq!(
        phi_values_for_predecessor(&function, BlockId(3)),
        vec![(BlockId(4), 0), (BlockId(1), 4)]
    );
    assert!(valid(&function), "split IR must validate: {:?}", validate_function(&function, &Default::default()).errors().collect::<Vec<_>>());

    // No pre-existing block identity or span changed.
    let before_spans = span_snapshot(&before);
    let after_spans = span_snapshot(&function);
    for (old, new) in before_spans.iter().zip(after_spans.iter()) {
        assert_eq!(old.0, new.0);
        assert_eq!(old.1, new.1, "block span moved for {}", old.0);
        assert_eq!(old.2, new.2, "phi spans moved for {}", old.0);
        assert_eq!(old.3, new.3, "instruction spans moved for {}", old.0);
    }
    assert_eq!(function.blocks.len(), before.blocks.len() + 1);
}

#[test]
fn splitting_one_arm_of_plain_diamond_preserves_that_path() {
    // The headline shape: both branch sides converge at b3; isolate just the
    // positive arm edge b1 -> b3.  That edge is not strictly critical by
    // degree, but the targeted hook must still split it alone.
    let original = function_of(DIAMOND, "main");
    let mut split = original.clone();
    let relay = split_critical_edge(&mut split, BlockId(1), BlockId(3)).unwrap();
    assert_eq!(relay, BlockId(4));

    let cfg = ControlFlowGraph::new(&split);
    assert_eq!(cfg.predecessors(relay), &[BlockId(1)]);
    assert_eq!(cfg.successors(relay), &[BlockId(3)]);
    // The negative arm b2 -> b3 is completely untouched.
    assert_eq!(
        split.block(BlockId(2)).unwrap().terminator,
        reflowir::ir::Terminator::Jump(BlockId(3))
    );
    match &split.block(BlockId(1)).unwrap().terminator {
        reflowir::ir::Terminator::Jump(target) => assert_eq!(*target, relay),
        other => panic!("expected jump, got {other:?}"),
    }
    assert_eq!(
        phi_values_for_predecessor(&split, BlockId(3)),
        vec![(BlockId(4), 4), (BlockId(2), 6)]
    );
    assert!(valid(&split));

    assert_observables_match(&original, &split, &[&[4], &[-3], &[0], &[100], &[-100]]);
    let comparison = compare_functions(
        &original,
        &split,
        &ComparisonOptions { domains: vec![InputDomain::bounded(-6, 6)], ..Default::default() },
    );
    assert!(comparison.equivalent, "{:#?}", comparison.counterexample);
}

#[test]
fn all_phi_nodes_keep_their_original_incoming_values() {
    let source = r#"reflow 2
func main(%0:i64) -> i64 entry b0 {
  block b0 "entry":
    %1:i64 = const 0
    %2:i1 = gt %0, %1
    branch %2, b2, b1
  block b1 "arm-a":
    %3:i64 = const 11
    %4:i64 = add %0, %3
    jump b2
  block b2 "join":
    %5:i64 = phi [b0:%0, b1:%4]
    %6:i64 = phi [b0:%1, b1:%3]
    print %5
    print %6
    return %5
}
"#;
    let original = function_of(source, "main");
    let mut split = original.clone();
    let relay = split_critical_edge(&mut split, BlockId(0), BlockId(2)).unwrap();
    assert_eq!(relay, BlockId(3));
    let join = split.block(BlockId(2)).unwrap();
    assert_eq!(join.phis.len(), 2);
    // First phi keeps the parameter value for the original b0 edge.
    assert_eq!(join.phis[0].incoming, vec![
        reflowir::ir::PhiIncoming { predecessor: relay, value: reflowir::ir::ValueId(0) },
        reflowir::ir::PhiIncoming { predecessor: BlockId(1), value: reflowir::ir::ValueId(4) },
    ]);
    // Second phi keeps the constant-zero value for the same original edge.
    assert_eq!(join.phis[1].incoming, vec![
        reflowir::ir::PhiIncoming { predecessor: relay, value: reflowir::ir::ValueId(1) },
        reflowir::ir::PhiIncoming { predecessor: BlockId(1), value: reflowir::ir::ValueId(3) },
    ]);
    assert!(valid(&split));
    assert_observables_match(&original, &split, &[&[4], &[-2], &[0], &[7]]);
}

#[test]
fn repeated_targeted_split_is_stable_and_idempotent() {
    let mut function = function_of(CRITICAL_DIAMOND, "main");
    let first = split_critical_edge(&mut function, BlockId(0), BlockId(3)).unwrap();
    let after_first = function.clone();
    let spans_after_first = span_snapshot(&function);

    // Repeating the exact same targeted split reuses the relay identity and
    // leaves the function byte-for-byte (model-wise) unchanged.
    let second = split_critical_edge(&mut function, BlockId(0), BlockId(3)).unwrap();
    assert_eq!(first, second);
    assert_eq!(function, after_first);
    assert_eq!(span_snapshot(&function), spans_after_first);

    // The targeted pass is likewise a fixpoint.
    let mut context = PassContext::default();
    let changed = CriticalEdgeSplitter::edge(BlockId(0), BlockId(3))
        .run(&mut function, &mut context)
        .unwrap();
    assert!(!changed, "second targeted pass run must be a no-op");
    assert_eq!(function, after_first);

    // SimplifyCfg has nothing to collapse here and must not touch the relay.
    let changed = SimplifyCfg.run(&mut function, &mut PassContext::default()).unwrap();
    assert!(!changed);
    assert!(function.block(first).is_some());
    assert_eq!(function, after_first);
}

#[test]
fn engine_rewrite_is_deterministic_and_reaches_fixpoint() {
    let program = parse_program(CRITICAL_DIAMOND).unwrap();
    let engine = reflowir::Engine::default();

    let first = engine.rewrite(&program).unwrap();
    let second = engine.rewrite(&program).unwrap();
    assert_eq!(first.program, second.program, "rewrite must be deterministic");
    assert_eq!(first.text, second.text);

    // Re-running the whole product pipeline on its own output changes nothing:
    // the relay keeps its id, marker, and spans.
    let third = engine.rewrite(&first.program).unwrap();
    assert_eq!(third.program, first.program, "rewrite must reach a fixpoint");
    assert_eq!(third.text, first.text);

    let function = first.program.function("main").unwrap();
    assert!(function.block(BlockId(4)).is_some(), "relay b4 survives the pipeline");
    assert!(valid(function));
}

#[test]
fn simplify_cfg_keeps_relay_but_still_bypasses_plain_empty_blocks() {
    // A plain (unmarked) empty relay on the other arm must still be bypassed;
    // only the critical-edge marker block is protected.
    let source = r#"reflow 2
func main(%0:i64) -> i64 entry b0 {
  block b0 "entry":
    %1:i64 = const 0
    %2:i1 = gt %0, %1
    branch %2, b3, b1
  block b1 "arm":
    %3:i64 = const 2
    %4:i64 = mul %0, %3
    jump b5
  block b5 "plain-relay":
    jump b3
  block b3 "join":
    %7:i64 = phi [b0:%0, b5:%4]
    print %7
    return %7
}
"#;
    let original = function_of(source, "main");
    let mut split = original.clone();
    let relay = split_critical_edge(&mut split, BlockId(0), BlockId(3)).unwrap();
    assert_eq!(relay, BlockId(6));
    assert!(split.block(BlockId(5)).is_some(), "plain relay b5 exists before simplification");
    assert!(valid(&split));

    let mut context = PassContext::default();
    let changed = SimplifyCfg.run(&mut split, &mut context).unwrap();
    assert!(changed, "SimplifyCfg should still bypass the ordinary empty block b5");

    // The ordinary relay was merged away with its phi edge repaired...
    assert!(split.block(BlockId(5)).is_none(), "plain empty block is removed");
    assert_eq!(split.block(BlockId(1)).unwrap().terminator, reflowir::ir::Terminator::Jump(BlockId(3)));
    // ...while the critical-edge relay survives with its marker and edge.
    assert!(split.block(relay).is_some(), "critical relay must not be merged back");
    assert_eq!(split.block(relay).unwrap().terminator, reflowir::ir::Terminator::Jump(BlockId(3)));
    assert!(reflowir::rewrite::is_edge_split_block(split.block(relay).unwrap()));

    let incoming = phi_values_for_predecessor(&split, BlockId(3));
    let map: std::collections::BTreeMap<BlockId, u32> = incoming.into_iter().collect();
    assert_eq!(map.get(&BlockId(1)), Some(&4), "b1's original value survives the bypass");
    assert_eq!(map.get(&relay), Some(&0), "split edge keeps b0's original value");
    assert!(valid(&split), "post-simplify IR must validate");

    assert_observables_match(&original, &split, &[&[4], &[-3], &[0], &[42], &[-42]]);
    let comparison = compare_functions(
        &original,
        &split,
        &ComparisonOptions { domains: vec![InputDomain::bounded(-8, 8)], ..Default::default() },
    );
    assert!(comparison.equivalent, "{:#?}", comparison.counterexample);
}

#[test]
fn observables_memory_print_and_trap_match_for_effect_fixture() {
    let original = function_of(CRITICAL_EFFECTS, "main");
    let mut split = original.clone();
    let relay = split_critical_edge(&mut split, BlockId(0), BlockId(2)).unwrap();
    assert_eq!(relay, BlockId(3));
    assert!(valid(&split));

    // Direct observations: returns, printed values, and the bounded memory
    // snapshot are identical; the div-by-zero trap at input 0 is the same
    // failure kind on both sides.
    assert_observables_match(&original, &split, &[&[4], &[1], &[-2], &[-1], &[0], &[7], &[-7]]);

    let before_trap = observe(&original, &[0]).unwrap_err();
    let after_trap = observe(&split, &[0]).unwrap_err();
    assert!(before_trap.contains("DivisionByZero"), "{before_trap}");
    assert_eq!(before_trap, after_trap);
    assert!(matches!(
        execute(&original, &[0], &ExecutionOptions::default(), &mut StandardHost::default()),
        Err(ExecutionError::DivisionByZero)
    ));
    assert!(matches!(
        execute(&split, &[0], &ExecutionOptions::default(), &mut StandardHost::default()),
        Err(ExecutionError::DivisionByZero)
    ));

    let comparison = compare_functions(
        &original,
        &split,
        &ComparisonOptions { domains: vec![InputDomain::bounded(-4, 4)], ..Default::default() },
    );
    assert!(comparison.equivalent, "{:#?}", comparison.counterexample);
}

#[test]
fn host_call_traces_survive_targeted_arm_split() {
    let source = r#"reflow 2
func main(%0:i64) -> i64 entry b0 {
  block b0 "entry":
    %1:i64 = const 0
    %2:i1 = gt %0, %1
    branch %2, b2, b1
  block b1 "call-arm":
    %3:i64 = call identity(%0) effect=io
    jump b3
  block b2 "direct-arm":
    %4:i64 = const 9
    jump b3
  block b3 "join":
    %5:i64 = phi [b1:%3, b2:%4]
    print %5
    return %5
}
"#;
    let original = function_of(source, "main");
    let mut split = original.clone();
    split_critical_edge(&mut split, BlockId(1), BlockId(3)).unwrap();
    assert!(valid(&split));

    let mut host_before = StandardHost::default();
    let before = execute(&original, &[-1], &ExecutionOptions::default(), &mut host_before).unwrap();
    let mut host_after = StandardHost::default();
    let after = execute(&split, &[-1], &ExecutionOptions::default(), &mut host_after).unwrap();
    assert_eq!(before.returned, after.returned);
    assert_eq!(before.printed, after.printed);
    assert_eq!(host_before.calls, host_after.calls);
    assert_eq!(host_after.calls, vec![("identity".to_string(), vec![-1])]);

    // The non-call path is unaffected too.
    assert_observables_match(&original, &split, &[&[5], &[-5], &[0]]);
}

#[test]
fn checked_pipeline_runs_targeted_split_then_simplify() {
    let mut function = function_of(CRITICAL_DIAMOND, "main");
    let original = function.clone();

    let mut pipeline = Pipeline::new();
    pipeline.compare_each = true;
    pipeline.push(CriticalEdgeSplitPass::edge(BlockId(0), BlockId(3)));
    pipeline.push(SimplifyCfg);
    let reports = pipeline.run(&mut function).expect("checked pipeline succeeds");

    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0].pass, "critical-edge-split");
    assert!(reports[0].changed);
    assert_eq!(reports[1].pass, "simplify-cfg");
    assert!(!reports[1].changed, "no plain empty blocks in this fixture");
    assert!(valid(&function));
    assert!(function.block(BlockId(4)).is_some());

    let comparison = compare_functions(&original, &function, &ComparisonOptions::default());
    assert!(comparison.equivalent, "{:#?}", comparison.counterexample);

    // A second pipeline run on the result is a stable fixpoint.
    let block_count = function.blocks.len();
    let reports_again = pipeline.run(&mut function).unwrap();
    assert!(reports_again.iter().all(|report| !report.changed));
    assert_eq!(function.blocks.len(), block_count);
    assert!(function.block(BlockId(4)).is_some());
}

#[test]
fn all_critical_mode_splits_every_critical_edge_and_survives_simplify() {
    let source = r#"reflow 2
func main(%0:i64) -> i64 entry b0 {
  block b0 "entry":
    %1:i64 = const 0
    %2:i1 = gt %0, %1
    branch %2, b1, b4
  block b1 "a-branch":
    %3:i1 = eq %0, %1
    branch %3, b3, b2
  block b2 "a-arm":
    %9:i64 = const 10
    jump b3
  block b3 "a-join":
    %8:i64 = phi [b1:%0, b2:%9]
    jump b6
  block b4 "b-branch":
    %11:i1 = ne %0, %1
    branch %11, b6, b5
  block b5 "b-arm":
    %12:i64 = const 7
    jump b6
  block b6 "b-join":
    %13:i64 = phi [b3:%8, b4:%0, b5:%12]
    print %13
    return %13
}
"#;
    let original = function_of(source, "main");
    let mut function = original.clone();
    let relays = split_all_critical_edges(&mut function).unwrap();
    assert_eq!(relays, vec![BlockId(7), BlockId(8)], "two critical edges b1->b3 and b4->b6");

    // No critical edges remain.
    let cfg = ControlFlowGraph::new(&function);
    let remaining: Vec<_> = function
        .blocks
        .iter()
        .flat_map(|block| cfg.successors(block.id).iter().map(move |to| (block.id, *to)))
        .filter(|(from, to)| cfg.successors(*from).len() > 1 && cfg.predecessors(*to).len() > 1)
        .collect();
    assert!(remaining.is_empty(), "critical edges remain: {remaining:?}");
    assert!(valid(&function));

    // SimplifyCfg must preserve both relays.
    let changed = SimplifyCfg.run(&mut function, &mut PassContext::default()).unwrap();
    assert!(!changed);
    for relay in relays {
        assert!(function.block(relay).is_some(), "relay {relay} merged back");
        assert!(reflowir::rewrite::is_edge_split_block(function.block(relay).unwrap()));
    }
    assert!(valid(&function));
    assert_observables_match(&original, &function, &[&[4], &[0], &[-2], &[1], &[-1], &[6], &[-6]]);
    let comparison = compare_functions(
        &original,
        &function,
        &ComparisonOptions { domains: vec![InputDomain::bounded(-6, 6)], ..Default::default() },
    );
    assert!(comparison.equivalent, "{:#?}", comparison.counterexample);

    // Running all-mode again creates nothing.
    let again = split_all_critical_edges(&mut function).unwrap();
    assert!(again.is_empty());
}

#[test]
fn split_rejects_unknown_blocks_and_absent_edges() {
    let mut function = function_of(DIAMOND, "main");
    assert!(split_critical_edge(&mut function, BlockId(99), BlockId(3)).is_err());
    assert!(split_critical_edge(&mut function, BlockId(0), BlockId(99)).is_err());
    // b1 -> b0 is not an edge of the diamond CFG.
    assert!(split_critical_edge(&mut function, BlockId(1), BlockId(0)).is_err());
    // The failed calls must not have mutated the function.
    assert_eq!(function.blocks.len(), 4);
}

#[test]
fn duplicate_target_branch_both_slots_are_isolated_by_one_relay() {
    let source = r#"reflow 2
func main(%0:i64) -> i64 entry b0 {
  block b0 "entry":
    %1:i64 = const 0
    %2:i1 = gt %0, %1
    branch %2, b2, b2
  block b2 "join":
    %3:i64 = phi [b0:%0]
    print %3
    return %3
}
"#;
    let original = function_of(source, "main");
    let mut split = original.clone();
    let relay = split_critical_edge(&mut split, BlockId(0), BlockId(2)).unwrap();
    assert_eq!(relay, BlockId(3));
    match &split.block(BlockId(0)).unwrap().terminator {
        reflowir::ir::Terminator::Branch { then_block, else_block, .. } => {
            assert_eq!(*then_block, relay);
            assert_eq!(*else_block, relay);
        }
        other => panic!("expected branch, got {other:?}"),
    }
    assert_eq!(
        phi_values_for_predecessor(&split, BlockId(2)),
        vec![(relay, 0)]
    );
    assert!(valid(&split));

    let changed = SimplifyCfg.run(&mut split, &mut PassContext::default()).unwrap();
    assert!(!changed, "marker relay must be protected");
    assert!(split.block(relay).is_some());
    assert_observables_match(&original, &split, &[&[4], &[-3], &[0], &[99], &[-99]]);
}

#[test]
fn relay_marker_survives_format_parse_cycle_and_stays_stable() {
    let mut function = function_of(CRITICAL_DIAMOND, "main");
    let relay = split_critical_edge(&mut function, BlockId(0), BlockId(3)).unwrap();
    let program = reflowir::ir::Program {
        format_version: 2,
        functions: vec![function.clone()],
        metadata: Default::default(),
    };
    let text = format_program(&program);

    let reparsed = parse_program(&text).expect("split program formats and parses");
    let reparsed_function = reparsed.function("main").unwrap();
    let relay_block = reparsed_function.block(relay).expect("relay id survives formatting");
    assert_eq!(
        reflowir::rewrite::critical_edge::split_marker(&relay_block.name),
        Some((BlockId(0), BlockId(3)))
    );
    assert!(valid(reparsed_function));

    // Splitting the reparsed program at the same recorded edge is idempotent
    // via the persisted marker.
    let mut reparsed_mut = reparsed_function.clone();
    let again = split_critical_edge(&mut reparsed_mut, BlockId(0), BlockId(3)).unwrap();
    assert_eq!(again, relay);
}

#[test]
fn splitter_pass_reports_change_and_supports_both_naming_conventions() {
    let passes: Vec<Box<dyn Pass>> = vec![
        Box::new(CriticalEdgeSplitter::edge(BlockId(1), BlockId(3))),
        Box::new(CriticalEdgeSplitPass::edge(BlockId(1), BlockId(3))),
        Box::new(reflowir::rewrite::CriticalEdgeSplit::edge(BlockId(1), BlockId(3))),
    ];
    for pass in passes {
        let expected_name = pass.name().to_string();
        let mut function = function_of(DIAMOND, "main");
        let mut context = PassContext::default();
        let changed = pass.run(&mut function, &mut context).unwrap();
        assert!(changed);
        assert!(context.changes.iter().any(|change| change.pass == expected_name));
        assert!(valid(&function));
        assert!(function.block(BlockId(4)).is_some());
    }
}

#[test]
fn session_rewrite_request_runs_split_pipeline_and_compares() {
    use reflowir::service::{Request, Response, Session};

    let mut session = Session::new(reflowir::Engine::default());
    session
        .handle(Request::Load { name: "crit".into(), source: CRITICAL_DIAMOND.into() })
        .unwrap();
    let response = session
        .handle(Request::Rewrite { source: "crit".into(), destination: "out".into() })
        .unwrap();
    let Response::Rewritten { report, .. } = response else { panic!("expected Rewritten response") };
    assert!(report.text.contains("__reflow_critical_edge_b0_to_b3__"));
    assert!(report.text.contains("branch %2, b4, b1"));

    let comparison = session
        .handle(Request::Compare {
            baseline: "crit".into(),
            candidate: "out".into(),
            function: "main".into(),
            options: None,
        })
        .unwrap();
    let Response::Comparison(comparison) = comparison else { panic!("expected Comparison response") };
    assert!(comparison.equivalent, "{:#?}", comparison.counterexample);

    let execution = session
        .handle(Request::Execute { name: "out".into(), function: "main".into(), arguments: vec![4] })
        .unwrap();
    let Response::Execution(result) = execution else { panic!("expected Execution response") };
    assert_eq!(result.returned, Some(4));
    assert_eq!(result.printed, vec![4]);
}

#[test]
fn unit_pass_value_and_function_method_forms_work() {
    // The unit pass is usable as a bare pipeline element (all-critical mode).
    let mut pipeline = Pipeline::new();
    pipeline.push(CriticalEdgeSplitter).push(SimplifyCfg);
    let mut function = function_of(CRITICAL_DIAMOND, "main");
    let reports = pipeline.run(&mut function).unwrap();
    assert!(reports[0].changed, "unit splitter splits the critical edge");
    assert!(function.block(BlockId(4)).is_some());
    assert!(valid(&function));

    // Method form on Function.
    let mut function = function_of(DIAMOND, "main");
    let relay = function.split_critical_edge(BlockId(2), BlockId(3)).unwrap();
    assert_eq!(relay, BlockId(4));
    assert!(valid(&function));
    let relay2 = function.split_edge(BlockId(2), BlockId(3)).unwrap();
    assert_eq!(relay2, relay, "method form is idempotent");

    // Root-crate re-export of the free function.
    let mut function = function_of(DIAMOND, "main");
    let relay = reflowir::split_critical_edge(&mut function, BlockId(1), BlockId(3)).unwrap();
    assert_eq!(relay, BlockId(4));
    assert!(valid(&function));
}
