//! Provenance contract: parsing and normalization keep a stable mapping back
//! to the author's original input, diagnostics name primary and related
//! sources, reprinting never drifts provenance identities, and the mapping
//! never leaks into program semantics.

use reflowir::analysis::ValueNumbering;
use reflowir::compare::{compare_functions, ComparisonOptions};
use reflowir::execute::{execute, ExecutionOptions, StandardHost};
use reflowir::ir::{format_program, Origin, SourceSpan};
use reflowir::parse::parse_program;
use reflowir::rewrite::{
    Canonicalize, DeadCodeElimination, GlobalValueNumbering, Pass, PassContext, SimplifyCfg,
};
use reflowir::verify::{validate_program, DiagnosticCode, VerificationOptions};
use reflowir::Engine;

const DIAMOND: &str = include_str!("../examples/diamond.rir");
const LEGACY: &str = include_str!("../examples/legacy-diamond.rir1");

fn pos(span: SourceSpan) -> (u32, u32) {
    (span.line, span.column)
}

#[test]
fn parser_tracks_every_value_phi_input_and_edge() {
    let program = parse_program(DIAMOND).unwrap();
    let function = &program.functions[0];

    // Parameter %0 sits at column 11 of the `func` header (line 4).
    assert_eq!(function.parameters[0].origin.primary, SourceSpan::new(4, 11, 2));

    let entry = &function.blocks[0];
    assert_eq!(entry.origin.primary, SourceSpan::new(5, 9, 2));
    // Instruction origins anchor at the result token of the original line.
    assert_eq!(entry.instructions[0].origin.primary, SourceSpan::new(6, 5, 2));
    assert_eq!(entry.instructions[1].origin.primary, SourceSpan::new(7, 5, 2));
    // The branch statement and each of its two edges.
    assert_eq!(entry.terminator_origin.primary, SourceSpan::new(8, 5, 17));
    let edges = entry.terminator.edges();
    assert_eq!(edges[0].origin.primary, SourceSpan::new(8, 16, 2));
    assert_eq!(edges[1].origin.primary, SourceSpan::new(8, 20, 2));

    let join = &function.blocks[3];
    let phi = &join.phis[0];
    assert_eq!(phi.origin.primary, SourceSpan::new(18, 5, 2));
    // Each phi input points at its own `bN:%M` token in the original text.
    assert_eq!(phi.incoming[0].origin.primary, SourceSpan::new(18, 19, 5));
    assert_eq!(phi.incoming[1].origin.primary, SourceSpan::new(18, 26, 5));
    // Result-free instructions anchor at the statement.
    assert_eq!(join.instructions[0].origin.primary, SourceSpan::new(19, 5, 8));
}

#[test]
fn v1_migration_keeps_legacy_coordinates() {
    let program = parse_program(LEGACY).unwrap();
    let function = &program.functions[0];

    // `%4 = mul %0 %3` is line 11 of the v1 input.
    let mul = &function.blocks[1].instructions[1];
    assert_eq!(mul.origin.primary, SourceSpan::new(11, 1, 2));

    // `branch %2 positive nonpositive` is line 8; its edge tokens are the labels.
    let edges = function.blocks[0].terminator.edges();
    assert_eq!(edges[0].origin.primary, SourceSpan::new(8, 11, 8));
    assert_eq!(edges[1].origin.primary, SourceSpan::new(8, 20, 11));

    // `%7 = phi positive:%4, nonpositive:%6` is line 18.
    let phi = &function.blocks[3].phis[0];
    assert_eq!(phi.origin.primary, SourceSpan::new(18, 1, 2));
    assert_eq!(phi.incoming[0].origin.primary, SourceSpan::new(18, 10, 11));
    assert_eq!(phi.incoming[1].origin.primary, SourceSpan::new(18, 23, 14));
}

#[test]
fn reprint_and_reparse_preserves_provenance_identity() {
    let program = parse_program(DIAMOND).unwrap();
    let once = parse_program(&format_program(&program)).unwrap();
    // Reparsing the printed text restores the original coordinates verbatim
    // rather than positions in the new text.
    assert_eq!(program, once);
    let twice = parse_program(&format_program(&once)).unwrap();
    assert_eq!(once, twice);
    // The printed form itself reaches a fixed point.
    assert_eq!(format_program(&program), format_program(&twice));
}

