use std::collections::{BTreeMap, BTreeSet};

use crate::ir::{BlockId, Effect, Function, Opcode, ValueId};

use super::{AliasAnalysis, AliasClass};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MemoryAccessKind {
    Allocate,
    Read,
    Write,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct MemoryAccess {
    pub block: BlockId,
    pub instruction: usize,
    pub kind: MemoryAccessKind,
    pub address: Option<ValueId>,
    pub volatile: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EffectSummary {
    pub combined: Option<Effect>,
    pub accesses: Vec<MemoryAccess>,
    pub calls: BTreeSet<String>,
    pub prints: usize,
    pub assertions: usize,
    pub may_trap: bool,
}

impl EffectSummary {
    pub fn observe(&mut self, effect: Effect) {
        self.combined = Some(
            self.combined
                .map(|current| current.join(effect))
                .unwrap_or(effect),
        );
    }

    pub fn is_pure(&self) -> bool {
        self.combined.unwrap_or(Effect::Pure) == Effect::Pure && !self.may_trap
    }

    pub fn has_external_effect(&self) -> bool {
        matches!(self.combined, Some(Effect::Write | Effect::Io | Effect::Control))
            || self.prints > 0
            || self.assertions > 0
    }

    pub fn reads_memory(&self) -> bool {
        self.accesses
            .iter()
            .any(|access| access.kind == MemoryAccessKind::Read)
    }

    pub fn writes_memory(&self) -> bool {
        self.accesses
            .iter()
            .any(|access| access.kind == MemoryAccessKind::Write)
    }
}

#[derive(Clone, Debug, Default)]
pub struct FunctionEffects {
    pub summary: EffectSummary,
    pub by_block: BTreeMap<BlockId, EffectSummary>,
    aliases: AliasAnalysis,
}

impl FunctionEffects {
    pub fn compute(function: &Function) -> Self {
        let aliases = AliasAnalysis::compute(function);
        let mut summary = EffectSummary::default();
        let mut by_block = BTreeMap::new();
        for block in &function.blocks {
            let mut local = EffectSummary::default();
            for (index, instruction) in block.instructions.iter().enumerate() {
                local.observe(instruction.opcode.effect());
                local.may_trap |= instruction.opcode.can_trap();
                match &instruction.opcode {
                    Opcode::Alloc { .. } => local.accesses.push(MemoryAccess {
                        block: block.id,
                        instruction: index,
                        kind: MemoryAccessKind::Allocate,
                        address: instruction.result,
                        volatile: false,
                    }),
                    Opcode::Load { address, volatile } => {
                        local.accesses.push(MemoryAccess {
                            block: block.id,
                            instruction: index,
                            kind: MemoryAccessKind::Read,
                            address: Some(*address),
                            volatile: *volatile,
                        });
                    }
                    Opcode::Store {
                        address,
                        volatile,
                        ..
                    } => local.accesses.push(MemoryAccess {
                        block: block.id,
                        instruction: index,
                        kind: MemoryAccessKind::Write,
                        address: Some(*address),
                        volatile: *volatile,
                    }),
                    Opcode::Call { function, .. } => {
                        local.calls.insert(function.clone());
                    }
                    Opcode::Print(_) => local.prints += 1,
                    Opcode::Assert { .. } => local.assertions += 1,
                    _ => {}
                }
            }
            merge(&mut summary, &local);
            by_block.insert(block.id, local);
        }
        Self {
            summary,
            by_block,
            aliases,
        }
    }

    pub fn block(&self, block: BlockId) -> Option<&EffectSummary> {
        self.by_block.get(&block)
    }

    pub fn accesses_may_conflict(&self, left: &MemoryAccess, right: &MemoryAccess) -> bool {
        if left.kind == MemoryAccessKind::Allocate || right.kind == MemoryAccessKind::Allocate {
            return false;
        }
        if left.kind == MemoryAccessKind::Read && right.kind == MemoryAccessKind::Read {
            return left.volatile || right.volatile;
        }
        if left.volatile || right.volatile {
            return true;
        }
        match (left.address, right.address) {
            (Some(left), Some(right)) => {
                self.aliases.classify(left, right) != AliasClass::NoAlias
            }
            _ => true,
        }
    }

    pub fn conflicting_pairs(&self) -> Vec<(&MemoryAccess, &MemoryAccess)> {
        let accesses = self
            .by_block
            .values()
            .flat_map(|summary| &summary.accesses)
            .collect::<Vec<_>>();
        let mut result = Vec::new();
        for left in 0..accesses.len() {
            for right in left + 1..accesses.len() {
                if self.accesses_may_conflict(accesses[left], accesses[right]) {
                    result.push((accesses[left], accesses[right]));
                }
            }
        }
        result
    }

    pub fn reorder_is_effect_safe(
        &self,
        first: &MemoryAccess,
        second: &MemoryAccess,
    ) -> bool {
        !self.accesses_may_conflict(first, second)
    }
}

fn merge(target: &mut EffectSummary, source: &EffectSummary) {
    if let Some(effect) = source.combined {
        target.observe(effect);
    }
    target.accesses.extend(source.accesses.iter().cloned());
    target.calls.extend(source.calls.iter().cloned());
    target.prints += source.prints;
    target.assertions += source.assertions;
    target.may_trap |= source.may_trap;
}

