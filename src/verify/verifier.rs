use std::collections::{BTreeMap, BTreeSet};

use crate::analysis::{reachable_blocks, ControlFlowGraph, DominatorTree};
use crate::ir::{BlockId, Effect, Function, Opcode, Program, Terminator, Type, ValueId};

use super::{Diagnostic, DiagnosticCode, ValidationReport};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerificationOptions {
    pub reject_unreachable: bool,
    pub require_explicit_effects: bool,
    pub require_all_results: bool,
}

impl Default for VerificationOptions {
    fn default() -> Self {
        Self {
            reject_unreachable: false,
            require_explicit_effects: true,
            require_all_results: true,
        }
    }
}

#[derive(Clone, Copy)]
struct Definition {
    block: Option<BlockId>,
    ty: Type,
    order: usize,
}

pub fn validate_program(program: &Program, options: &VerificationOptions) -> ValidationReport {
    let mut report = ValidationReport::default();
    let mut names = BTreeSet::new();
    for function in &program.functions {
        if !names.insert(&function.name) {
            report.push(
                Diagnostic::error(
                    DiagnosticCode::DuplicateFunction,
                    format!("function `{}` is defined more than once", function.name),
                )
                .in_function(&function.name),
            );
        }
        report.extend(validate_function(function, options));
    }
    report.sort();
    report
}

pub fn validate_function(function: &Function, options: &VerificationOptions) -> ValidationReport {
    let mut report = ValidationReport::default();
    if function.blocks.is_empty() {
        report.push(
            Diagnostic::error(DiagnosticCode::EmptyFunction, "function has no blocks")
                .in_function(&function.name),
        );
        return report;
    }
    let mut block_ids = BTreeSet::new();
    for block in &function.blocks {
        if !block_ids.insert(block.id) {
            report.push(
                Diagnostic::error(
                    DiagnosticCode::DuplicateBlock,
                    format!("block {} is duplicated", block.id),
                )
                .in_function(&function.name)
                .in_block(&block.name)
                .at(block.span),
            );
        }
    }
    if !block_ids.contains(&function.entry) {
        report.push(
            Diagnostic::error(
                DiagnosticCode::MissingEntry,
                format!("entry {} does not exist", function.entry),
            )
            .in_function(&function.name),
        );
        return report;
    }
    for block in &function.blocks {
        for successor in block.successors() {
            if !block_ids.contains(&successor) {
                report.push(
                    Diagnostic::error(
                        DiagnosticCode::UnknownSuccessor,
                        format!("terminator targets missing block {}", successor),
                    )
                    .in_function(&function.name)
                    .in_block(&block.name)
                    .at(block.span),
                );
            }
        }
    }
    if !report.is_valid() {
        return report;
    }
    let cfg = ControlFlowGraph::new(function);
    let reachable = reachable_blocks(&cfg);
    for block in &function.blocks {
        if !reachable.contains(&block.id) {
            let diagnostic = if options.reject_unreachable {
                Diagnostic::error(
                    DiagnosticCode::UnreachableBlock,
                    format!("block {} is unreachable", block.id),
                )
            } else {
                Diagnostic::warning(
                    DiagnosticCode::UnreachableBlock,
                    format!("block {} is unreachable", block.id),
                )
            };
            report.push(
                diagnostic
                    .in_function(&function.name)
                    .in_block(&block.name)
                    .at(block.span),
            );
        }
    }
    let dominators = DominatorTree::compute(&cfg);
    let mut definitions = BTreeMap::<ValueId, Definition>::new();
    for parameter in &function.parameters {
        insert_definition(
            &mut report,
            &mut definitions,
            function,
            parameter.value,
            Definition {
                block: None,
                ty: parameter.ty,
                order: 0,
            },
            None,
        );
    }
    for block in &function.blocks {
        for phi in &block.phis {
            insert_definition(
                &mut report,
                &mut definitions,
                function,
                phi.result,
                Definition {
                    block: Some(block.id),
                    ty: phi.ty,
                    order: 0,
                },
                Some((&block.name, phi.span)),
            );
        }
        for (index, instruction) in block.instructions.iter().enumerate() {
            if let Some(result) = instruction.result {
                insert_definition(
                    &mut report,
                    &mut definitions,
                    function,
                    result,
                    Definition {
                        block: Some(block.id),
                        ty: instruction.ty,
                        order: index + 1,
                    },
                    Some((&block.name, instruction.span)),
                );
            }
        }
    }
    validate_phis(function, &cfg, &definitions, &dominators, &mut report);
    for block in &function.blocks {
        for (index, instruction) in block.instructions.iter().enumerate() {
            validate_instruction(
                function,
                block.id,
                &block.name,
                index + 1,
                instruction,
                &definitions,
                &dominators,
                options,
                &mut report,
            );
        }
        for operand in block.terminator.operands() {
            validate_use(
                function,
                block.id,
                &block.name,
                usize::MAX,
                operand,
                block.span,
                &definitions,
                &dominators,
                &mut report,
            );
        }
        validate_terminator(
            function,
            block.id,
            &block.name,
            &block.terminator,
            &definitions,
            &mut report,
        );
    }
    report.sort();
    report
}

