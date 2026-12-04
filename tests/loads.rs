use reflowir::analysis::AvailableLoads;
use reflowir::compare::{compare_functions, ComparisonOptions, InputDomain};
use reflowir::execute::{execute, ExecutionOptions, EventKind, StandardHost};
use reflowir::ir::{format_program, Function, FunctionStats, Opcode};
use reflowir::parse::parse_program;
use reflowir::rewrite::{Pass, PassContext, Pipeline, RedundantLoadElimination};
use reflowir::verify::{validate_program, VerificationOptions};

const LOADS: &str = include_str!("../examples/loads.rir");

fn prepare(source: &str, function: &str) -> Function {
    let program = parse_program(source).expect("parse");
    let report = validate_program(&program, &VerificationOptions::default());
    assert!(report.is_valid(), "{:#?}", report.diagnostics);
    program.function(function).expect("function").clone()
}

fn rewrite(function: &Function) -> Function {
    let mut rewritten = function.clone();
    let mut pipeline = Pipeline::new();
    pipeline.compare_each = true;
    pipeline.push(RedundantLoadElimination);
    pipeline.run(&mut rewritten).expect("checked rewrite");
    rewritten
}

fn load_count(function: &Function) -> usize {
    function
        .blocks
        .iter()
        .flat_map(|block| &block.instructions)
        .filter(|instruction| matches!(instruction.opcode, Opcode::Load { .. }))
        .count()
}

fn volatile_load_count(function: &Function) -> usize {
    function
        .blocks
        .iter()
        .flat_map(|block| &block.instructions)
        .filter(|instruction| matches!(instruction.opcode, Opcode::Load { volatile: true, .. }))
        .count()
}

fn assert_equivalent(original: &Function, rewritten: &Function) {
    assert!(
        validate_program(
            &reflowir::ir::Program {
                format_version: 2,
                functions: vec![rewritten.clone()],
                metadata: Default::default()
            },
            &VerificationOptions::default()
        )
        .is_valid(),
        "rewrite must validate:\n{}",
        format_program(&reflowir::ir::Program {
            format_version: 2,
            functions: vec![rewritten.clone()],
            metadata: Default::default()
        })
    );
    let mut options = ComparisonOptions::default();
    options.domains = original.parameters.iter().map(|_| InputDomain::bounded(-6, 6)).collect();
    let comparison = compare_functions(original, rewritten, &options);
    assert!(comparison.equivalent, "{:#?}", comparison.counterexample);
}

#[test]
fn merges_repeated_plain_load_and_keeps_volatile() {
    let original = prepare(LOADS, "loads");
    let rewritten = rewrite(&original);
    assert!(load_count(&rewritten) < load_count(&original));
    // The volatile read survives even though a plain read of the same cell
    // precedes it.
    assert_eq!(volatile_load_count(&rewritten), volatile_load_count(&original));
    assert_eq!(volatile_load_count(&rewritten), 1);
    assert_equivalent(&original, &rewritten);
}

#[test]
fn disjoint_write_does_not_clear_reusable_load() {
    let original = prepare(LOADS, "loads");
    let analysis = AvailableLoads::compute(&original);
    let block = original.blocks[0].id;
    // Indices in the example: %5 load at 4, %6 load at 5, disjoint store at 6,
    // %7 load at 7.
    let store_index = 6usize;
    let store_target = match &original.blocks[0].instructions[store_index].opcode {
        Opcode::Store { address, .. } => *address,
        _ => panic!("expected store"),
    };
    let before = analysis.before(block, store_index + 1).expect("facts after store");
    assert!(
        before.len() >= 1,
        "a store to a disjoint cell must not clear every reusable result: {before:?}"
    );
    assert!(before.keys().all(|location| !matches!(location, reflowir::analysis::LoadLocation::Symbolic(_))));
    let rewritten = rewrite(&original);
    // %6 is merged into %5 and %7 survives because %3 was written before it.
    assert!(load_count(&rewritten) <= load_count(&original) - 1);
    let _ = store_target;
}

#[test]
fn reuses_load_across_a_merge_when_every_edge_agrees() {
    let original = prepare(LOADS, "merge");
    let rewritten = rewrite(&original);
    // head load, join load -> one remains.
    assert_eq!(load_count(&original), 2);
    assert_eq!(load_count(&rewritten), 1);
    assert_equivalent(&original, &rewritten);
    for input in [0i64, 1] {
        let left = execute(&original, &[input], &ExecutionOptions::default(), &mut StandardHost::default()).unwrap();
        let right = execute(&rewritten, &[input], &ExecutionOptions::default(), &mut StandardHost::default()).unwrap();
        assert_eq!(left.returned, right.returned);
        assert_eq!(left.printed, right.printed);
        assert_eq!(left.memory, right.memory);
    }
}