#[test]
fn migrated_program_roundtrips_to_legacy_coordinates() {
    let migrated = parse_program(LEGACY).unwrap();
    let printed = format_program(&migrated);
    let reparsed = parse_program(&printed).unwrap();
    assert_eq!(migrated, reparsed);
    // Errors on the reprinted program still point at v1 lines, not the new text.
    let mut broken = reparsed.clone();
    broken.functions[0].blocks[3].terminator = reflowir::ir::Terminator::Return(Some(reflowir::ir::ValueId(99)));
    let report = validate_program(&broken, &VerificationOptions::default());
    let undefined = report
        .errors()
        .find(|diagnostic| diagnostic.code == DiagnosticCode::UndefinedValue)
        .expect("undefined value diagnostic");
    assert_eq!(undefined.span.line, 19, "diagnostic must reference the v1 input line");
}

#[test]
fn merged_values_report_primary_and_related_sources() {
    // Two identical constants in different blocks: GVN merges the second into
    // the first.  The survivor must carry both original sites.
    let source = "reflow 2\n\nfunc main(%0:i64) -> i64 entry b0 {\n  block b0 \"entry\":\n    %1:i64 = const 7\n    branch %0, b1, b2\n  block b1 \"then\":\n    %2:i64 = const 7\n    %3:i64 = add %1, %2\n    return %3\n  block b2 \"else\":\n    return %1\n}\n";
    let program = parse_program(source).unwrap();
    let mut function = program.functions[0].clone();
    let mut context = PassContext::default();
    GlobalValueNumbering.run(&mut function, &mut context).unwrap();

    let survivor = function.definition_origin(reflowir::ir::ValueId(1)).unwrap();
    assert_eq!(survivor.primary, SourceSpan::new(5, 5, 2));
    assert_eq!(survivor.related, vec![SourceSpan::new(8, 5, 2)]);

    // A diagnostic anchored on the survivor names the merged-away site too.
    let report = validate_program(&{
        let mut program = program.clone();
        program.functions[0] = function.clone();
        program.functions[0].blocks[0].instructions[0].ty = reflowir::ir::Type::I1;
        program
    }, &VerificationOptions::default());
    let mismatch = report
        .errors()
        .find(|diagnostic| diagnostic.code == DiagnosticCode::ResultTypeMismatch)
        .expect("result type mismatch");
    assert_eq!(pos(mismatch.span), (5, 5));
    assert_eq!(mismatch.related.iter().map(|span| pos(*span)).collect::<Vec<_>>(), vec![(8, 5)]);
    let rendered = mismatch.to_string();
    assert!(rendered.contains("at 5:5"), "{rendered}");
    assert!(rendered.contains("related: 8:5"), "{rendered}");
}

#[test]
fn canonicalize_absorbs_copy_and_phi_origins() {
    let source = "reflow 2\n\nfunc main(%0:i64) -> i64 entry b0 {\n  block b0 \"entry\":\n    %1:i64 = copy %0\n    %2:i64 = add %1, %0\n    return %2\n}\n";
    let program = parse_program(source).unwrap();
    let mut function = program.functions[0].clone();
    let mut context = PassContext::default();
    Canonicalize.run(&mut function, &mut context).unwrap();
    // `%1 = copy %0` (line 5) folds into the parameter %0 (line 3, column 11).
    let survivor = function.definition_origin(reflowir::ir::ValueId(0)).unwrap();
    assert_eq!(survivor.primary, SourceSpan::new(3, 11, 2));
    assert_eq!(survivor.related, vec![SourceSpan::new(5, 5, 2)]);
}

#[test]
fn deleted_definitions_keep_their_source_in_change_records() {
    let source = "reflow 2\n\nfunc main(%0:i64) -> i64 entry b0 {\n  block b0 \"entry\":\n    %1:i64 = const 7\n    %2:i64 = const 9\n    return %1\n}\n";
    let program = parse_program(source).unwrap();
    let mut function = program.functions[0].clone();
    let mut context = PassContext::default();
    let changed = DeadCodeElimination::default().run(&mut function, &mut context).unwrap();
    assert!(changed);
    let change = context.changes.last().expect("dce change record");
    assert!(change.summary.contains("6:5"), "summary names the deleted site: {}", change.summary);
}

