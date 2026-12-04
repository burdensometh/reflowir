use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::ir::{collect_uses, Function, Opcode, ValueId};

use super::{Pass, PassContext, PassError};

#[derive(Clone, Copy, Debug)]
pub struct DeadCodeElimination { pub preserve_traps: bool, pub preserve_reads: bool }
impl Default for DeadCodeElimination { fn default() -> Self { Self { preserve_traps: true, preserve_reads: false } } }

impl Pass for DeadCodeElimination {
    fn name(&self) -> &'static str { "dead-code-elimination" }
    fn run(&self, function: &mut Function, context: &mut PassContext) -> Result<bool, PassError> {
        let uses = collect_uses(function);
        let mut definitions = BTreeMap::<ValueId, (usize, usize)>::new();
        for (block_index, block) in function.blocks.iter().enumerate() {
            for (instruction_index, instruction) in block.instructions.iter().enumerate() {
                if let Some(result) = instruction.result { definitions.insert(result, (block_index, instruction_index)); }
            }
        }
        let mut live_values = BTreeSet::<ValueId>::new();
        let mut live_instructions = BTreeSet::<(usize, usize)>::new();
        let mut queue = VecDeque::<ValueId>::new();
        for value in uses.keys() { queue.push_back(*value); }
        for (block_index, block) in function.blocks.iter().enumerate() {
            for (instruction_index, instruction) in block.instructions.iter().enumerate() {
                let root = instruction.opcode.effect().may_write()
                    || (self.preserve_reads && instruction.opcode.effect() == crate::ir::Effect::Read)
                    || (self.preserve_traps && instruction.opcode.can_trap())
                    || matches!(instruction.opcode, Opcode::Print(_) | Opcode::Assert { .. });
                if root {
                    live_instructions.insert((block_index, instruction_index));
                    queue.extend(instruction.opcode.operands());
                }
            }
            queue.extend(block.terminator.operands());
            for phi in &block.phis { for incoming in &phi.incoming { queue.push_back(incoming.value); } }
        }
        while let Some(value) = queue.pop_front() {
            if !live_values.insert(value) { continue; }
            if let Some(location) = definitions.get(&value).copied() {
                if live_instructions.insert(location) {
                    queue.extend(function.blocks[location.0].instructions[location.1].opcode.operands());
                }
            }
        }
        let mut removed = 0usize;
        let mut removed_from = Vec::new();
        for (block_index, block) in function.blocks.iter_mut().enumerate() {
            let mut index = 0usize;
            block.instructions.retain(|instruction| {
                let keep = live_instructions.contains(&(block_index, index));
                index += 1;
                if !keep {
                    removed += 1;
                    if !instruction.origin.primary.is_unknown() { removed_from.push(instruction.origin.primary); }
                }
                keep
            });
            block.phis.retain(|phi| {
                let keep = live_values.contains(&phi.result);
                if !keep {
                    removed += 1;
                    if !phi.origin.primary.is_unknown() { removed_from.push(phi.origin.primary); }
                }
                keep
            });
        }
        if removed > 0 {
            context.increment("dead_values_removed", removed as u64);
            // Deleting a node must not erase its source: the change record
            // names every original site the pass removed.
            let mut summary = format!("removed {removed} dead definitions");
            if !removed_from.is_empty() {
                let sites = removed_from.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
                summary.push_str(&format!(" (from {sites})"));
            }
            context.record(&function.name, self.name(), summary);
        }
        Ok(removed > 0)
    }
}

