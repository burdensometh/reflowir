use std::collections::BTreeMap;

use crate::ir::{BinaryOp, BlockId, Opcode, Terminator, ValueId};

use super::transaction::{run_legacy, RewriteTransaction, TxPass};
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
        function: &mut crate::ir::Function,
        context: &mut PassContext,
    ) -> Result<bool, PassError> {
        run_legacy(self, function, context)
    }
}

impl TxPass for LocalConstantFolding {
    fn name(&self) -> &'static str {
        "local-constant-folding"
    }

    fn run_tx(&self, tx: &mut RewriteTransaction<'_>) -> Result<bool, PassError> {
        let mut folded = 0usize;
        let mut branches = 0usize;
        let block_ids: Vec<BlockId> = tx.function().blocks.iter().map(|block| block.id).collect();
        for block_id in block_ids {
            let mut constants = BTreeMap::<ValueId, i64>::new();
            let instruction_count = tx.function().block(block_id).unwrap().instructions.len();
            for index in 0..instruction_count {
                // Snapshot the opcode/result before applying a journaled edit;
                // the local `constants` map carries the same forward state the
                // in-place legacy pass maintained.
                let opcode = tx.function().block(block_id).unwrap().instructions[index]
                    .opcode
                    .clone();
                let result = tx.function().block(block_id).unwrap().instructions[index].result;
                let replacement = match &opcode {
                    Opcode::Const(value) => {
                        if let Some(result) = result {
                            constants.insert(result, *value);
                        }
                        None
                    }
                    Opcode::Copy(value) => constants.get(value).copied(),
                    Opcode::Binary { op, lhs, rhs } => {
                        match (constants.get(lhs).copied(), constants.get(rhs).copied()) {
                            (Some(left), Some(right)) => fold_binary(op, left, right),
                            _ => None,
                        }
                    }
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
                if let (Some(result), Some(value)) = (result, replacement) {
                    tx.replace_opcode(block_id, index, Opcode::Const(value));
                    constants.insert(result, value);
                    folded += 1;
                }
            }
            let terminator = tx.function().block(block_id).unwrap().terminator.clone();
            if let Terminator::Branch {
                condition,
                then_block,
                else_block,
            } = terminator
            {
                match constants.get(&condition) {
                    Some(0) => {
                        tx.set_terminator(block_id, Terminator::Jump(else_block));
                        branches += 1;
                    }
                    Some(1) => {
                        tx.set_terminator(block_id, Terminator::Jump(then_block));
                        branches += 1;
                    }
                    _ => {}
                }
            }
        }
        if folded + branches > 0 {
            tx.increment("local_constants_folded", folded as u64);
            tx.increment("local_branches_folded", branches as u64);
            tx.record_here(
                TxPass::name(self),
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
