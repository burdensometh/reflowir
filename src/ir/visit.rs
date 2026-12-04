use std::collections::BTreeMap;

use super::{BlockId, Function, Opcode, Terminator, ValueId};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum UseSite {
    Phi {
        block: BlockId,
        phi: usize,
        incoming: usize,
    },
    Instruction {
        block: BlockId,
        instruction: usize,
        operand: usize,
    },
    Terminator {
        block: BlockId,
        operand: usize,
    },
}

pub type ValueUses = BTreeMap<ValueId, Vec<UseSite>>;

impl UseSite {
    /// Read the value currently referenced at this exact site.
    ///
    /// Returns `None` when any structural index is stale (unknown block,
    /// phi/incoming/instruction/operand index out of range).
    pub fn read(&self, function: &Function) -> Option<ValueId> {
        match self {
            Self::Phi { block, phi, incoming } => function
                .block(*block)?
                .phis
                .get(*phi)?
                .incoming
                .get(*incoming)
                .map(|edge| edge.value),
            Self::Instruction { block, instruction, operand } => function
                .block(*block)?
                .instructions
                .get(*instruction)?
                .opcode
                .operands()
                .get(*operand)
                .copied(),
            Self::Terminator { block, operand } => function
                .block(*block)?
                .terminator
                .operands()
                .get(*operand)
                .copied(),
        }
    }
}

pub fn collect_uses(function: &Function) -> ValueUses {
    let mut uses = BTreeMap::<ValueId, Vec<UseSite>>::new();
    for block in &function.blocks {
        for (phi_index, phi) in block.phis.iter().enumerate() {
            for (incoming_index, incoming) in phi.incoming.iter().enumerate() {
                uses.entry(incoming.value).or_default().push(UseSite::Phi {
                    block: block.id,
                    phi: phi_index,
                    incoming: incoming_index,
                });
            }
        }
        for (instruction_index, instruction) in block.instructions.iter().enumerate() {
            for (operand_index, operand) in instruction.opcode.operands().iter().enumerate() {
                uses.entry(*operand)
                    .or_default()
                    .push(UseSite::Instruction {
                        block: block.id,
                        instruction: instruction_index,
                        operand: operand_index,
                    });
            }
        }
        for (operand_index, operand) in block.terminator.operands().iter().enumerate() {
            uses.entry(*operand)
                .or_default()
                .push(UseSite::Terminator {
                    block: block.id,
                    operand: operand_index,
                });
        }
    }
    uses
}

pub fn rewrite_operands(function: &mut Function, replacements: &BTreeMap<ValueId, ValueId>) {
    let resolve = |mut value: ValueId| {
        let mut steps = 0usize;
        while let Some(next) = replacements.get(&value) {
            if *next == value || steps > replacements.len() {
                break;
            }
            value = *next;
            steps += 1;
        }
        value
    };

    for block in &mut function.blocks {
        for phi in &mut block.phis {
            for incoming in &mut phi.incoming {
                incoming.value = resolve(incoming.value);
            }
        }
        for instruction in &mut block.instructions {
            match &mut instruction.opcode {
                Opcode::Const(_) | Opcode::Alloc { .. } => {}
                Opcode::Binary { lhs, rhs, .. } => {
                    *lhs = resolve(*lhs);
                    *rhs = resolve(*rhs);
                }
                Opcode::Copy(value) | Opcode::Print(value) => *value = resolve(*value),
                Opcode::Select {
                    condition,
                    when_true,
                    when_false,
                } => {
                    *condition = resolve(*condition);
                    *when_true = resolve(*when_true);
                    *when_false = resolve(*when_false);
                }
                Opcode::Load { address, .. } => *address = resolve(*address),
                Opcode::Store { address, value, .. } => {
                    *address = resolve(*address);
                    *value = resolve(*value);
                }
                Opcode::Call { arguments, .. } => {
                    for argument in arguments {
                        *argument = resolve(*argument);
                    }
                }
                Opcode::Assert { condition, .. } => *condition = resolve(*condition),
            }
        }
        match &mut block.terminator {
            Terminator::Branch { condition, .. } => *condition = resolve(*condition),
            Terminator::Return(Some(value)) => *value = resolve(*value),
            _ => {}
        }
    }
}

