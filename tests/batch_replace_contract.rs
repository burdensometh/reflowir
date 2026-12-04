//! Contract tests for the atomic, site-explicit batch use replacement.
//!
//! These tests exercise the guarantees from the task:
//! - several values at several exact sites are replaced in one request;
//! - phi sites are interpreted per incoming edge (cross-path values rejected);
//! - swaps and cycles are interpreted against pre-request value identities;
//! - stale/invalid positions and availability violations reject the whole
//!   batch, leave the IR untouched, and report the conflict positions;
//! - the report carries accurate per-site changes and use-count deltas;
//! - a subsequent DCE pass and validator observe the single committed result.

use std::collections::BTreeMap;

use reflowir::execute::{execute, ExecutionOptions, StandardHost};
use reflowir::ir::{BlockId, UseSite, ValueId};
use reflowir::parse::parse_program;
use reflowir::rewrite::{
    replace_mapped_sites, replace_uses_at_sites, BatchConflictKind, BatchReplace,
    BatchReplaceRequest, DeadCodeElimination, Pass, PassContext, Pipeline, SiteReplacement,
    UseCountDelta,
};
use reflowir::verify::{validate_function, VerificationOptions};

const DIAMOND: &str = include_str!("../examples/diamond.rir");

const SWAP_IR: &str = r#"reflow 2
func main() -> i64 entry b0 {
  block b0 "entry":
    %1:i64 = const 1
    %2:i64 = const 2
    print %1
    print %2
    return %1
}
"#;

const CYCLE_IR: &str = r#"reflow 2
func main() -> i64 entry b0 {
  block b0 "entry":
    %1:i64 = const 1
    %2:i64 = const 2
    %3:i64 = const 3
    print %1
    print %2
    print %3
    return %1
}
"#;

const COPY_CHAIN_IR: &str = r#"reflow 2
func main(%0:i64) -> i64 entry b0 {
  block b0 "entry":
    %1:i64 = const 2
    %2:i64 = mul %0, %1
    %3:i64 = copy %2
    return %3
}
"#;

fn diamond_main() -> reflowir::ir::Function {
    parse_program(DIAMOND)
        .unwrap()
        .function("main")
        .unwrap()
        .clone()
}

fn validate_ok(function: &reflowir::ir::Function) {
    let report = validate_function(function, &VerificationOptions::default());
    assert!(
        report.is_valid(),
        "validation failed: {:#?}",
        report.diagnostics
    );
}

fn run_dce(function: &mut reflowir::ir::Function) {
    let mut context = PassContext::default();
    DeadCodeElimination::default()
        .run(function, &mut context)
        .unwrap();
}

// Diamond site handles (see examples/diamond.rir):
//   b3 = join: %7 = phi [b1:%4, b2:%6]; print %7; return %7
fn diamond_print_site() -> UseSite {
    UseSite::Instruction {
        block: BlockId(3),
        instruction: 0,
        operand: 0,
    }
}

fn diamond_return_site() -> UseSite {
    UseSite::Terminator {
        block: BlockId(3),
        operand: 0,
    }
}

fn diamond_phi_edge(then_index: usize) -> UseSite {
    UseSite::Phi {
        block: BlockId(3),
        phi: 0,
        incoming: then_index,
    }
}

