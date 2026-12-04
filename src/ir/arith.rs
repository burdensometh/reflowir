//! The single source of truth for ReflowIR's integer binary semantics.
//!
//! Both the tree-walking interpreter (`crate::execute::interpreter`) and the
//! constant-folding pass (`crate::rewrite::local_fold`) evaluate integer
//! operations through [`eval_integer_binary`].  Sharing this function means a
//! constant folded under a function's [`IntegerRule`] can never disagree with
//! the value the interpreter would have produced for the same operands, and a
//! fold performed for one contract can never be interpreted under another:
//! every call site passes the *containing function's* rule.
//!
//! Division by zero and out-of-range shift amounts are contract-independent
//! traps and are reported as their own [`IntegerArithmetic`] variants in both
//! [`IntegerRule::Strict`] and [`IntegerRule::Wrap`] modes.

use super::{BinaryOp, IntegerRule};

/// Outcome of evaluating one integer binary operation under a contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntegerArithmetic {
    /// The operation produced this value.
    Value(i64),
    /// Checked arithmetic overflowed under [`IntegerRule::Strict`].
    Overflow,
    /// Division or remainder by zero.
    DivisionByZero,
    /// A shift amount outside the valid `0..=63` range (the offending amount
    /// is preserved for diagnostics).
    InvalidShift(i64),
}

/// Evaluates `op(left, right)` according to `rule`.
///
/// Comparison, boolean, and bitwise operations are unaffected by the integer
/// contract.  Signed right shifts remain arithmetic (sign-preserving), matching
/// Rust's `i64 >>` semantics.
pub fn eval_integer_binary(
    rule: IntegerRule,
    op: &BinaryOp,
    left: i64,
    right: i64,
) -> IntegerArithmetic {
    use IntegerArithmetic::*;
    let boolean = |value: bool| if value { 1 } else { 0 };
    match op {
        BinaryOp::Add => match rule {
            IntegerRule::Strict => left
                .checked_add(right)
                .map(Value)
                .unwrap_or(Overflow),
            IntegerRule::Wrap => Value(left.wrapping_add(right)),
        },
        BinaryOp::Sub => match rule {
            IntegerRule::Strict => left
                .checked_sub(right)
                .map(Value)
                .unwrap_or(Overflow),
            IntegerRule::Wrap => Value(left.wrapping_sub(right)),
        },
        BinaryOp::Mul => match rule {
            IntegerRule::Strict => left
                .checked_mul(right)
                .map(Value)
                .unwrap_or(Overflow),
            IntegerRule::Wrap => Value(left.wrapping_mul(right)),
        },
        BinaryOp::Div => {
            if right == 0 {
                return DivisionByZero;
            }
            match rule {
                IntegerRule::Strict => left
                    .checked_div(right)
                    .map(Value)
                    .unwrap_or(Overflow),
                // `i64::MIN / -1` is the only wrapping division edge;
                // `wrapping_div` yields `i64::MIN` instead of trapping.
                IntegerRule::Wrap => Value(left.wrapping_div(right)),
            }
        }
        BinaryOp::Rem => {
            if right == 0 {
                return DivisionByZero;
            }
            match rule {
                IntegerRule::Strict => left
                    .checked_rem(right)
                    .map(Value)
                    .unwrap_or(Overflow),
                IntegerRule::Wrap => Value(left.wrapping_rem(right)),
            }
        }
        BinaryOp::Eq => Value(boolean(left == right)),
        BinaryOp::Ne => Value(boolean(left != right)),
        BinaryOp::Lt => Value(boolean(left < right)),
        BinaryOp::Le => Value(boolean(left <= right)),
        BinaryOp::Gt => Value(boolean(left > right)),
        BinaryOp::Ge => Value(boolean(left >= right)),
        BinaryOp::And => Value(left & right),
        BinaryOp::Or => Value(left | right),
        BinaryOp::Xor => Value(left ^ right),
        BinaryOp::Shl | BinaryOp::Shr => {
            // Illegal shift amounts are a separate error in every contract.
            if !(0..64).contains(&right) {
                return InvalidShift(right);
            }
            let amount = right as u32;
            match (op, rule) {
                (BinaryOp::Shl, IntegerRule::Strict) => left
                    .checked_shl(amount)
                    .map(Value)
                    .unwrap_or(Overflow),
                (BinaryOp::Shr, IntegerRule::Strict) => left
                    .checked_shr(amount)
                    .map(Value)
                    .unwrap_or(Overflow),
                (BinaryOp::Shl, IntegerRule::Wrap) => Value(left.wrapping_shl(amount)),
                (BinaryOp::Shr, IntegerRule::Wrap) => Value(left.wrapping_shr(amount)),
                // The guard above guarantees the amount is in range, so the
                // strict checked calls always succeed; the match is exhaustive
                // and keeps the two contracts visibly symmetric.
                _ => unreachable!("shift op was matched as Shl or Shr"),
            }
        }
    }
}

