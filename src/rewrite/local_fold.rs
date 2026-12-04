use std::collections::BTreeMap;

use crate::ir::{fold_integer_constant, Function, Opcode, Terminator, ValueId};

use super::{Pass, PassContext, PassError};

/// Folds expressions whose operands are constants in the same block.  This is
/// intentionally local and does not claim sparse conditional propagation.
///
/// Folding uses the *function's own* integer rule (see
/// [`crate::ir::IntegerRule`]) via the shared arithmetic core, so a
/// wrapping function folds `i64::MAX + 1` to `i64::MIN` while a strict
/// function leaves the overflowing instruction untouched (the interpreter then
/// raises `ArithmeticOverflow`).  Folding never crosses functions, so a
/// constant folded under one contract can never be reused by another.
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
        // The contract is fixed for this function and never mutated by the
        // pass; reading it once makes the mode used for every fold explicit.
        let rule = function.integer_rule;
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
                        (Some(left), Some(right)) => fold_integer_constant(rule, op, left, right),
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
                then_block,
                else_block,
            } = block.terminator.clone()
            {
                match constants.get(&condition) {
                    Some(0) => {
                        block.terminator = Terminator::Jump(else_block);
                        branches += 1;
                    }
                    Some(1) => {
                        block.terminator = Terminator::Jump(then_block);
                        branches += 1;
                    }
                    _ => {}
                }
            }
        }
        if folded + branches > 0 {
            context.increment("local_constants_folded", folded as u64);
            context.increment("local_branches_folded", branches as u64);
            context.record(
                &function.name,
                self.name(),
                format!(
                    "folded {folded} values and {branches} branches under {} rule",
                    rule
                ),
            );
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