#[test]
fn bypassed_edges_absorb_the_removed_jump_source() {
    // b1 is an empty jump-only block; simplify-cfg bypasses it.
    let source = "reflow 2\n\nfunc main(%0:i64) -> i64 entry b0 {\n  block b0 \"entry\":\n    jump b1\n  block b1 \"mid\":\n    jump b2\n  block b2 \"end\":\n    return %0\n}\n";
    let program = parse_program(source).unwrap();
    let mut function = program.functions[0].clone();
    let mut context = PassContext::default();
    SimplifyCfg.run(&mut function, &mut context).unwrap();
    assert_eq!(function.blocks.len(), 2);
    let edges = function.blocks[0].terminator.edges();
    assert_eq!(edges[0].target, reflowir::ir::BlockId(2));
    // The composite edge still points at the original `b1` target token
    // (line 5) and remembers the bypassed `b2` target (line 7) as related.
    assert_eq!(edges[0].origin.primary, SourceSpan::new(5, 10, 2));
    assert_eq!(edges[0].origin.related, vec![SourceSpan::new(7, 10, 2)]);
    let change = context.changes.last().expect("bypass change record");
    assert!(change.summary.contains("6:9"), "summary names the bypassed block: {}", change.summary);
}

#[test]
fn duplicate_definition_points_at_both_sites() {
    let source = "reflow 2\n\nfunc main(%0:i64) -> i64 entry b0 {\n  block b0 \"entry\":\n    %1:i64 = const 7\n    %1:i64 = const 9\n    return %1\n}\n";
    let program = parse_program(source).unwrap();
    let report = validate_program(&program, &VerificationOptions::default());
    let duplicate = report
        .errors()
        .find(|diagnostic| diagnostic.code == DiagnosticCode::DuplicateDefinition)
        .expect("duplicate definition");
    assert_eq!(pos(duplicate.span), (6, 5));
    assert_eq!(duplicate.related.iter().map(|span| pos(*span)).collect::<Vec<_>>(), vec![(5, 5)]);
}

#[test]
fn unknown_successor_points_at_the_edge_token() {
    let source = "reflow 2\n\nfunc main(%0:i64) -> i64 entry b0 {\n  block b0 \"entry\":\n    branch %0, b1, b9\n  block b1 \"ok\":\n    return %0\n}\n";
    let program = parse_program(source).unwrap();
    let report = validate_program(&program, &VerificationOptions::default());
    let unknown = report
        .errors()
        .find(|diagnostic| diagnostic.code == DiagnosticCode::UnknownSuccessor)
        .expect("unknown successor");
    // The `b9` token starts at column 20 of line 5.
    assert_eq!(pos(unknown.span), (5, 20));
}