#[test]
fn does_not_reuse_across_a_merge_reached_by_a_write() {
    let original = prepare(LOADS, "merge_write");
    let rewritten = rewrite(&original);
    // head, first read on the left edge, duplicate on the left edge, join.
    assert_eq!(load_count(&original), 4);
    assert_eq!(load_count(&rewritten), 3);
    assert_equivalent(&original, &rewritten);
    // The branch-local duplicate is merged (left edge), but the join read is
    // not, because the left edge writes the cell.
    let left = execute(&original, &[1], &ExecutionOptions::default(), &mut StandardHost::default()).unwrap();
    let right = execute(&rewritten, &[1], &ExecutionOptions::default(), &mut StandardHost::default()).unwrap();
    assert_eq!(left.printed, vec![5]);
    assert_eq!(right.printed, vec![5]);
    assert_eq!(left.memory, right.memory);
}

#[test]
fn read_only_calls_keep_loads_available_but_writing_calls_clear_them() {
    let original = prepare(LOADS, "calls");
    let rewritten = rewrite(&original);
    assert_eq!(load_count(&original), 3);
    assert_eq!(load_count(&rewritten), 2);
    assert_equivalent(&original, &rewritten);
}

#[test]
fn volatile_reads_keep_their_relative_order() {
    let original = prepare(LOADS, "loads");
    let rewritten = rewrite(&original);
    let before = execute(&original, &[4], &ExecutionOptions::default(), &mut StandardHost::default()).unwrap();
    let after = execute(&rewritten, &[4], &ExecutionOptions::default(), &mut StandardHost::default()).unwrap();
    let volatile = |result: &reflowir::execute::ExecutionResult| {
        result
            .trace
            .events
            .iter()
            .filter(|event| matches!(event.kind, EventKind::VolatileLoad(_, _)))
            .map(|event| (event.step, event.kind.clone()))
            .collect::<Vec<_>>()
    };
    let before_volatile = volatile(&before);
    let after_volatile = volatile(&after);
    assert!(!before_volatile.is_empty());
    assert_eq!(before_volatile.len(), after_volatile.len());
    assert_eq!(
        before_volatile.iter().map(|(_, kind)| kind).collect::<Vec<_>>(),
        after_volatile.iter().map(|(_, kind)| kind).collect::<Vec<_>>()
    );
}

#[test]
fn traces_count_plain_loads_before_and_after() {
    let original = prepare(LOADS, "loads");
    let rewritten = rewrite(&original);
    let run = |function: &Function| {
        execute(function, &[3], &ExecutionOptions::default(), &mut StandardHost::default()).unwrap()
    };
    let before = run(&original);
    let after = run(&rewritten);
    let plain = |result: &reflowir::execute::ExecutionResult| {
        result.trace.all_effects().iter().filter(|event| matches!(event, EventKind::Load(_, _))).count()
    };
    assert!(plain(&after) < plain(&before), "expected fewer executed plain loads");
    assert!(FunctionStats::collect(&rewritten).loads < FunctionStats::collect(&original).loads);
}

#[test]
fn bounds_and_uninitialized_reads_keep_their_actual_effect() {
    let original = prepare(LOADS, "bounds");
    let rewritten = rewrite(&original);
    assert_eq!(load_count(&original), 3);
    assert_eq!(load_count(&rewritten), 1);
    // An uninitialized cell reads as zero; the first read stays where it was.
    for address in [1i64, 2, 3, 99, 0] {
        let left = execute(&original, &[address], &ExecutionOptions::default(), &mut StandardHost::default());
        let right = execute(&rewritten, &[address], &ExecutionOptions::default(), &mut StandardHost::default());
        match (left, right) {
            (Ok(left), Ok(right)) => {
                assert_eq!(left.returned, right.returned);
                assert_eq!(left.printed, right.printed);
                let first_load = |result: &reflowir::execute::ExecutionResult| {
                    result.trace.events.iter().find_map(|event| match event.kind {
                        EventKind::Load(loaded, value) if loaded == address => Some((event.step, value)),
                        _ => None,
                    })
                };
                assert_eq!(first_load(&left), first_load(&right));
            }
            (Err(left), Err(right)) => assert_eq!(left, right),
            (left, right) => panic!("loads disagreed: {left:?} vs {right:?}"),
        }
    }
}

#[test]
fn writing_call_blocks_reuse_of_unknown_address() {
    let original = prepare(LOADS, "bounds_call");
    let rewritten = rewrite(&original);
    assert_eq!(load_count(&rewritten), load_count(&original));
    assert_equivalent(&original, &rewritten);
}

#[test]
fn value_numbering_does_not_already_drop_reads() {
    let original = prepare(LOADS, "loads");
    let mut context = PassContext::default();
    let mut probe = original.clone();
    reflowir::rewrite::GlobalValueNumbering
        .run(&mut probe, &mut context)
        .unwrap();
    assert_eq!(load_count(&probe), load_count(&original));
}
