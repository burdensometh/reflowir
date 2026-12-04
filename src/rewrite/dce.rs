use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::ir::{collect_uses, Function, Opcode, ValueId};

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
    fn run(&self, function: &mut Function, context: &mut PassContext) -> Result<bool, PassError> {
        let uses = collect_uses(function);
        let mut definitions = BTreeMap::<ValueId, (usize, usize)>::new();
        for (block_index, block) in function.blocks.iter().enumerate() {
            for (instruction_index, instruction) in block.instructions.iter().enumerate() {
                if let Some(result) = instruction.result {
                    definitions.insert(result, (block_index, instruction_index));
                }
            }
        }
        let mut live_values = BTreeSet::<ValueId>::new();
        let mut live_instructions = BTreeSet::<(usize, usize)>::new();
        let mut queue = VecDeque::<ValueId>::new();
        for value in uses.keys() {
            queue.push_back(*value);
        }
        for (block_index, block) in function.blocks.iter().enumerate() {
            for (instruction_index, instruction) in block.instructions.iter().enumerate() {
                let root = instruction.opcode.effect().may_write()
                    || (self.preserve_reads
                        && instruction.opcode.effect() == crate::ir::Effect::Read)
                    || (self.preserve_traps && instruction.opcode.can_trap())
                    || matches!(instruction.opcode, Opcode::Print(_) | Opcode::Assert { .. });
                if root {
                    live_instructions.insert((block_index, instruction_index));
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
            if let Some(location) = definitions.get(&value).copied() {
                if live_instructions.insert(location) {
                    queue.extend(
                        function.blocks[location.0].instructions[location.1]
                            .opcode
                            .operands(),
                    );
                }
            }
        }
        let mut removed = 0usize;
        for (block_index, block) in function.blocks.iter_mut().enumerate() {
            let mut index = 0usize;
            block.instructions.retain(|_| {
                let keep = live_instructions.contains(&(block_index, index));
                index += 1;
                if !keep {
                    removed += 1;
                }
                keep
            });
            block.phis.retain(|phi| {
                let keep = live_values.contains(&phi.result);
                if !keep {
                    removed += 1;
                }
                keep
            });
        }
        if removed > 0 {
            context.increment("dead_values_removed", removed as u64);
            context.record(
                &function.name,
                self.name(),
                format!("removed {removed} dead definitions"),
            );
        }
        Ok(removed > 0)
    }
}