#[test]
fn batch_replaces_multiple_sites_and_reports_exact_changes() {
    let mut function = diamond_main();
    let print_site = diamond_print_site();
    let return_site = diamond_return_site();

    let request = BatchReplaceRequest::from_pairs(vec![
        (print_site.clone(), ValueId(1)),
        (return_site.clone(), ValueId(1)),
    ]);
    let report = replace_uses_at_sites(&mut function, &request).expect("batch should be legal");

    assert_eq!(report.changes.len(), 2);
    assert_eq!(
        report.change_at(0).unwrap(),
        &reflowir::rewrite::SiteChange {
            request_index: 0,
            site: print_site.clone(),
            old: ValueId(7),
            new: ValueId(1),
        }
    );
    assert_eq!(
        report.change_at(1).unwrap(),
        &reflowir::rewrite::SiteChange {
            request_index: 1,
            site: return_site.clone(),
            old: ValueId(7),
            new: ValueId(1),
        }
    );
    assert_eq!(report.replaced_sites(), 2);
    assert!(report.changed());

    // Accurate aggregate use changes: %7 loses both uses; %1 gains both.
    assert_eq!(
        report.delta_for(ValueId(7)),
        Some(UseCountDelta {
            before: 2,
            after: 0
        })
    );
    assert_eq!(
        report.delta_for(ValueId(1)),
        Some(UseCountDelta {
            before: 1,
            after: 3
        })
    );
    assert_eq!(report.use_counts_before[&ValueId(7)], 2);
    assert_eq!(report.use_counts_after.get(&ValueId(7)), None);

    // The exact sites now name the replacement; phi edges are untouched.
    assert_eq!(print_site.read(&function), Some(ValueId(1)));
    assert_eq!(return_site.read(&function), Some(ValueId(1)));
    let phi = &function.block(BlockId(3)).unwrap().phis[0];
    assert_eq!(phi.incoming[0].predecessor, BlockId(1));
    assert_eq!(phi.incoming[0].value, ValueId(4));
    assert_eq!(phi.incoming[1].predecessor, BlockId(2));
    assert_eq!(phi.incoming[1].value, ValueId(6));

    validate_ok(&function);

    // The subsequent DCE + validation + execution see the single complete
    // batch result: %7 is dead and the program prints/returns the constant 0.
    run_dce(&mut function);
    validate_ok(&function);
    let result = execute(
        &function,
        &[4],
        &ExecutionOptions::default(),
        &mut StandardHost::default(),
    )
    .unwrap();
    assert_eq!(result.returned, Some(0));
    assert_eq!(result.printed, vec![0]);
}

#[test]
fn phi_edge_rejects_value_available_only_on_other_predecessor_path() {
    // incoming 0 is the b1 -> b3 edge (currently %4, defined in b1).
    // %6 is defined in b2 and is only available on the b2 path.
    for (incoming_index, forbidden) in [(0usize, ValueId(6)), (1usize, ValueId(4))] {
        let mut function = diamond_main();
        let before = function.clone();
        let site = diamond_phi_edge(incoming_index);

        let error = replace_uses_at_sites(
            &mut function,
            &BatchReplaceRequest::new(vec![SiteReplacement::new(site.clone(), forbidden)]),
        )
        .expect_err("cross-path phi replacement must be rejected");

        let conflicts = error.conflicts();
        assert_eq!(
            conflicts.len(),
            1,
            "expected one conflict, got {conflicts:?}"
        );
        assert_eq!(conflicts[0].kind, BatchConflictKind::Unavailable);
        assert_eq!(conflicts[0].site, site);
        assert!(conflicts[0].message.contains("incoming edge"));

        // Whole batch unchanged, including the targeted phi edge.
        assert_eq!(function, before);
        let phi = &function.block(BlockId(3)).unwrap().phis[0];
        assert_eq!(
            phi.incoming[incoming_index].value,
            if incoming_index == 0 {
                ValueId(4)
            } else {
                ValueId(6)
            }
        );
    }
}

#[test]
fn phi_edge_accepts_value_available_on_that_edge_path() {
    let mut function = diamond_main();
    // %3 = const 2 is defined in b1, the predecessor of incoming edge 0.
    let site = diamond_phi_edge(0);
    let report = replace_uses_at_sites(
        &mut function,
        &BatchReplaceRequest::new(vec![SiteReplacement::new(site.clone(), ValueId(3))]),
    )
    .expect("same-path value is available on the b1 edge");
    assert!(report.change_at(0).unwrap().is_change());
    assert_eq!(site.read(&function), Some(ValueId(3)));
    validate_ok(&function);

    // b1 path (input 4 is positive): phi now selects %3 == 2.
    let positive = execute(
        &function,
        &[4],
        &ExecutionOptions::default(),
        &mut StandardHost::default(),
    )
    .unwrap();
    assert_eq!(positive.printed, vec![2]);
    assert_eq!(positive.returned, Some(2));

    // b2 path is untouched and still yields 4 for input -3.
    let negative = execute(
        &function,
        &[-3],
        &ExecutionOptions::default(),
        &mut StandardHost::default(),
    )
    .unwrap();
    assert_eq!(negative.printed, vec![4]);
    assert_eq!(negative.returned, Some(4));
}

