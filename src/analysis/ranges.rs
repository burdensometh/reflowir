use std::collections::BTreeMap;

use crate::ir::{BinaryOp, Function, Opcode, ValueId};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interval {
    pub minimum: i64,
    pub maximum: i64,
}

impl Interval {
    pub const TOP: Self = Self {
        minimum: i64::MIN,
        maximum: i64::MAX,
    };

    pub fn singleton(value: i64) -> Self {
        Self {
            minimum: value,
            maximum: value,
        }
    }

    pub fn new(minimum: i64, maximum: i64) -> Option<Self> {
        (minimum <= maximum).then_some(Self { minimum, maximum })
    }

    pub fn contains(self, value: i64) -> bool {
        self.minimum <= value && value <= self.maximum
    }

    pub fn is_singleton(self) -> bool {
        self.minimum == self.maximum
    }

    pub fn join(self, other: Self) -> Self {
        Self {
            minimum: self.minimum.min(other.minimum),
            maximum: self.maximum.max(other.maximum),
        }
    }

    pub fn intersect(self, other: Self) -> Option<Self> {
        Self::new(
            self.minimum.max(other.minimum),
            self.maximum.min(other.maximum),
        )
    }

    pub fn add(self, other: Self) -> Self {
        match (
            self.minimum.checked_add(other.minimum),
            self.maximum.checked_add(other.maximum),
        ) {
            (Some(minimum), Some(maximum)) => Self { minimum, maximum },
            _ => Self::TOP,
        }
    }

    pub fn sub(self, other: Self) -> Self {
        match (
            self.minimum.checked_sub(other.maximum),
            self.maximum.checked_sub(other.minimum),
        ) {
            (Some(minimum), Some(maximum)) => Self { minimum, maximum },
            _ => Self::TOP,
        }
    }

    pub fn mul(self, other: Self) -> Self {
        let products = [
            self.minimum.checked_mul(other.minimum),
            self.minimum.checked_mul(other.maximum),
            self.maximum.checked_mul(other.minimum),
            self.maximum.checked_mul(other.maximum),
        ];
        if products.iter().any(Option::is_none) {
            return Self::TOP;
        }
        let mut values = products.into_iter().flatten();
        let first = values.next().unwrap();
        values.fold(Self::singleton(first), |interval, value| Self {
            minimum: interval.minimum.min(value),
            maximum: interval.maximum.max(value),
        })
    }

    pub fn excludes_zero(self) -> bool {
        self.maximum < 0 || self.minimum > 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RangeFact {
    pub interval: Interval,
    pub may_overflow: bool,
    pub may_trap: bool,
}

impl RangeFact {
    pub const UNKNOWN: Self = Self {
        interval: Interval::TOP,
        may_overflow: true,
        may_trap: true,
    };

    pub fn exact(value: i64) -> Self {
        Self {
            interval: Interval::singleton(value),
            may_overflow: false,
            may_trap: false,
        }
    }

    pub fn join(self, other: Self) -> Self {
        Self {
            interval: self.interval.join(other.interval),
            may_overflow: self.may_overflow || other.may_overflow,
            may_trap: self.may_trap || other.may_trap,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct RangeAnalysis {
    facts: BTreeMap<ValueId, RangeFact>,
}

impl RangeAnalysis {
    pub fn compute(function: &Function, parameters: &BTreeMap<ValueId, Interval>) -> Self {
        let mut facts = parameters
            .iter()
            .map(|(value, interval)| {
                (
                    *value,
                    RangeFact {
                        interval: *interval,
                        may_overflow: false,
                        may_trap: false,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();
        let max_rounds = function.blocks.len().saturating_mul(4).max(1);
        for _ in 0..max_rounds {
            let mut changed = false;
            for block in &function.blocks {
                for phi in &block.phis {
                    let merged = phi
                        .incoming
                        .iter()
                        .map(|incoming| {
                            facts
                                .get(&incoming.value)
                                .copied()
                                .unwrap_or(RangeFact::UNKNOWN)
                        })
                        .reduce(RangeFact::join)
                        .unwrap_or(RangeFact::UNKNOWN);
                    changed |= update(&mut facts, phi.result, merged);
                }
                for instruction in &block.instructions {
                    let Some(result) = instruction.result else {
                        continue;
                    };
                    let fact = evaluate(&instruction.opcode, &facts);
                    changed |= update(&mut facts, result, fact);
                }
            }
            if !changed {
                break;
            }
        }
        Self { facts }
    }

    pub fn fact(&self, value: ValueId) -> RangeFact {
        self.facts
            .get(&value)
            .copied()
            .unwrap_or(RangeFact::UNKNOWN)
    }

    pub fn proves_nonzero(&self, value: ValueId) -> bool {
        self.fact(value).interval.excludes_zero()
    }

    pub fn proves_boolean(&self, value: ValueId) -> bool {
        let interval = self.fact(value).interval;
        interval.minimum >= 0 && interval.maximum <= 1
    }
}

fn update(facts: &mut BTreeMap<ValueId, RangeFact>, value: ValueId, next: RangeFact) -> bool {
    let merged = facts
        .get(&value)
        .copied()
        .map(|current| current.join(next))
        .unwrap_or(next);
    if facts.get(&value) == Some(&merged) {
        false
    } else {
        facts.insert(value, merged);
        true
    }
}

fn evaluate(opcode: &Opcode, facts: &BTreeMap<ValueId, RangeFact>) -> RangeFact {
    let fact = |value: &ValueId| facts.get(value).copied().unwrap_or(RangeFact::UNKNOWN);
    match opcode {
        Opcode::Const(value) => RangeFact::exact(*value),
        Opcode::Copy(value) => fact(value),
        Opcode::Binary { op, lhs, rhs } => {
            let left = fact(lhs);
            let right = fact(rhs);
            match op {
                BinaryOp::Add => arithmetic(left, right, left.interval.add(right.interval), false),
                BinaryOp::Sub => arithmetic(left, right, left.interval.sub(right.interval), false),
                BinaryOp::Mul => arithmetic(left, right, left.interval.mul(right.interval), false),
                BinaryOp::Div | BinaryOp::Rem => RangeFact {
                    interval: Interval::TOP,
                    may_overflow: true,
                    may_trap: !right.interval.excludes_zero() || left.may_trap || right.may_trap,
                },
                BinaryOp::Eq
                | BinaryOp::Ne
                | BinaryOp::Lt
                | BinaryOp::Le
                | BinaryOp::Gt
                | BinaryOp::Ge => RangeFact {
                    interval: Interval {
                        minimum: 0,
                        maximum: 1,
                    },
                    may_overflow: false,
                    may_trap: left.may_trap || right.may_trap,
                },
                BinaryOp::And | BinaryOp::Or | BinaryOp::Xor | BinaryOp::Shl | BinaryOp::Shr => {
                    RangeFact::UNKNOWN
                }
            }
        }
        Opcode::Select {
            when_true,
            when_false,
            ..
        } => fact(when_true).join(fact(when_false)),
        Opcode::Alloc { .. } => RangeFact {
            interval: Interval {
                minimum: 1,
                maximum: i64::MAX,
            },
            may_overflow: false,
            may_trap: true,
        },
        _ => RangeFact::UNKNOWN,
    }
}

fn arithmetic(left: RangeFact, right: RangeFact, interval: Interval, trap: bool) -> RangeFact {
    RangeFact {
        interval,
        may_overflow: interval == Interval::TOP,
        may_trap: trap || left.may_trap || right.may_trap,
    }
}