#[test]
fn provenance_does_not_leak_into_program_semantics() {
    // A non-canonical layout: blank lines and deep indentation mean positions
    // in the reprinted text differ from the author's original coordinates.
    let source = "reflow 2\n\n\nfunc main(%0:i64) -> i64 entry b0 {\n\n   block b0 \"entry\":\n        %1:i64 = const 4\n        return %1\n}\n";
    let program = parse_program(source).unwrap();
    let printed = format_program(&program);

    // Provenance travels as comments, never as program metadata.
    assert!(printed.contains("# prov"));
    let reparsed = parse_program(&printed).unwrap();
    assert!(!reparsed.metadata.keys().any(|key| key.contains("prov")));
    assert_eq!(reparsed.metadata, program.metadata);
    // Reparsing restores the author's coordinates (line 7, column 9) even
    // though the statement sits elsewhere in the printed text.
    assert_eq!(reparsed.functions[0].blocks[0].instructions[0].origin.primary, SourceSpan::new(7, 9, 2));

    // Stripping the comments changes provenance but not behavior: execution,
    // value numbering, and the equivalence oracle are provenance-blind.
    let stripped_text = printed
        .lines()
        .map(|line| line.split('#').next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");
    let stripped = parse_program(&stripped_text).unwrap();
    assert_ne!(
        stripped.functions[0].blocks[0].instructions[0].origin,
        reparsed.functions[0].blocks[0].instructions[0].origin,
        "without comments the coordinates recompute from the new text"
    );
    let left = execute(&reparsed.functions[0], &[4], &ExecutionOptions::default(), &mut StandardHost::default()).unwrap();
    let right = execute(&stripped.functions[0], &[4], &ExecutionOptions::default(), &mut StandardHost::default()).unwrap();
    assert_eq!(left.returned, right.returned);
    assert_eq!(left.printed, right.printed);
    let comparison = compare_functions(&reparsed.functions[0], &stripped.functions[0], &ComparisonOptions::default());
    assert!(comparison.equivalent, "{:#?}", comparison.counterexample);
    let left_numbering = ValueNumbering::compute(&reparsed.functions[0]);
    let right_numbering = ValueNumbering::compute(&stripped.functions[0]);
    for value in reparsed.functions[0].blocks.iter().flat_map(|block| block.defined_values()) {
        assert_eq!(left_numbering.value_number(value), right_numbering.value_number(value));
    }
}

#[test]
fn malformed_provenance_comments_are_ignored_not_errors() {
    // An annotation must never decide whether the program itself is valid.
    let source = "reflow 2\n\nfunc main(%0:i64) -> i64 entry b0 {  # prov params garbage\n  block b0 \"entry\":  # prov 5:9\n    %1:i64 = const 7  # prov not-a-span\n    return %1  # prov 1:2:3 edges 4:5:6\n}\n";
    let program = parse_program(source).unwrap();
    let function = &program.functions[0];
    // Malformed sections fall back to positions computed from this text.
    assert_eq!(function.parameters[0].origin.primary, SourceSpan::new(3, 11, 2));
    assert_eq!(function.blocks[0].origin.primary, SourceSpan::new(4, 9, 2));
    assert_eq!(function.blocks[0].instructions[0].origin.primary, SourceSpan::new(5, 5, 2));
    // A well-formed statement origin still applies; the stray `edges` section
    // is dropped because `return` has no edges.
    assert_eq!(function.blocks[0].terminator_origin.primary, SourceSpan::new(1, 2, 3));
    let report = validate_program(&program, &VerificationOptions::default());
    assert!(report.is_valid(), "{:#?}", report.diagnostics);
}

#[test]
fn identical_tokens_on_one_line_get_distinct_spans() {
    // Both branch targets and both phi inputs are textually identical; the
    // parser must still anchor each edge and input at its own column.
    let source = "reflow 2\n\nfunc main(%0:i1) -> i64 entry b0 {\n  block b0 \"entry\":\n    branch %0, b1, b1\n  block b1 \"mid\":\n    %1:i64 = const 3\n    return %1\n}\n";
    let program = parse_program(source).unwrap();
    let edges = program.functions[0].blocks[0].terminator.edges();
    assert_eq!(pos(edges[0].origin.primary), (5, 16));
    assert_eq!(pos(edges[1].origin.primary), (5, 20));
    // Reprinting and reparsing keeps the two edges distinct and stable.
    let reparsed = parse_program(&format_program(&program)).unwrap();
    assert_eq!(program, reparsed);
}

#[test]
fn service_format_reload_keeps_provenance_stable() {
    use reflowir::service::{Request, Response, Session};
    let mut session = Session::default();
    session
        .handle(Request::Load { name: "a".into(), source: LEGACY.to_string() })
        .unwrap();
    let Response::Text(text) = session.handle(Request::Format { name: "a".into() }).unwrap() else {
        panic!("format returns text")
    };
    session
        .handle(Request::Load { name: "b".into(), source: text })
        .unwrap();
    // A program loaded from its own formatted output is identical, v1
    // coordinates included.
    assert_eq!(session.get("a"), session.get("b"));
}

#[test]
fn rewrite_pipeline_preserves_provenance_through_merges() {
    let source = "reflow 2\n\nfunc main(%0:i64) -> i64 entry b0 {\n  block b0 \"entry\":\n    %1:i64 = const 7\n    %2:i64 = copy %1\n    %3:i64 = add %2, %1\n    return %3\n}\n";
    let engine = Engine::default();
    let program = engine.load(source).unwrap();
    let report = engine.rewrite(&program).unwrap();
    // The pipeline output reprints with provenance; reparsing keeps it stable.
    let reparsed = parse_program(&report.text).unwrap();
    assert_eq!(reparsed, report.program);
    let once = format_program(&reparsed);
    assert_eq!(parse_program(&once).unwrap(), reparsed);
    // The copy at line 6 was merged into `%1`; the surviving constant at line
    // 5 carries it as a related source.
    let survivor = reparsed.functions[0]
        .definition_origin(reflowir::ir::ValueId(1))
        .cloned()
        .unwrap_or(Origin::UNKNOWN);
    assert_eq!(survivor.primary, SourceSpan::new(5, 5, 2));
    assert!(survivor.related.contains(&SourceSpan::new(6, 5, 2)), "{survivor:?}");
}