/// Convenience for constant folding: returns the folded value only when the
/// contract permits a concrete result.  Trap outcomes (strict overflow,
/// division by zero, illegal shifts) yield `None`, leaving the original
/// instruction in place so the interpreter emits the dedicated error.
pub fn fold_integer_constant(
    rule: IntegerRule,
    op: &BinaryOp,
    left: i64,
    right: i64,
) -> Option<i64> {
    match eval_integer_binary(rule, op, left, right) {
        IntegerArithmetic::Value(value) => Some(value),
        IntegerArithmetic::Overflow
        | IntegerArithmetic::DivisionByZero
        | IntegerArithmetic::InvalidShift(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_and_wrap_agree_without_overflow() {
        for op in [BinaryOp::Add, BinaryOp::Sub, BinaryOp::Mul] {
            let (l, r) = (12i64, -7i64);
            assert_eq!(
                eval_integer_binary(IntegerRule::Strict, &op, l, r),
                eval_integer_binary(IntegerRule::Wrap, &op, l, r)
            );
        }
        assert_eq!(
            eval_integer_binary(IntegerRule::Strict, &BinaryOp::Div, 12, -7),
            IntegerArithmetic::Value(-1)
        );
        assert_eq!(
            eval_integer_binary(IntegerRule::Wrap, &BinaryOp::Rem, 12, -7),
            IntegerArithmetic::Value(5)
        );
    }

    #[test]
    fn wrap_overflows_while_strict_traps() {
        assert_eq!(
            eval_integer_binary(IntegerRule::Wrap, &BinaryOp::Add, i64::MAX, 1),
            IntegerArithmetic::Value(i64::MIN)
        );
        assert_eq!(
            eval_integer_binary(IntegerRule::Strict, &BinaryOp::Add, i64::MAX, 1),
            IntegerArithmetic::Overflow
        );
        assert_eq!(
            eval_integer_binary(IntegerRule::Wrap, &BinaryOp::Sub, i64::MIN, 1),
            IntegerArithmetic::Value(i64::MAX)
        );
        assert_eq!(
            eval_integer_binary(IntegerRule::Wrap, &BinaryOp::Mul, i64::MAX, 2),
            IntegerArithmetic::Value(-2)
        );
        assert_eq!(
            eval_integer_binary(IntegerRule::Wrap, &BinaryOp::Div, i64::MIN, -1),
            IntegerArithmetic::Value(i64::MIN)
        );
        assert_eq!(
            eval_integer_binary(IntegerRule::Strict, &BinaryOp::Div, i64::MIN, -1),
            IntegerArithmetic::Overflow
        );
        assert_eq!(
            eval_integer_binary(IntegerRule::Wrap, &BinaryOp::Rem, i64::MIN, -1),
            IntegerArithmetic::Value(0)
        );
    }

    #[test]
    fn trap_cases_are_contract_independent() {
        for rule in [IntegerRule::Strict, IntegerRule::Wrap] {
            assert_eq!(
                eval_integer_binary(rule, &BinaryOp::Div, 1, 0),
                IntegerArithmetic::DivisionByZero
            );
            assert_eq!(
                eval_integer_binary(rule, &BinaryOp::Rem, 1, 0),
                IntegerArithmetic::DivisionByZero
            );
            assert_eq!(
                eval_integer_binary(rule, &BinaryOp::Shl, 1, 64),
                IntegerArithmetic::InvalidShift(64)
            );
            assert_eq!(
                eval_integer_binary(rule, &BinaryOp::Shr, 1, -1),
                IntegerArithmetic::InvalidShift(-1)
            );
        }
    }

    #[test]
    fn wrapping_shifts_match_rust_semantics() {
        assert_eq!(
            eval_integer_binary(IntegerRule::Wrap, &BinaryOp::Shl, 1, 63),
            IntegerArithmetic::Value(i64::MIN)
        );
        assert_eq!(
            eval_integer_binary(IntegerRule::Wrap, &BinaryOp::Shr, i64::MIN, 63),
            IntegerArithmetic::Value(-1)
        );
    }
}
