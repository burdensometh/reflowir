use std::collections::BTreeMap;

use crate::ir::{Function, Opcode, ValueId};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AliasClass {
    NoAlias,
    MayAlias,
    MustAlias,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct MemoryLocation {
    pub base: ValueId,
    pub offset: i64,
    pub cells: u32,
}

#[derive(Clone, Debug, Default)]
pub struct AliasAnalysis {
    locations: BTreeMap<ValueId, MemoryLocation>,
}

impl AliasAnalysis {
    pub fn compute(function: &Function) -> Self {
        let mut locations = BTreeMap::new();
        for block in &function.blocks {
            for instruction in &block.instructions {
                let Some(result) = instruction.result else {
                    continue;
                };
                match &instruction.opcode {
                    Opcode::Alloc { cells } => {
                        locations.insert(
                            result,
                            MemoryLocation {
                                base: result,
                                offset: 0,
                                cells: *cells,
                            },
                        );
                    }
                    Opcode::Copy(source) => {
                        if let Some(location) = locations.get(source).copied() {
                            locations.insert(result, location);
                        }
                    }
                    Opcode::Binary {
                        op: crate::ir::BinaryOp::Add,
                        lhs,
                        rhs,
                    } => {
                        if let (Some(mut location), Some(offset)) =
                            (locations.get(lhs).copied(), constant(function, *rhs))
                        {
                            location.offset = location.offset.saturating_add(offset);
                            locations.insert(result, location);
                        } else if let (Some(mut location), Some(offset)) =
                            (locations.get(rhs).copied(), constant(function, *lhs))
                        {
                            location.offset = location.offset.saturating_add(offset);
                            locations.insert(result, location);
                        }
                    }
                    _ => {}
                }
            }
        }
        Self { locations }
    }

    pub fn location(&self, value: ValueId) -> Option<MemoryLocation> {
        self.locations.get(&value).copied()
    }

    pub fn classify(&self, left: ValueId, right: ValueId) -> AliasClass {
        let (Some(left), Some(right)) = (self.location(left), self.location(right)) else {
            return AliasClass::MayAlias;
        };
        if left.base != right.base {
            return AliasClass::NoAlias;
        }
        if left.offset == right.offset {
            return AliasClass::MustAlias;
        }
        let left_end = left.offset.saturating_add(left.cells as i64);
        let right_end = right.offset.saturating_add(right.cells as i64);
        if left_end <= right.offset || right_end <= left.offset {
            AliasClass::NoAlias
        } else {
            AliasClass::MayAlias
        }
    }
}

fn constant(function: &Function, value: ValueId) -> Option<i64> {
    function
        .blocks
        .iter()
        .flat_map(|block| &block.instructions)
        .find_map(|instruction| {
            if instruction.result == Some(value) {
                match &instruction.opcode {
                    Opcode::Const(value) => Some(*value),
                    _ => None,
                }
            } else {
                None
            }
        })
}
