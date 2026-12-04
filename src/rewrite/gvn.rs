use std::collections::BTreeMap;

use crate::analysis::{DominatorTree, ValueNumbering};
use crate::ir::{BlockId, ValueId};

use super::transaction::{run_legacy, RewriteTransaction, TxPass};
use super::{Pass, PassContext, PassError};

#[derive(Clone, Copy, Debug, Default)]
pub struct GlobalValueNumbering;

impl Pass for GlobalValueNumbering {
    fn name(&self) -> &'static str {
        "global-value-numbering"
    }

    fn run(
        &self,
        function: &mut crate::ir::Function,
        context: &mut PassContext,
    ) -> Result<bool, PassError> {
        run_legacy(self, function, context)
    }
}

impl TxPass for GlobalValueNumbering {
    fn name(&self) -> &'static str {
        "global-value-numbering"
    }

    fn run_tx(&self, tx: &mut RewriteTransaction<'_>) -> Result<bool, PassError> {
        let cfg = crate::analysis::ControlFlowGraph::new(tx.function());
        let dominators = DominatorTree::compute(&cfg);
        let numbering = ValueNumbering::compute(tx.function());
        let mut definition_block = BTreeMap::<ValueId, BlockId>::new();
        for block in tx.function().blocks.iter() {
            for value in block.defined_values() {
                definition_block.insert(value, block.id);
            }
        }
        let mut leader_for_number = BTreeMap::<u32, ValueId>::new();
        let mut replacements = BTreeMap::<ValueId, ValueId>::new();
        for block in tx.function().blocks.iter() {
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
        tx.rewrite_operands(&replacements);
        let block_ids: Vec<BlockId> = tx.function().blocks.iter().map(|block| block.id).collect();
        for block_id in block_ids {
            tx.retain_instructions(block_id, |instruction, _| {
                instruction
                    .result
                    .map(|value| !replacements.contains_key(&value))
                    .unwrap_or(true)
            });
        }
        tx.increment("gvn_replacements", replacements.len() as u64);
        tx.record_here(
            TxPass::name(self),
            format!("reused {} dominating expressions", replacements.len()),
        );
        Ok(true)
    }
}
