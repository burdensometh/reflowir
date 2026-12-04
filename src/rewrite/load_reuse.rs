use std::collections::BTreeMap;

use crate::analysis::{AvailableLoads, ControlFlowGraph, DominatorTree};
use crate::ir::{rewrite_operands, BlockId, Function, Opcode, ValueId};

use super::{Pass, PassContext, PassError};

/// Merges duplicate non-volatile loads of the same memory cell.
///
/// The pass consults [`AvailableLoads`], a forward must-analysis.  A load
/// result is reused only when the analysis proves that the same cell was read
/// earlier and that no intervening write, call, or volatile access could have
/// changed it.  A write proven disjoint from the cell preserves the result;
/// a write whose address is unknown clears it.
///
/// Volatile loads are never merged or removed, and neither are loads whose
/// address is malformed.  Reusing the value of an earlier load cannot change
/// trapping behavior: a load that the earlier one already executed trapped at
/// the same cell would have stopped execution, so a surviving redundant load
/// of that cell is guaranteed not to trap at a different point.
///
/// Reuse is restricted to a definition that dominates the redundant load.
/// Across a merge point the analysis keeps only values available on *every*
/// reachable incoming edge, so a merged definition dominates the load and the
/// operand rewrite stays legal.  When the two branches produce different SSA
/// values the intersection is empty and no reuse happens, even if the two
/// loads would read the same cell.
#[derive(Clone, Copy, Debug, Default)]
pub struct RedundantLoadElimination;

impl Pass for RedundantLoadElimination {
    fn name(&self) -> &'static str {
        "redundant-load-elimination"
    }

    fn run(&self, function: &mut Function, context: &mut PassContext) -> Result<bool, PassError> {
        let cfg = ControlFlowGraph::new(function);
        let dominators = DominatorTree::compute(&cfg);
        let analysis = AvailableLoads::compute(function);
        let definition_block = value_definitions(function);
        let mut replacements = BTreeMap::<ValueId, ValueId>::new();
        for block in &function.blocks {
            for (index, instruction) in block.instructions.iter().enumerate() {
                let Opcode::Load { address, volatile: false } = &instruction.opcode else {
                    continue;
                };
                let Some(result) = instruction.result else { continue };
                let Some(leader) = analysis.reusable_value(block.id, index, *address) else { continue };
                if leader == result {
                    continue;
                }
                let Some(leader_block) = definition_block.get(&leader).copied() else { continue };
                if !dominators.dominates(leader_block, block.id) {
                    continue;
                }
                replacements.insert(result, leader);
            }
        }
        if replacements.is_empty() {
            return Ok(false);
        }
        rewrite_operands(function, &replacements);
        for block in &mut function.blocks {
            block.instructions.retain(|instruction| {
                instruction
                    .result
                    .map(|result| !replacements.contains_key(&result))
                    .unwrap_or(true)
            });
        }
        context.increment("loads_reused", replacements.len() as u64);
        context.record(
            &function.name,
            self.name(),
            format!("reused {} redundant loads", replacements.len()),
        );
        Ok(true)
    }
}

fn value_definitions(function: &Function) -> BTreeMap<ValueId, BlockId> {
    let mut definitions = BTreeMap::new();
    for parameter in &function.parameters {
        definitions.insert(parameter.value, function.entry);
    }
    for block in &function.blocks {
        for value in block.defined_values() {
            definitions.insert(value, block.id);
        }
    }
    definitions
}
