use std::collections::BTreeMap;

use crate::analysis::{DominatorTree, ValueNumbering};
use crate::ir::{rewrite_operands, Function, ValueId};

use super::{Pass, PassContext, PassError};

#[derive(Clone, Copy, Debug, Default)]
pub struct GlobalValueNumbering;

impl Pass for GlobalValueNumbering {
    fn name(&self) -> &'static str {
        "global-value-numbering"
    }
    fn run(&self, function: &mut Function, context: &mut PassContext) -> Result<bool, PassError> {
        let cfg = crate::analysis::ControlFlowGraph::new(function);
        let dominators = DominatorTree::compute(&cfg);
        let numbering = ValueNumbering::compute(function);
        let mut definition_block = BTreeMap::<ValueId, crate::ir::BlockId>::new();
        for block in &function.blocks {
            for value in block.defined_values() {
                definition_block.insert(value, block.id);
            }
        }
        let mut leader_for_number = BTreeMap::<u32, ValueId>::new();
        let mut replacements = BTreeMap::<ValueId, ValueId>::new();
        for block in &function.blocks {
            for instruction in &block.instructions {
                let Some(value) = instruction.result else {
                    continue;
                };
                if instruction.opcode.effect().may_observe() || instruction.opcode.can_trap() {
                    continue;
                }
                let Some(number) = numbering.value_number(value) else {
                    continue;
                };
                if let Some(leader) = leader_for_number.get(&number).copied() {
                    let legal = definition_block
                        .get(&leader)
                        .map(|leader_block| dominators.dominates(*leader_block, block.id))
                        .unwrap_or(true);
                    if legal {
                        replacements.insert(value, leader);
                        continue;
                    }
                }
                leader_for_number.insert(number, value);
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
                    .map(|value| !replacements.contains_key(&value))
                    .unwrap_or(true)
            });
        }
        context.increment("gvn_replacements", replacements.len() as u64);
        context.record(
            &function.name,
            self.name(),
            format!("reused {} dominating expressions", replacements.len()),
        );
        Ok(true)
    }
}