#[test]
fn swap_request_is_applied_directly_under_pre_request_identities() {
    let program = parse_program(SWAP_IR).unwrap();
    let mut function = program.function("main").unwrap().clone();

    // instruction indices: 0 const %1, 1 const %2, 2 print %1, 3 print %2.
    let print_first = UseSite::Instruction {
        block: BlockId(0),
        instruction: 2,
        operand: 0,
    };
    let print_second = UseSite::Instruction {
        block: BlockId(0),
        instruction: 3,
        operand: 0,
    };

    // Cross-swap: each target is interpreted as the pre-request %2 / %1 and
    // written directly; no chaining through a replacement map.
    let request = BatchReplaceRequest::new(vec![
        SiteReplacement::new(print_first.clone(), ValueId(2)),
        SiteReplacement::new(print_second.clone(), ValueId(1)),
    ]);
    let report = replace_uses_at_sites(&mut function, &request).unwrap();

    assert_eq!(
        report.change_for_site(&print_first),
        Some(&reflowir::rewrite::SiteChange {
            request_index: 0,
            site: print_first.clone(),
            old: ValueId(1),
            new: ValueId(2),
        })
    );
    assert_eq!(
        report.change_for_site(&print_second),
        Some(&reflowir::rewrite::SiteChange {
            request_index: 1,
            site: print_second.clone(),
            old: ValueId(2),
            new: ValueId(1),
        })
    );

    // Globally the swapped values keep their total use counts
    // (%1: two uses before and after via the second print + return;
    //  %2: one use before and after via the first print).  The site-level
    // records are therefore the accurate channel for this change.
    assert!(report.count_deltas.is_empty(), "{:?}", report.count_deltas);
    assert_eq!(print_first.read(&function), Some(ValueId(2)));
    assert_eq!(print_second.read(&function), Some(ValueId(1)));

    validate_ok(&function);
    let result = execute(
        &function,
        &[],
        &ExecutionOptions::default(),
        &mut StandardHost::default(),
    )
    .unwrap();
    assert_eq!(result.printed, vec![2, 1]);
    assert_eq!(result.returned, Some(1));

    run_dce(&mut function);
    validate_ok(&function);
}

#[test]
fn three_way_cycle_is_applied_without_chain_resolution() {
    let program = parse_program(CYCLE_IR).unwrap();
    let mut function = program.function("main").unwrap().clone();

    // instructions 3/4/5 are print %1 / print %2 / print %3.
    let sites = [
        UseSite::Instruction {
            block: BlockId(0),
            instruction: 3,
            operand: 0,
        },
        UseSite::Instruction {
            block: BlockId(0),
            instruction: 4,
            operand: 0,
        },
        UseSite::Instruction {
            block: BlockId(0),
            instruction: 5,
            operand: 0,
        },
    ];
    // Rotation: print sites get %2, %3, %1 — a cycle in value identities.
    let request = BatchReplaceRequest::new(vec![
        SiteReplacement::new(sites[0].clone(), ValueId(2)),
        SiteReplacement::new(sites[1].clone(), ValueId(3)),
        SiteReplacement::new(sites[2].clone(), ValueId(1)),
    ]);
    let report = replace_uses_at_sites(&mut function, &request).unwrap();
    assert_eq!(report.replaced_sites(), 3);

    validate_ok(&function);
    let result = execute(
        &function,
        &[],
        &ExecutionOptions::default(),
        &mut StandardHost::default(),
    )
    .unwrap();
    // If the implementation chained the cycle (e.g. resolved a map to a fixed
    // point), prints would collapse; direct pre-value writes give [2, 3, 1].
    assert_eq!(result.printed, vec![2, 3, 1]);
    assert_eq!(result.returned, Some(1));
}

