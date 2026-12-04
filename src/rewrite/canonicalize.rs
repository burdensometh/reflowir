use std::collections::BTreeMap;

use crate::ir::{BinaryOp, BlockId, Opcode, ValueId};

use super::transaction::{run_legacy, RewriteTransaction, TxPass};
use super::{Pass, PassContext, PassError};

#[derive(Clone, Copy, Debug, Default)]
pub struct Canonicalize;

impl Pass for Canonicalize {
    fn name(&self) -> &'static str {
        "canonicalize"
    }

    fn run(
        &self,
        function: &mut crate::ir::Function,
        context: &mut PassContext,
    ) -> Result<bool, PassError> {
        // Compatibility bridge: the canonicalization logic lives in the
        // transaction-native [`TxPass`] implementation below.
        run_legacy(self, function, context)
    }
}

impl TxPass for Canonicalize {
    fn name(&self) -> &'static str {
        "canonicalize"
    }

    fn run_tx(&self, tx: &mut RewriteTransaction<'_>) -> Result<bool, PassError> {
        let mut changed = false;
        let mut replacements = BTreeMap::<ValueId, ValueId>::new();
        let constants = tx
            .function()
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

        // Planning phase: collect every rewrite decision against the
        // pre-pass IR.  The match arm order (commutativity swap first) is
        // preserved exactly from the legacy implementation.
        let mut swaps = Vec::<(BlockId, usize)>::new();
        for block in tx.function().blocks.iter() {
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
            for (index, instruction) in block.instructions.iter().enumerate() {
                match &instruction.opcode {
                    Opcode::Binary { op, lhs, rhs } if op.is_commutative() && lhs > rhs => {
                        swaps.push((block.id, index));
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
                        when_true,
                        when_false,
                        ..
                    } if when_true == when_false => {
                        if let Some(result) = instruction.result {
                            replacements.insert(result, *when_true);
                        }
                    }
                    _ => {}
                }
            }
        }

        // Application phase: every mutation is journaled on the transaction.
        for (block_id, index) in swaps {
            if tx.swap_binary_operands(block_id, index) {
                changed = true;
            }
        }

        if !replacements.is_empty() {
            tx.rewrite_operands(&replacements);
            let block_ids: Vec<BlockId> =
                tx.function().blocks.iter().map(|block| block.id).collect();
            for block_id in block_ids {
                tx.retain_phis(block_id, |phi| !replacements.contains_key(&phi.result));
                tx.retain_instructions(block_id, |instruction, _| {
                    instruction
                        .result
                        .map(|result| !replacements.contains_key(&result))
                        .unwrap_or(true)
                });
            }
            changed = true;
            tx.increment("canonicalized_values", replacements.len() as u64);
            tx.record_here(
                TxPass::name(self),
                format!("replaced {} identity values", replacements.len()),
            );
        }
        Ok(changed)
    }
}
