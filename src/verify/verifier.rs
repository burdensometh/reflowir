use std::collections::{BTreeMap, BTreeSet};

use crate::analysis::{reachable_blocks, ControlFlowGraph, DominatorTree};
use crate::ir::{BlockId, Effect, Function, Opcode, Origin, Program, SourceSpan, Terminator, Type, ValueId};

use super::{Diagnostic, DiagnosticCode, ValidationReport};

#[derive(Clone, Debug)]
pub struct VerificationOptions {
    pub reject_unreachable: bool,
    pub require_explicit_effects: bool,
    pub require_all_results: bool,
}

impl Default for VerificationOptions {
    fn default() -> Self {
        Self { reject_unreachable: false, require_explicit_effects: true, require_all_results: true }
    }
}

#[derive(Clone, Copy)]
struct Definition { block: Option<BlockId>, ty: Type, order: usize, span: SourceSpan }

pub fn validate_program(program: &Program, options: &VerificationOptions) -> ValidationReport {
    let mut report = ValidationReport::default();
    let mut names = BTreeSet::new();
    for function in &program.functions {
        if !names.insert(&function.name) {
            report.push(Diagnostic::error(DiagnosticCode::DuplicateFunction, format!("function `{}` is defined more than once", function.name)).in_function(&function.name));
        }
        report.extend(validate_function(function, options));
    }
    report.sort();
    report
}

pub fn validate_function(function: &Function, options: &VerificationOptions) -> ValidationReport {
    let mut report = ValidationReport::default();
    if function.blocks.is_empty() {
        report.push(Diagnostic::error(DiagnosticCode::EmptyFunction, "function has no blocks").in_function(&function.name));
        return report;
    }
    let mut block_ids = BTreeMap::new();
    for block in &function.blocks {
        if let Some(first) = block_ids.insert(block.id, block.origin.primary) {
            report.push(Diagnostic::error(DiagnosticCode::DuplicateBlock, format!("block {} is duplicated", block.id)).in_function(&function.name).in_block(&block.name).at_origin(&block.origin).with_related(first));
        }
    }
    if !block_ids.contains_key(&function.entry) {
        report.push(Diagnostic::error(DiagnosticCode::MissingEntry, format!("entry {} does not exist", function.entry)).in_function(&function.name));
        return report;
    }
    for block in &function.blocks {
        for edge in block.terminator.edges() {
            if !block_ids.contains_key(&edge.target) {
                report.push(Diagnostic::error(DiagnosticCode::UnknownSuccessor, format!("terminator targets missing block {}", edge.target)).in_function(&function.name).in_block(&block.name).at_origin(&edge.origin));
            }
        }
    }
    if !report.is_valid() { return report; }
    let cfg = ControlFlowGraph::new(function);
    let reachable = reachable_blocks(&cfg);
    for block in &function.blocks {
        if !reachable.contains(&block.id) {
            let diagnostic = if options.reject_unreachable { Diagnostic::error(DiagnosticCode::UnreachableBlock, format!("block {} is unreachable", block.id)) } else { Diagnostic::warning(DiagnosticCode::UnreachableBlock, format!("block {} is unreachable", block.id)) };
            report.push(diagnostic.in_function(&function.name).in_block(&block.name).at_origin(&block.origin));
        }
    }
    let dominators = DominatorTree::compute(&cfg);
    let mut definitions = BTreeMap::<ValueId, Definition>::new();
    for parameter in &function.parameters {
        insert_definition(&mut report, &mut definitions, function, parameter.value, Definition { block: None, ty: parameter.ty, order: 0, span: parameter.origin.primary }, None, Some(&parameter.origin));
    }
    for block in &function.blocks {
        for phi in &block.phis {
            insert_definition(&mut report, &mut definitions, function, phi.result, Definition { block: Some(block.id), ty: phi.ty, order: 0, span: phi.origin.primary }, Some(&block.name), Some(&phi.origin));
        }
        for (index, instruction) in block.instructions.iter().enumerate() {
            if let Some(result) = instruction.result {
                insert_definition(&mut report, &mut definitions, function, result, Definition { block: Some(block.id), ty: instruction.ty, order: index + 1, span: instruction.origin.primary }, Some(&block.name), Some(&instruction.origin));
            }
        }
    }
    validate_phis(function, &cfg, &definitions, &dominators, &mut report);
    for block in &function.blocks {
        for (index, instruction) in block.instructions.iter().enumerate() {
            validate_instruction(function, block.id, &block.name, index + 1, instruction, &definitions, &dominators, options, &mut report);
        }
        for operand in block.terminator.operands() {
            validate_use(function, block.id, &block.name, usize::MAX, operand, &block.terminator_origin, &definitions, &dominators, &mut report);
        }
        validate_terminator(function, block.id, &block.name, &block.terminator, &block.terminator_origin, &definitions, &mut report);
    }
    report.sort();
    report
}