#[test]
fn mapped_sites_interpret_swap_map_as_one_hop_pre_request() {
    let program = parse_program(SWAP_IR).unwrap();
    let mut function = program.function("main").unwrap().clone();
    let print_first = UseSite::Instruction {
        block: BlockId(0),
        instruction: 2,
        operand: 0,
    };
    let print_second = UseSite::Instruction {
        block: BlockId(0),
        instruction: 3,
        operand: 0,
    };

    let mut mapping = BTreeMap::new();
    mapping.insert(ValueId(1), ValueId(2));
    mapping.insert(ValueId(2), ValueId(1));
    let report = replace_mapped_sites(
        &mut function,
        &[print_first.clone(), print_second.clone()],
        &mapping,
    )
    .unwrap();
    assert_eq!(report.changes.len(), 2);
    assert_eq!(print_first.read(&function), Some(ValueId(2)));
    assert_eq!(print_second.read(&function), Some(ValueId(1)));

    let result = execute(
        &function,
        &[],
        &ExecutionOptions::default(),
        &mut StandardHost::default(),
    )
    .unwrap();
    assert_eq!(result.printed, vec![2, 1]);

    // A site whose current value is absent from the map is a conflict and
    // leaves the IR untouched.
    let mut function = program.function("main").unwrap().clone();
    let before = function.clone();
    let mut partial = BTreeMap::new();
    partial.insert(ValueId(1), ValueId(2));
    let error = replace_mapped_sites(&mut function, &[print_first, print_second], &partial)
        .expect_err("unmapped current value must reject the batch");
    assert!(error
        .conflicts()
        .iter()
        .any(|c| c.kind == BatchConflictKind::StaleSource));
    assert_eq!(function, before);
}

#[test]
fn invalid_positions_report_conflict_kinds_and_never_mutate() {
    let cases: Vec<(UseSite, BatchConflictKind)> = vec![
        (
            UseSite::Instruction {
                block: BlockId(99),
                instruction: 0,
                operand: 0,
            },
            BatchConflictKind::UnknownBlock,
        ),
        (
            UseSite::Terminator {
                block: BlockId(99),
                operand: 0,
            },
            BatchConflictKind::UnknownBlock,
        ),
        (
            UseSite::Phi {
                block: BlockId(3),
                phi: 7,
                incoming: 0,
            },
            BatchConflictKind::InvalidPhi,
        ),
        (
            UseSite::Phi {
                block: BlockId(3),
                phi: 0,
                incoming: 7,
            },
            BatchConflictKind::InvalidIncoming,
        ),
        (
            UseSite::Instruction {
                block: BlockId(0),
                instruction: 4,
                operand: 0,
            },
            BatchConflictKind::InvalidInstruction,
        ),
        // b0 instruction 0 is `%1 = const 0`: no operands.
        (
            UseSite::Instruction {
                block: BlockId(0),
                instruction: 0,
                operand: 0,
            },
            BatchConflictKind::InvalidOperand,
        ),
        // b1 instruction 0 is `%3 = const 2`: no operands.
        (
            UseSite::Instruction {
                block: BlockId(1),
                instruction: 0,
                operand: 5,
            },
            BatchConflictKind::InvalidOperand,
        ),
        // b1 terminator is `jump b3`: no operands.
        (
            UseSite::Terminator {
                block: BlockId(1),
                operand: 0,
            },
            BatchConflictKind::InvalidTerminatorOperand,
        ),
    ];

    for (site, expected_kind) in cases {
        let mut function = diamond_main();
        let before = function.clone();
        let error = replace_uses_at_sites(
            &mut function,
            &BatchReplaceRequest::new(vec![SiteReplacement::new(site.clone(), ValueId(1))]),
        )
        .expect_err("invalid site must be rejected");
        assert!(
            error
                .conflicts()
                .iter()
                .any(|conflict| conflict.kind == expected_kind),
            "expected {expected_kind:?} for {site:?}, got {error}"
        );
        assert_eq!(function, before, "failed batch mutated the IR for {site:?}");
    }
}

