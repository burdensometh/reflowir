use std::collections::BTreeMap;

use crate::ir::{rewrite_operands, BinaryOp, Function, Opcode, ValueId};

use super::{Pass, PassContext, PassError};

#[derive(Clone, Copy, Debug, Default)]
pub struct Canonicalize;

impl Pass for Canonicalize {
    fn name(&self) -> &'static str {
        "canonicalize"
    }
    fn run(&self, function: &mut Function, context: &mut PassContext) -> Result<bool, PassError> {
        let mut changed = false;
        let mut replacements = BTreeMap::<ValueId, ValueId>::new();
        let constants = function
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .filter_map(
                |instruction| match (instruction.result, &instruction.opcode) {
                    (Some(result), Opcode::Const(value)) => Some((result, *value)),
                    _ => None,
                },
            )
            .collect::<BTreeMap<_, _>>();
        for block in &mut function.blocks {
            for phi in &block.phis {
                let values = phi
                    .incoming
                    .iter()
                    .map(|incoming| incoming.value)
                    .collect::<std::collections::BTreeSet<_>>();
                if values.len() == 1 {
                    replacements.insert(phi.result, *values.iter().next().unwrap());
                }
            }
            for instruction in &mut block.instructions {
                match &mut instruction.opcode {
                    Opcode::Binary { op, lhs, rhs } if op.is_commutative() && *lhs > *rhs => {
                        std::mem::swap(lhs, rhs);
                        changed = true;
                    }
                    Opcode::Binary {
                        op: BinaryOp::Add,
                        lhs,
                        rhs,
                    }
                    | Opcode::Binary {
                        op: BinaryOp::Or,
                        lhs,
                        rhs,
                    }
                    | Opcode::Binary {
                        op: BinaryOp::Xor,
                        lhs,
                        rhs,
                    } => {
                        if constants.get(rhs) == Some(&0) {
                            if let Some(result) = instruction.result {
                                replacements.insert(result, *lhs);
                            }
                        }
                    }
                    Opcode::Binary {
                        op: BinaryOp::Mul,
                        lhs,
                        rhs,
                    } => {
                        if constants.get(rhs) == Some(&1) {
                            if let Some(result) = instruction.result {
                                replacements.insert(result, *lhs);
                            }
                        }
                    }
                    Opcode::Copy(source) => {
                        if let Some(result) = instruction.result {
                            replacements.insert(result, *source);
                        }
                    }
                    Opcode::Select {
                        condition: _,
                        when_true,
                        when_false,
                    } if when_true == when_false => {
                        if let Some(result) = instruction.result {
                            replacements.insert(result, *when_true);
                        }
                    }
                    _ => {}
                }
            }
        }
        if !replacements.is_empty() {
            rewrite_operands(function, &replacements);
            for block in &mut function.blocks {
                block
                    .phis
                    .retain(|phi| !replacements.contains_key(&phi.result));
                block.instructions.retain(|instruction| {
                    instruction
                        .result
                        .map(|result| !replacements.contains_key(&result))
                        .unwrap_or(true)
                });
            }
            changed = true;
            context.increment("canonicalized_values", replacements.len() as u64);
            context.record(
                &function.name,
                self.name(),
                format!("replaced {} identity values", replacements.len()),
            );
        }
        Ok(changed)
    }
}
