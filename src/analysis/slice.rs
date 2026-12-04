use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::ir::{BlockId, Function, ValueId};

use super::{ControlDependence, ControlFlowGraph, PostDominatorTree};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SliceReason {
    Criterion,
    DataDependency(ValueId),
    ControlDependency(BlockId),
    EffectOrder,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SliceMember {
    pub block: BlockId,
    pub instruction: Option<usize>,
    pub value: Option<ValueId>,
    pub reason: SliceReason,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProgramSlice {
    pub members: BTreeSet<SliceMember>,
    pub values: BTreeSet<ValueId>,
    pub blocks: BTreeSet<BlockId>,
}

/// Computes a conservative backward slice for a value.  Control dependencies
/// and earlier effects in selected blocks are included so the result can be
/// used for diagnostics without suggesting unsafe dead-code removal.
pub fn backward_slice(function: &Function, criterion: ValueId) -> ProgramSlice {
    let cfg = ControlFlowGraph::new(function);
    let postdominators = PostDominatorTree::compute(&cfg);
    let controls = ControlDependence::compute(&cfg, &postdominators);
    let mut definitions = BTreeMap::<ValueId, (BlockId, Option<usize>, Vec<ValueId>)>::new();
    for parameter in &function.parameters {
        definitions.insert(parameter.value, (function.entry, None, Vec::new()));
    }
    for block in &function.blocks {
        for phi in &block.phis {
            definitions.insert(
                phi.result,
                (
                    block.id,
                    None,
                    phi.incoming.iter().map(|incoming| incoming.value).collect(),
                ),
            );
        }
        for (index, instruction) in block.instructions.iter().enumerate() {
            if let Some(result) = instruction.result {
                definitions.insert(
                    result,
                    (block.id, Some(index), instruction.opcode.operands()),
                );
            }
        }
    }

    let mut slice = ProgramSlice::default();
    let mut queue = VecDeque::from([(criterion, SliceReason::Criterion)]);
    while let Some((value, reason)) = queue.pop_front() {
        if !slice.values.insert(value) {
            continue;
        }
        let Some((block, instruction, operands)) = definitions.get(&value) else {
            continue;
        };
        slice.blocks.insert(*block);
        slice.members.insert(SliceMember {
            block: *block,
            instruction: *instruction,
            value: Some(value),
            reason,
        });
        for operand in operands {
            queue.push_back((*operand, SliceReason::DataDependency(value)));
        }
        for controller in controls.controllers(*block) {
            slice.blocks.insert(*controller);
            slice.members.insert(SliceMember {
                block: *controller,
                instruction: None,
                value: None,
                reason: SliceReason::ControlDependency(*block),
            });
            if let Some(controller_block) = function.block(*controller) {
                for operand in controller_block.terminator.operands() {
                    queue.push_back((operand, SliceReason::ControlDependency(*block)));
                }
            }
        }
    }

    for block in &function.blocks {
        if !slice.blocks.contains(&block.id) {
            continue;
        }
        let last_selected = slice
            .members
            .iter()
            .filter(|member| member.block == block.id)
            .filter_map(|member| member.instruction)
            .max()
            .unwrap_or(block.instructions.len());
        for (index, instruction) in block.instructions.iter().enumerate() {
            if index <= last_selected && instruction.opcode.effect().may_observe() {
                slice.members.insert(SliceMember {
                    block: block.id,
                    instruction: Some(index),
                    value: instruction.result,
                    reason: SliceReason::EffectOrder,
                });
                if let Some(result) = instruction.result {
                    slice.values.insert(result);
                }
            }
        }
    }
    slice
}

/// Executable slice generation re-exported at the `analysis::slice` path so
/// callers can use either `reflowir::analysis::slice_function` or
/// `reflowir::analysis::slice::slice_function`.
pub use super::slice_gen::{
    build_executable_slice, generate_executable_slice, generate_slice,
    generate_slice_with_options, generate_sliced_program, slice_for_value, slice_function,
    slice_function_spec, slice_function_with_options, slice_program, slice_program_spec,
    slice_to_function, slice_to_program, GeneratedSlice, SliceCriterion, SliceError,
    SliceOptions, SliceReport, SliceTarget, SinkBehavior, SLICE_SINK_TRAP_CODE,
    SLICE_UNREACHABLE_TRAP_CODE,
};