#[test]
fn mixed_valid_and_invalid_entries_reject_entire_batch() {
    let mut function = diamond_main();
    let before = function.clone();
    let good_site = diamond_print_site();
    let bad_site = UseSite::Phi {
        block: BlockId(3),
        phi: 0,
        incoming: 0,
    };

    // One legal edit and one cross-path phi edit in the same request.
    let request = BatchReplaceRequest::new(vec![
        SiteReplacement::new(good_site.clone(), ValueId(1)),
        SiteReplacement::new(bad_site.clone(), ValueId(6)),
    ]);
    let error =
        replace_uses_at_sites(&mut function, &request).expect_err("batch with a bad entry fails");
    assert_eq!(error.conflicts().len(), 1);
    assert_eq!(error.conflicts()[0].kind, BatchConflictKind::Unavailable);
    assert_eq!(error.conflicts()[0].request_index, 1);

    // The legal entry was not applied either.
    assert_eq!(function, before);
    assert_eq!(good_site.read(&function), Some(ValueId(7)));
}

#[test]
fn multiple_conflicts_are_reported_together() {
    let mut function = diamond_main();
    let request = BatchReplaceRequest::new(vec![
        SiteReplacement::new(
            UseSite::Instruction {
                block: BlockId(99),
                instruction: 0,
                operand: 0,
            },
            ValueId(1),
        ),
        SiteReplacement::new(
            UseSite::Phi {
                block: BlockId(3),
                phi: 9,
                incoming: 0,
            },
            ValueId(1),
        ),
    ]);
    let error = replace_uses_at_sites(&mut function, &request).expect_err("both entries invalid");
    assert_eq!(error.conflicts().len(), 2);
    let kinds: Vec<BatchConflictKind> = error.conflicts().iter().map(|c| c.kind).collect();
    assert!(kinds.contains(&BatchConflictKind::UnknownBlock));
    assert!(kinds.contains(&BatchConflictKind::InvalidPhi));
}

#[test]
fn expected_source_mismatch_is_conflict_and_match_succeeds() {
    let mut function = diamond_main();
    let site = diamond_print_site();
    let before = function.clone();

    let stale = SiteReplacement::new(site.clone(), ValueId(1)).with_expected(ValueId(4));
    let error = replace_uses_at_sites(&mut function, &BatchReplaceRequest::new(vec![stale]))
        .expect_err("wrong expected source must fail");
    assert_eq!(error.conflicts()[0].kind, BatchConflictKind::StaleSource);
    assert_eq!(function, before);

    let checked = SiteReplacement::new(site.clone(), ValueId(1)).with_expected(ValueId(7));
    let report =
        replace_uses_at_sites(&mut function, &BatchReplaceRequest::new(vec![checked])).unwrap();
    assert!(report.changed());
    assert_eq!(site.read(&function), Some(ValueId(1)));
}

#[test]
fn conflicting_duplicate_site_is_rejected_identical_duplicates_are_idempotent() {
    let mut function = diamond_main();
    let site = diamond_print_site();
    let before = function.clone();

    let conflicting = BatchReplaceRequest::new(vec![
        SiteReplacement::new(site.clone(), ValueId(1)),
        SiteReplacement::new(site.clone(), ValueId(2)),
    ]);
    let error =
        replace_uses_at_sites(&mut function, &conflicting).expect_err("ambiguous duplicate site");
    assert!(error
        .conflicts()
        .iter()
        .any(|c| c.kind == BatchConflictKind::DuplicateSite));
    assert_eq!(function, before);

    let identical = BatchReplaceRequest::new(vec![
        SiteReplacement::new(site.clone(), ValueId(1)),
        SiteReplacement::new(site.clone(), ValueId(1)),
    ]);
    let report = replace_uses_at_sites(&mut function, &identical).unwrap();
    assert_eq!(report.changes.len(), 2);
    assert_eq!(site.read(&function), Some(ValueId(1)));
    validate_ok(&function);
}

#[test]
fn batch_pass_runs_inside_pipeline_with_verification_and_dce() {
    let mut function = diamond_main();
    let request = BatchReplaceRequest::from_pairs(vec![
        (diamond_print_site(), ValueId(1)),
        (diamond_return_site(), ValueId(1)),
    ]);

    let mut pipeline = Pipeline::new();
    pipeline
        .push(BatchReplace::new(request))
        .push(DeadCodeElimination::default());
    let reports = pipeline
        .run(&mut function)
        .expect("pipeline with batch pass");
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0].pass, "batch-use-replace");
    assert!(reports[0].changed);

    validate_ok(&function);
    let result = execute(
        &function,
        &[4],
        &ExecutionOptions::default(),
        &mut StandardHost::default(),
    )
    .unwrap();
    assert_eq!(result.returned, Some(0));
    assert_eq!(result.printed, vec![0]);
}

