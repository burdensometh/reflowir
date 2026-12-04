use std::collections::{BTreeMap, BTreeSet};

use crate::ir::BlockId;

use super::ControlFlowGraph;

/// A deterministic post-dominator tree with support for multiple real exits.
/// Internally, `None` denotes the synthetic common exit.  The synthetic node
/// is never exposed as a `BlockId`, so callers cannot accidentally persist it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PostDominatorTree {
    exits: BTreeSet<BlockId>,
    immediate: BTreeMap<BlockId, Option<BlockId>>,
    sets: BTreeMap<BlockId, BTreeSet<BlockId>>,
}

impl PostDominatorTree {
    pub fn compute(cfg: &ControlFlowGraph) -> Self {
        let blocks = cfg.blocks().collect::<BTreeSet<_>>();
        let exits = cfg.exits().into_iter().collect::<BTreeSet<_>>();
        let mut sets = BTreeMap::<BlockId, BTreeSet<BlockId>>::new();
        for block in &blocks {
            if exits.contains(block) {
                sets.insert(*block, BTreeSet::from([*block]));
            } else {
                sets.insert(*block, blocks.clone());
            }
        }

        let mut changed = true;
        while changed {
            changed = false;
            for block in &blocks {
                if exits.contains(block) {
                    continue;
                }
                let successors = cfg.successors(*block);
                let mut next = if let Some(first) = successors.first() {
                    sets[first].clone()
                } else {
                    BTreeSet::new()
                };
                for successor in successors.iter().skip(1) {
                    next = next.intersection(&sets[successor]).copied().collect();
                }
                next.insert(*block);
                if next != sets[block] {
                    sets.insert(*block, next);
                    changed = true;
                }
            }
        }

        let mut immediate = BTreeMap::new();
        for block in &blocks {
            let strict = sets[block]
                .iter()
                .copied()
                .filter(|candidate| candidate != block)
                .collect::<Vec<_>>();
            let parent = strict.iter().copied().find(|candidate| {
                strict
                    .iter()
                    .all(|other| candidate == other || !sets[other].contains(candidate))
            });
            immediate.insert(*block, parent);
        }
        Self {
            exits,
            immediate,
            sets,
        }
    }

    pub fn exits(&self) -> &BTreeSet<BlockId> {
        &self.exits
    }

    pub fn immediate_postdominator(&self, block: BlockId) -> Option<BlockId> {
        self.immediate.get(&block).copied().flatten()
    }

    pub fn postdominates(&self, postdominator: BlockId, block: BlockId) -> bool {
        self.sets
            .get(&block)
            .map(|set| set.contains(&postdominator))
            .unwrap_or(false)
    }

    pub fn set(&self, block: BlockId) -> Option<&BTreeSet<BlockId>> {
        self.sets.get(&block)
    }

    pub fn nearest_common_postdominator(&self, left: BlockId, right: BlockId) -> Option<BlockId> {
        let shared = self.set(left)?.intersection(self.set(right)?).copied();
        shared.min_by_key(|candidate| {
            self.set(*candidate)
                .map(BTreeSet::len)
                .unwrap_or(usize::MAX)
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ControlDependence {
    controllers: BTreeMap<BlockId, BTreeSet<BlockId>>,
    dependents: BTreeMap<BlockId, BTreeSet<BlockId>>,
}

impl ControlDependence {
    pub fn compute(cfg: &ControlFlowGraph, postdominators: &PostDominatorTree) -> Self {
        let mut result = Self::default();
        for controller in cfg.blocks() {
            let stop = postdominators.immediate_postdominator(controller);
            for successor in cfg.successors(controller) {
                let mut runner = Some(*successor);
                let mut seen = BTreeSet::new();
                while let Some(block) = runner {
                    if Some(block) == stop || !seen.insert(block) {
                        break;
                    }
                    result
                        .controllers
                        .entry(block)
                        .or_default()
                        .insert(controller);
                    result
                        .dependents
                        .entry(controller)
                        .or_default()
                        .insert(block);
                    runner = postdominators.immediate_postdominator(block);
                }
            }
        }
        result
    }

    pub fn controllers(&self, block: BlockId) -> &BTreeSet<BlockId> {
        static EMPTY: std::sync::OnceLock<BTreeSet<BlockId>> = std::sync::OnceLock::new();
        self.controllers
            .get(&block)
            .unwrap_or_else(|| EMPTY.get_or_init(BTreeSet::new))
    }

    pub fn dependents(&self, block: BlockId) -> &BTreeSet<BlockId> {
        static EMPTY: std::sync::OnceLock<BTreeSet<BlockId>> = std::sync::OnceLock::new();
        self.dependents
            .get(&block)
            .unwrap_or_else(|| EMPTY.get_or_init(BTreeSet::new))
    }
}
