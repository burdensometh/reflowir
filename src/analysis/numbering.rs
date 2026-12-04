use std::collections::BTreeMap;

use crate::ir::{BinaryOp, Function, Opcode, ValueId};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ExpressionKey {
    Constant(i64),
    Binary(BinaryOp, u32, u32),
    Select(u32, u32, u32),
    Copy(u32),
    Load { address: u32, memory_epoch: u64 },
    Opaque(ValueId),
}

#[derive(Clone, Debug, Default)]
pub struct ValueNumbering {
    numbers: BTreeMap<ValueId, u32>,
    leaders: BTreeMap<u32, ValueId>,
    keys: BTreeMap<ExpressionKey, u32>,
    next: u32,
}

impl ValueNumbering {
    pub fn compute(function: &Function) -> Self {
        let mut result = Self::default();
        for parameter in &function.parameters {
            result.assign_opaque(parameter.value);
        }
        let mut epoch = 0u64;
        for block in &function.blocks {
            for phi in &block.phis {
                result.assign_opaque(phi.result);
            }
            for instruction in &block.instructions {
                let key = match &instruction.opcode {
                    Opcode::Const(value) => ExpressionKey::Constant(*value),
                    Opcode::Binary { op, lhs, rhs } => {
                        let mut left = result.number(*lhs);
                        let mut right = result.number(*rhs);
                        if op.is_commutative() && left > right {
                            std::mem::swap(&mut left, &mut right);
                        }
                        ExpressionKey::Binary(op.clone(), left, right)
                    }
                    Opcode::Select {
                        condition,
                        when_true,
                        when_false,
                    } => ExpressionKey::Select(
                        result.number(*condition),
                        result.number(*when_true),
                        result.number(*when_false),
                    ),
                    Opcode::Copy(value) => ExpressionKey::Copy(result.number(*value)),
                    Opcode::Load {
                        address,
                        volatile: false,
                    } => ExpressionKey::Load {
                        address: result.number(*address),
                        memory_epoch: epoch,
                    },
                    _ => instruction
                        .result
                        .map(ExpressionKey::Opaque)
                        .unwrap_or(ExpressionKey::Opaque(ValueId(u32::MAX))),
                };
                if instruction.opcode.effect().may_write() {
                    epoch = epoch.saturating_add(1);
                }
                if let Some(value) = instruction.result {
                    result.assign_key(value, key);
                }
            }
        }
        result
    }

    pub fn number(&mut self, value: ValueId) -> u32 {
        if let Some(number) = self.numbers.get(&value) {
            *number
        } else {
            self.assign_opaque(value);
            self.numbers[&value]
        }
    }

    pub fn value_number(&self, value: ValueId) -> Option<u32> {
        self.numbers.get(&value).copied()
    }
    pub fn leader(&self, number: u32) -> Option<ValueId> {
        self.leaders.get(&number).copied()
    }
    pub fn equivalent(&self, left: ValueId, right: ValueId) -> bool {
        self.value_number(left).is_some() && self.value_number(left) == self.value_number(right)
    }

    fn assign_opaque(&mut self, value: ValueId) {
        let key = ExpressionKey::Opaque(value);
        self.assign_key(value, key);
    }
    fn assign_key(&mut self, value: ValueId, key: ExpressionKey) {
        let number = if let Some(number) = self.keys.get(&key) {
            *number
        } else {
            let number = self.next;
            self.next += 1;
            self.keys.insert(key, number);
            number
        };
        self.numbers.insert(value, number);
        self.leaders.entry(number).or_insert(value);
    }
}