#[test]
fn semantics_preserving_replace_then_dce_keeps_observable_result() {
    let program = parse_program(COPY_CHAIN_IR).unwrap();
    let mut function = program.function("main").unwrap().clone();
    let return_site = UseSite::Terminator {
        block: BlockId(0),
        operand: 0,
    };

    // Replace the return's use of the copy result %3 with its source %2,
    // which dominates the terminator in the same block.
    let request =
        BatchReplaceRequest::new(vec![
            SiteReplacement::new(return_site.clone(), ValueId(2)).with_expected(ValueId(3))
        ]);
    let report = function.replace_uses_at_sites(&request).unwrap();
    assert_eq!(report.change_at(0).unwrap().old, ValueId(3));
    assert_eq!(
        report.delta_for(ValueId(3)),
        Some(UseCountDelta {
            before: 1,
            after: 0
        })
    );
    assert_eq!(return_site.read(&function), Some(ValueId(2)));
    validate_ok(&function);

    // DCE removes the now-dead copy; verification must accept the result and
    // execution must still return 4 * 2 == 8.
    run_dce(&mut function);
    validate_ok(&function);
    let result = execute(
        &function,
        &[4],
        &ExecutionOptions::default(),
        &mut StandardHost::default(),
    )
    .unwrap();
    assert_eq!(result.returned, Some(8));
}

#[test]
fn empty_batch_is_successful_noop() {
    let mut function = diamond_main();
    let before = function.clone();
    let report = replace_uses_at_sites(&mut function, &BatchReplaceRequest::empty()).unwrap();
    assert!(!report.changed());
    assert!(report.changes.is_empty());
    assert_eq!(function, before);
}

#[test]
fn undefined_target_and_type_mismatch_are_conflicts() {
    // A target value that no parameter/phi/instruction defines.
    let mut function = diamond_main();
    let before = function.clone();
    let print_site = diamond_print_site();
    let error = replace_uses_at_sites(
        &mut function,
        &BatchReplaceRequest::new(vec![SiteReplacement::new(print_site.clone(), ValueId(999))]),
    )
    .expect_err("undefined replacement must fail");
    assert_eq!(error.conflicts()[0].kind, BatchConflictKind::UndefinedValue);
    assert_eq!(function, before);

    // b0 instruction 1 is `%2:i1 = gt %0:i64, %1:i64`; its lhs slot is i64.
    // Replacing it with %2 (an i1 value) is a type conflict.
    let mut function = diamond_main();
    let before = function.clone();
    let gt_lhs = UseSite::Instruction { block: BlockId(0), instruction: 1, operand: 0 };
    let error = replace_uses_at_sites(
        &mut function,
        &BatchReplaceRequest::new(vec![SiteReplacement::new(gt_lhs, ValueId(2))]),
    )
    .expect_err("i1 value cannot fill an i64 operand slot");
    assert!(error.conflicts().iter().any(|c| c.kind == BatchConflictKind::TypeMismatch));
    assert_eq!(function, before);
}

#[test]
fn pair_slice_entry_point_and_module_path_are_usable() {
    // The public module path and the &[(site, value)] convenience entry point.
    use reflowir::rewrite::batch_replace::SiteReplacement as ModuleSiteReplacement;
    let mut function = diamond_main();
    let site = diamond_return_site();
    let report = reflowir::rewrite::replace_site_pairs(&mut function, &[(site.clone(), ValueId(1))]).unwrap();
    assert!(report.changed());
    assert_eq!(site.read(&function), Some(ValueId(1)));

    // The alias export and the ir-root re-export name the same transaction.
    let mut function = diamond_main();
    let request = BatchReplaceRequest::new(vec![ModuleSiteReplacement::new(diamond_print_site(), ValueId(1))]);
    let report = reflowir::ir::replace_use_sites(&mut function, &request).unwrap();
    assert_eq!(report.replaced_sites(), 1);
}

