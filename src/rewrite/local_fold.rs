use std::collections::BTreeMap;

use crate::ir::{BinaryOp, Function, Opcode, Terminator, ValueId};

use super::{Pass, PassContext, PassError};

/// Folds expressions whose operands are constants in the same block.  This is
/// intentionally local and does not claim sparse conditional propagation.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalConstantFolding;

impl Pass for LocalConstantFolding {
    fn name(&self) -> &'static str {
        "local-constant-folding"
    }

    fn run(
        &self,
        function: &mut Function,
        context: &mut PassContext,
    ) -> Result<bool, PassError> {
        let mut folded = 0usize;
        let mut branches = 0usize;
        for block in &mut function.blocks {
            let mut constants = BTreeMap::<ValueId, i64>::new();
            for instruction in &mut block.instructions {
                let replacement = match &instruction.opcode {
                    Opcode::Const(value) => {
                        if let Some(result) = instruction.result {
                            constants.insert(result, *value);
                        }
                        None
                    }
                    Opcode::Copy(value) => constants.get(value).copied(),
                    Opcode::Binary { op, lhs, rhs } => match (
                        constants.get(lhs).copied(),
                        constants.get(rhs).copied(),
                    ) {
                        (Some(left), Some(right)) => fold_binary(op, left, right),
                        _ => None,
                    },
                    Opcode::Select {
                        condition,
                        when_true,
                        when_false,
                    } => match constants.get(condition).copied() {
                        Some(0) => constants.get(when_false).copied(),
                        Some(1) => constants.get(when_true).copied(),
                        _ => None,
                    },
                    _ => None,
                };
                if let (Some(result), Some(value)) = (instruction.result, replacement) {
                    instruction.opcode = Opcode::Const(value);
                    constants.insert(result, value);
                    folded += 1;
                }
            }
            if let Terminator::Branch {
                condition,
                then_edge,
                else_edge,
            } = &block.terminator
            {
                let folded_edge = match constants.get(condition) {
                    // The surviving jump keeps the taken edge's origin and
                    // absorbs the deleted edge's, so diagnostics anchored on
                    // the new edge still name both original targets.
                    Some(0) => {
                        let mut edge = else_edge.clone();
                        edge.origin.absorb(&then_edge.origin);
                        Some(edge)
                    }
                    Some(1) => {
                        let mut edge = then_edge.clone();
                        edge.origin.absorb(&else_edge.origin);
                        Some(edge)
                    }
                    _ => None,
                };
                if let Some(edge) = folded_edge {
                    block.terminator = Terminator::Jump(edge);
                    branches += 1;
                }
            }
        }
        if folded + branches > 0 {
            context.increment("local_constants_folded", folded as u64);
            context.increment("local_branches_folded", branches as u64);
            context.record(
                &function.name,
                self.name(),
                format!("folded {folded} values and {branches} branches"),
            );
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

fn fold_binary(op: &BinaryOp, left: i64, right: i64) -> Option<i64> {
    let boolean = |value: bool| if value { 1 } else { 0 };
    match op {
        BinaryOp::Add => left.checked_add(right),
        BinaryOp::Sub => left.checked_sub(right),
        BinaryOp::Mul => left.checked_mul(right),
        BinaryOp::Div => left.checked_div(right),
        BinaryOp::Rem => left.checked_rem(right),
        BinaryOp::Eq => Some(boolean(left == right)),
        BinaryOp::Ne => Some(boolean(left != right)),
        BinaryOp::Lt => Some(boolean(left < right)),
        BinaryOp::Le => Some(boolean(left <= right)),
        BinaryOp::Gt => Some(boolean(left > right)),
        BinaryOp::Ge => Some(boolean(left >= right)),
        BinaryOp::And => Some(left & right),
        BinaryOp::Or => Some(left | right),
        BinaryOp::Xor => Some(left ^ right),
        BinaryOp::Shl if (0..64).contains(&right) => left.checked_shl(right as u32),
        BinaryOp::Shr if (0..64).contains(&right) => left.checked_shr(right as u32),
        BinaryOp::Shl | BinaryOp::Shr => None,
    }
}

