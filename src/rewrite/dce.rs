use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::ir::{collect_uses, BlockId, Effect, Opcode, ValueId};

use super::transaction::{run_legacy, RewriteTransaction, TxPass};
use super::{Pass, PassContext, PassError};

#[derive(Clone, Copy, Debug)]
pub struct DeadCodeElimination {
    pub preserve_traps: bool,
    pub preserve_reads: bool,
}

impl Default for DeadCodeElimination {
    fn default() -> Self {
        Self {
            preserve_traps: true,
            preserve_reads: false,
        }
    }
}

impl Pass for DeadCodeElimination {
    fn name(&self) -> &'static str {
        "dead-code-elimination"
    }

    fn run(
        &self,
        function: &mut crate::ir::Function,
        context: &mut PassContext,
    ) -> Result<bool, PassError> {
        run_legacy(self, function, context)
    }
}

impl TxPass for DeadCodeElimination {
    fn name(&self) -> &'static str {
        "dead-code-elimination"
    }

    fn run_tx(&self, tx: &mut RewriteTransaction<'_>) -> Result<bool, PassError> {
        let uses = collect_uses(tx.function());
        let mut definitions = BTreeMap::<ValueId, (BlockId, usize)>::new();
        for block in tx.function().blocks.iter() {
            for (instruction_index, instruction) in block.instructions.iter().enumerate() {
                if let Some(result) = instruction.result {
                    definitions.insert(result, (block.id, instruction_index));
                }
            }
        }
        let mut live_values = BTreeSet::<ValueId>::new();
        let mut live_instructions = BTreeSet::<(BlockId, usize)>::new();
        let mut queue = VecDeque::<ValueId>::new();
        for value in uses.keys() {
            queue.push_back(*value);
        }
        for block in tx.function().blocks.iter() {
            for (instruction_index, instruction) in block.instructions.iter().enumerate() {
                let root = instruction.opcode.effect().may_write()
                    || (self.preserve_reads && instruction.opcode.effect() == Effect::Read)
                    || (self.preserve_traps && instruction.opcode.can_trap())
                    || matches!(instruction.opcode, Opcode::Print(_) | Opcode::Assert { .. });
                if root {
                    live_instructions.insert((block.id, instruction_index));
                    queue.extend(instruction.opcode.operands());
                }
            }
            queue.extend(block.terminator.operands());
            for phi in &block.phis {
                for incoming in &phi.incoming {
                    queue.push_back(incoming.value);
                }
            }
        }
        while let Some(value) = queue.pop_front() {
            if !live_values.insert(value) {
                continue;
            }
            if let Some((block_id, location)) = definitions.get(&value).copied() {
                if live_instructions.insert((block_id, location)) {
                    if let Some(block) = tx.function().block(block_id) {
                        if let Some(instruction) = block.instructions.get(location) {
                            queue.extend(instruction.opcode.operands());
                        }
                    }
                }
            }
        }
        let mut removed = 0usize;
        let block_ids: Vec<BlockId> = tx.function().blocks.iter().map(|block| block.id).collect();
        for block_id in block_ids {
            removed += tx.retain_instructions(block_id, |_instruction, index| {
                live_instructions.contains(&(block_id, index))
            });
            removed += tx.retain_phis(block_id, |phi| live_values.contains(&phi.result));
        }
        if removed > 0 {
            tx.increment("dead_values_removed", removed as u64);
            tx.record_here(
                TxPass::name(self),
                format!("removed {removed} dead definitions"),
            );
        }
        Ok(removed > 0)
    }
}