#[allow(clippy::too_many_arguments)]
fn insert_definition(report: &mut ValidationReport, definitions: &mut BTreeMap<ValueId, Definition>, function: &Function, value: ValueId, definition: Definition, block: Option<&str>, origin: Option<&Origin>) {
    if let Some(previous) = definitions.insert(value, definition) {
        let mut diagnostic = Diagnostic::error(DiagnosticCode::DuplicateDefinition, format!("value {} has multiple definitions", value)).in_function(&function.name).with_related(previous.span);
        if let Some(block) = block { diagnostic = diagnostic.in_block(block); }
        if let Some(origin) = origin { diagnostic = diagnostic.at_origin(origin); }
        report.push(diagnostic);
    }
}

fn validate_phis(function: &Function, cfg: &ControlFlowGraph, definitions: &BTreeMap<ValueId, Definition>, dominators: &DominatorTree, report: &mut ValidationReport) {
    for block in &function.blocks {
        let expected = cfg.predecessors(block.id).iter().copied().collect::<BTreeSet<_>>();
        for phi in &block.phis {
            let actual = phi.incoming.iter().map(|incoming| incoming.predecessor).collect::<BTreeSet<_>>();
            if actual.len() != phi.incoming.len() {
                report.push(Diagnostic::error(DiagnosticCode::PhiDuplicatePredecessor, format!("phi {} repeats a predecessor", phi.result)).in_function(&function.name).in_block(&block.name).at_origin(&phi.origin));
            }
            if actual != expected {
                report.push(Diagnostic::error(DiagnosticCode::PhiPredecessorMismatch, format!("phi {} inputs {:?} do not match CFG predecessors {:?}", phi.result, actual, expected)).in_function(&function.name).in_block(&block.name).at_origin(&phi.origin));
            }
            for incoming in &phi.incoming {
                let Some(definition) = definitions.get(&incoming.value) else {
                    report.push(Diagnostic::error(DiagnosticCode::UndefinedValue, format!("phi {} uses undefined {}", phi.result, incoming.value)).in_function(&function.name).in_block(&block.name).at_origin(&incoming.origin));
                    continue;
                };
                if definition.ty != phi.ty {
                    report.push(Diagnostic::error(DiagnosticCode::PhiTypeMismatch, format!("phi {} is {} but incoming {} is {}", phi.result, phi.ty, incoming.value, definition.ty)).in_function(&function.name).in_block(&block.name).at_origin(&incoming.origin));
                }
                if let Some(def_block) = definition.block {
                    if !dominators.dominates(def_block, incoming.predecessor) {
                        report.push(Diagnostic::error(DiagnosticCode::NonDominatingDefinition, format!("{} does not dominate phi edge {} -> {}", incoming.value, incoming.predecessor, block.id)).in_function(&function.name).in_block(&block.name).at_origin(&incoming.origin));
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_instruction(function: &Function, block: BlockId, block_name: &str, order: usize, instruction: &crate::ir::Instruction, definitions: &BTreeMap<ValueId, Definition>, dominators: &DominatorTree, options: &VerificationOptions, report: &mut ValidationReport) {
    for operand in instruction.opcode.operands() {
        validate_use(function, block, block_name, order, operand, &instruction.origin, definitions, dominators, report);
    }
    let expected = instruction.opcode.result_type();
    if instruction.ty != expected && !(matches!(instruction.opcode, Opcode::Call { .. }) && instruction.ty != Type::Unit) {
        report.push(Diagnostic::error(DiagnosticCode::ResultTypeMismatch, format!("instruction result is {} but opcode produces {}", instruction.ty, expected)).in_function(&function.name).in_block(block_name).at_origin(&instruction.origin));
    }
    if expected == Type::Unit && instruction.result.is_some() {
        report.push(Diagnostic::error(DiagnosticCode::UnitResultBound, "unit instruction cannot bind a value").in_function(&function.name).in_block(block_name).at_origin(&instruction.origin));
    }
    if options.require_all_results && expected != Type::Unit && instruction.result.is_none() {
        report.push(Diagnostic::error(DiagnosticCode::MissingResult, "value-producing instruction has no result").in_function(&function.name).in_block(block_name).at_origin(&instruction.origin));
    }
    match &instruction.opcode {
        Opcode::Binary { op, lhs, rhs } => {
            require_type(function, block_name, *lhs, Type::I64, &instruction.origin, definitions, report);
            require_type(function, block_name, *rhs, Type::I64, &instruction.origin, definitions, report);
            if instruction.ty != op.result_type() { report.push(Diagnostic::error(DiagnosticCode::ResultTypeMismatch, format!("{} produces {}", op, op.result_type())).in_function(&function.name).in_block(block_name).at_origin(&instruction.origin)); }
        }
        Opcode::Select { condition, when_true, when_false } => {
            require_type(function, block_name, *condition, Type::I1, &instruction.origin, definitions, report);
            let left = definitions.get(when_true).map(|definition| definition.ty);
            let right = definitions.get(when_false).map(|definition| definition.ty);
            if left != right || left != Some(instruction.ty) { report.push(Diagnostic::error(DiagnosticCode::OperandTypeMismatch, "select alternatives must match its result type").in_function(&function.name).in_block(block_name).at_origin(&instruction.origin)); }
        }
        Opcode::Alloc { cells } if *cells == 0 => report.push(Diagnostic::error(DiagnosticCode::InvalidAllocation, "allocation must contain at least one cell").in_function(&function.name).in_block(block_name).at_origin(&instruction.origin)),
        Opcode::Load { address, .. } => require_type(function, block_name, *address, Type::Ptr, &instruction.origin, definitions, report),
        Opcode::Store { address, value, .. } => { require_type(function, block_name, *address, Type::Ptr, &instruction.origin, definitions, report); require_type(function, block_name, *value, Type::I64, &instruction.origin, definitions, report); }
        Opcode::Assert { condition, .. } => require_type(function, block_name, *condition, Type::I1, &instruction.origin, definitions, report),
        Opcode::Call { effect, .. } if options.require_explicit_effects && *effect == Effect::Pure && instruction.opcode.can_trap() => {
            report.push(Diagnostic::warning(DiagnosticCode::InconsistentCall, "a pure call is still modeled as trapping; DCE will retain it").in_function(&function.name).in_block(block_name).at_origin(&instruction.origin));
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_use(function: &Function, block: BlockId, block_name: &str, order: usize, value: ValueId, origin: &Origin, definitions: &BTreeMap<ValueId, Definition>, dominators: &DominatorTree, report: &mut ValidationReport) {
    let Some(definition) = definitions.get(&value) else {
        report.push(Diagnostic::error(DiagnosticCode::UndefinedValue, format!("use of undefined {}", value)).in_function(&function.name).in_block(block_name).at_origin(origin));
        return;
    };
    if let Some(def_block) = definition.block {
        if def_block == block && definition.order >= order {
            report.push(Diagnostic::error(DiagnosticCode::UseBeforeDefinition, format!("{} is used before its definition", value)).in_function(&function.name).in_block(block_name).at_origin(origin));
        } else if def_block != block && !dominators.dominates(def_block, block) {
            report.push(Diagnostic::error(DiagnosticCode::NonDominatingDefinition, format!("definition of {} in {} does not dominate {}", value, def_block, block)).in_function(&function.name).in_block(block_name).at_origin(origin));
        }
    }
}

fn validate_terminator(function: &Function, _block: BlockId, block_name: &str, terminator: &Terminator, terminator_origin: &Origin, definitions: &BTreeMap<ValueId, Definition>, report: &mut ValidationReport) {
    match terminator {
        Terminator::Branch { condition, .. } => require_type(function, block_name, *condition, Type::I1, terminator_origin, definitions, report),
        Terminator::Return(value) => {
            let actual = value.and_then(|value| definitions.get(&value).map(|definition| definition.ty)).unwrap_or(Type::Unit);
            if actual != function.return_type { report.push(Diagnostic::error(DiagnosticCode::ReturnTypeMismatch, format!("function returns {} but terminator returns {}", function.return_type, actual)).in_function(&function.name).in_block(block_name).at_origin(terminator_origin)); }
        }
        _ => {}
    }
}

fn require_type(function: &Function, block_name: &str, value: ValueId, expected: Type, origin: &Origin, definitions: &BTreeMap<ValueId, Definition>, report: &mut ValidationReport) {
    if let Some(definition) = definitions.get(&value) {
        if definition.ty != expected { report.push(Diagnostic::error(DiagnosticCode::OperandTypeMismatch, format!("{} has type {}, expected {}", value, definition.ty, expected)).in_function(&function.name).in_block(block_name).at_origin(origin)); }
    }
}