fn insert_definition(
    report: &mut ValidationReport,
    definitions: &mut BTreeMap<ValueId, Definition>,
    function: &Function,
    value: ValueId,
    definition: Definition,
    place: Option<(&str, crate::ir::SourceSpan)>,
) {
    if definitions.insert(value, definition).is_some() {
        let mut diagnostic = Diagnostic::error(
            DiagnosticCode::DuplicateDefinition,
            format!("value {} has multiple definitions", value),
        )
        .in_function(&function.name);
        if let Some((block, span)) = place {
            diagnostic = diagnostic.in_block(block).at(span);
        }
        report.push(diagnostic);
    }
}

fn validate_phis(
    function: &Function,
    cfg: &ControlFlowGraph,
    definitions: &BTreeMap<ValueId, Definition>,
    dominators: &DominatorTree,
    report: &mut ValidationReport,
) {
    for block in &function.blocks {
        let expected = cfg
            .predecessors(block.id)
            .iter()
            .copied()
            .collect::<BTreeSet<_>>();
        for phi in &block.phis {
            let actual = phi
                .incoming
                .iter()
                .map(|incoming| incoming.predecessor)
                .collect::<BTreeSet<_>>();
            if actual.len() != phi.incoming.len() {
                report.push(
                    Diagnostic::error(
                        DiagnosticCode::PhiDuplicatePredecessor,
                        format!("phi {} repeats a predecessor", phi.result),
                    )
                    .in_function(&function.name)
                    .in_block(&block.name)
                    .at(phi.span),
                );
            }
            if actual != expected {
                report.push(
                    Diagnostic::error(
                        DiagnosticCode::PhiPredecessorMismatch,
                        format!(
                            "phi {} inputs {:?} do not match CFG predecessors {:?}",
                            phi.result, actual, expected
                        ),
                    )
                    .in_function(&function.name)
                    .in_block(&block.name)
                    .at(phi.span),
                );
            }
            for incoming in &phi.incoming {
                let Some(definition) = definitions.get(&incoming.value) else {
                    report.push(
                        Diagnostic::error(
                            DiagnosticCode::UndefinedValue,
                            format!("phi {} uses undefined {}", phi.result, incoming.value),
                        )
                        .in_function(&function.name)
                        .in_block(&block.name)
                        .at(phi.span),
                    );
                    continue;
                };
                if definition.ty != phi.ty {
                    report.push(
                        Diagnostic::error(
                            DiagnosticCode::PhiTypeMismatch,
                            format!(
                                "phi {} is {} but incoming {} is {}",
                                phi.result, phi.ty, incoming.value, definition.ty
                            ),
                        )
                        .in_function(&function.name)
                        .in_block(&block.name)
                        .at(phi.span),
                    );
                }
                if let Some(def_block) = definition.block {
                    if !dominators.dominates(def_block, incoming.predecessor) {
                        report.push(
                            Diagnostic::error(
                                DiagnosticCode::NonDominatingDefinition,
                                format!(
                                    "{} does not dominate phi edge {} -> {}",
                                    incoming.value, incoming.predecessor, block.id
                                ),
                            )
                            .in_function(&function.name)
                            .in_block(&block.name)
                            .at(phi.span),
                        );
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_instruction(
    function: &Function,
    block: BlockId,
    block_name: &str,
    order: usize,
    instruction: &crate::ir::Instruction,
    definitions: &BTreeMap<ValueId, Definition>,
    dominators: &DominatorTree,
    options: &VerificationOptions,
    report: &mut ValidationReport,
) {
    for operand in instruction.opcode.operands() {
        validate_use(
            function,
            block,
            block_name,
            order,
            operand,
            instruction.span,
            definitions,
            dominators,
            report,
        );
    }
    let expected = instruction.opcode.result_type();
    if instruction.ty != expected
        && !(matches!(instruction.opcode, Opcode::Call { .. }) && instruction.ty != Type::Unit)
    {
        report.push(
            Diagnostic::error(
                DiagnosticCode::ResultTypeMismatch,
                format!(
                    "instruction result is {} but opcode produces {}",
                    instruction.ty, expected
                ),
            )
            .in_function(&function.name)
            .in_block(block_name)
            .at(instruction.span),
        );
    }
    if expected == Type::Unit && instruction.result.is_some() {
        report.push(
            Diagnostic::error(
                DiagnosticCode::UnitResultBound,
                "unit instruction cannot bind a value",
            )
            .in_function(&function.name)
            .in_block(block_name)
            .at(instruction.span),
        );
    }
    if options.require_all_results && expected != Type::Unit && instruction.result.is_none() {
        report.push(
            Diagnostic::error(
                DiagnosticCode::MissingResult,
                "value-producing instruction has no result",
            )
            .in_function(&function.name)
            .in_block(block_name)
            .at(instruction.span),
        );
    }
    match &instruction.opcode {
        Opcode::Binary { op, lhs, rhs } => {
            require_type(
                function,
                block_name,
                *lhs,
                Type::I64,
                instruction.span,
                definitions,
                report,
            );
            require_type(
                function,
                block_name,
                *rhs,
                Type::I64,
                instruction.span,
                definitions,
                report,
            );
            if instruction.ty != op.result_type() {
                report.push(
                    Diagnostic::error(
                        DiagnosticCode::ResultTypeMismatch,
                        format!("{} produces {}", op, op.result_type()),
                    )
                    .in_function(&function.name)
                    .in_block(block_name)
                    .at(instruction.span),
                );
            }
        }
        Opcode::Select {
            condition,
            when_true,
            when_false,
        } => {
            require_type(
                function,
                block_name,
                *condition,
                Type::I1,
                instruction.span,
                definitions,
                report,
            );
            let left = definitions.get(when_true).map(|definition| definition.ty);
            let right = definitions.get(when_false).map(|definition| definition.ty);
            if left != right || left != Some(instruction.ty) {
                report.push(
                    Diagnostic::error(
                        DiagnosticCode::OperandTypeMismatch,
                        "select alternatives must match its result type",
                    )
                    .in_function(&function.name)
                    .in_block(block_name)
                    .at(instruction.span),
                );
            }
        }
        Opcode::Alloc { cells } if *cells == 0 => report.push(
            Diagnostic::error(
                DiagnosticCode::InvalidAllocation,
                "allocation must contain at least one cell",
            )
            .in_function(&function.name)
            .in_block(block_name)
            .at(instruction.span),
        ),
        Opcode::Load { address, .. } => require_type(
            function,
            block_name,
            *address,
            Type::Ptr,
            instruction.span,
            definitions,
            report,
        ),
        Opcode::Store { address, value, .. } => {
            require_type(
                function,
                block_name,
                *address,
                Type::Ptr,
                instruction.span,
                definitions,
                report,
            );
            require_type(
                function,
                block_name,
                *value,
                Type::I64,
                instruction.span,
                definitions,
                report,
            );
        }
        Opcode::Assert { condition, .. } => require_type(
            function,
            block_name,
            *condition,
            Type::I1,
            instruction.span,
            definitions,
            report,
        ),
        Opcode::Call { effect, .. }
            if options.require_explicit_effects
                && *effect == Effect::Pure
                && instruction.opcode.can_trap() =>
        {
            report.push(
                Diagnostic::warning(
                    DiagnosticCode::InconsistentCall,
                    "a pure call is still modeled as trapping; DCE will retain it",
                )
                .in_function(&function.name)
                .in_block(block_name)
                .at(instruction.span),
            );
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_use(
    function: &Function,
    block: BlockId,
    block_name: &str,
    order: usize,
    value: ValueId,
    span: crate::ir::SourceSpan,
    definitions: &BTreeMap<ValueId, Definition>,
    dominators: &DominatorTree,
    report: &mut ValidationReport,
) {
    let Some(definition) = definitions.get(&value) else {
        report.push(
            Diagnostic::error(
                DiagnosticCode::UndefinedValue,
                format!("use of undefined {}", value),
            )
            .in_function(&function.name)
            .in_block(block_name)
            .at(span),
        );
        return;
    };
    if let Some(def_block) = definition.block {
        if def_block == block && definition.order >= order {
            report.push(
                Diagnostic::error(
                    DiagnosticCode::UseBeforeDefinition,
                    format!("{} is used before its definition", value),
                )
                .in_function(&function.name)
                .in_block(block_name)
                .at(span),
            );
        } else if def_block != block && !dominators.dominates(def_block, block) {
            report.push(
                Diagnostic::error(
                    DiagnosticCode::NonDominatingDefinition,
                    format!(
                        "definition of {} in {} does not dominate {}",
                        value, def_block, block
                    ),
                )
                .in_function(&function.name)
                .in_block(block_name)
                .at(span),
            );
        }
    }
}

fn validate_terminator(
    function: &Function,
    _block: BlockId,
    block_name: &str,
    terminator: &Terminator,
    definitions: &BTreeMap<ValueId, Definition>,
    report: &mut ValidationReport,
) {
    match terminator {
        Terminator::Branch { condition, .. } => require_type(
            function,
            block_name,
            *condition,
            Type::I1,
            crate::ir::SourceSpan::UNKNOWN,
            definitions,
            report,
        ),
        Terminator::Return(value) => {
            let actual = value
                .and_then(|value| definitions.get(&value).map(|definition| definition.ty))
                .unwrap_or(Type::Unit);
            if actual != function.return_type {
                report.push(
                    Diagnostic::error(
                        DiagnosticCode::ReturnTypeMismatch,
                        format!(
                            "function returns {} but terminator returns {}",
                            function.return_type, actual
                        ),
                    )
                    .in_function(&function.name)
                    .in_block(block_name),
                );
            }
        }
        _ => {}
    }
}

fn require_type(
    function: &Function,
    block_name: &str,
    value: ValueId,
    expected: Type,
    span: crate::ir::SourceSpan,
    definitions: &BTreeMap<ValueId, Definition>,
    report: &mut ValidationReport,
) {
    if let Some(definition) = definitions.get(&value) {
        if definition.ty != expected {
            report.push(
                Diagnostic::error(
                    DiagnosticCode::OperandTypeMismatch,
                    format!(
                        "{} has type {}, expected {}",
                        value, definition.ty, expected
                    ),
                )
                .in_function(&function.name)
                .in_block(block_name)
                .at(span),
            );
        }
    }
}
