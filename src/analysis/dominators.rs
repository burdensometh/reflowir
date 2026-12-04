use std::collections::{BTreeMap, BTreeSet};

use crate::ir::BlockId;

use super::{reachable_blocks, reverse_postorder, ControlFlowGraph};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DominatorTree {
    entry: BlockId,
    immediate: BTreeMap<BlockId, Option<BlockId>>,
    children: BTreeMap<BlockId, Vec<BlockId>>,
    preorder: BTreeMap<BlockId, (usize, usize)>,
}

impl DominatorTree {
    pub fn compute(cfg: &ControlFlowGraph) -> Self {
        let reachable = reachable_blocks(cfg);
        let rpo = reverse_postorder(cfg);
        let rank = rpo
            .iter()
            .enumerate()
            .map(|(index, block)| (*block, index))
            .collect::<BTreeMap<_, _>>();
        let mut immediate = reachable
            .iter()
            .map(|block| (*block, None))
            .collect::<BTreeMap<_, _>>();
        immediate.insert(cfg.entry, Some(cfg.entry));
        let mut changed = true;
        while changed {
            changed = false;
            for block in rpo.iter().copied().filter(|block| *block != cfg.entry) {
                let mut predecessors = cfg
                    .predecessors(block)
                    .iter()
                    .copied()
                    .filter(|pred| immediate.get(pred).copied().flatten().is_some());
                let Some(mut candidate) = predecessors.next() else {
                    continue;
                };
                for predecessor in predecessors {
                    candidate = intersect(candidate, predecessor, &immediate, &rank);
                }
                if immediate.get(&block).copied().flatten() != Some(candidate) {
                    immediate.insert(block, Some(candidate));
                    changed = true;
                }
            }
        }
        immediate.insert(cfg.entry, None);
        let mut children = reachable
            .iter()
            .map(|block| (*block, Vec::new()))
            .collect::<BTreeMap<_, _>>();
        for (block, parent) in &immediate {
            if let Some(parent) = parent {
                children.entry(*parent).or_default().push(*block);
            }
        }
        for values in children.values_mut() {
            values.sort();
        }
        let mut preorder = BTreeMap::new();
        let mut clock = 0usize;
        number_tree(cfg.entry, &children, &mut preorder, &mut clock);
        Self {
            entry: cfg.entry,
            immediate,
            children,
            preorder,
        }
    }

    pub fn entry(&self) -> BlockId {
        self.entry
    }

    pub fn immediate_dominator(&self, block: BlockId) -> Option<BlockId> {
        self.immediate.get(&block).copied().flatten()
    }

    pub fn children(&self, block: BlockId) -> &[BlockId] {
        self.children.get(&block).map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn dominates(&self, dominator: BlockId, block: BlockId) -> bool {
        match (self.preorder.get(&dominator), self.preorder.get(&block)) {
            (Some((start_a, end_a)), Some((start_b, end_b))) => {
                start_a <= start_b && end_b <= end_a
            }
            _ => false,
        }
    }

    pub fn strictly_dominates(&self, dominator: BlockId, block: BlockId) -> bool {
        dominator != block && self.dominates(dominator, block)
    }

    pub fn path_to_entry(&self, mut block: BlockId) -> Vec<BlockId> {
        let mut result = vec![block];
        while let Some(parent) = self.immediate_dominator(block) {
            result.push(parent);
            block = parent;
        }
        result
    }

    pub fn frontier(&self, cfg: &ControlFlowGraph) -> BTreeMap<BlockId, BTreeSet<BlockId>> {
        let mut frontier = self
            .immediate
            .keys()
            .map(|block| (*block, BTreeSet::new()))
            .collect::<BTreeMap<_, _>>();
        for block in self.immediate.keys().copied() {
            let predecessors = cfg.predecessors(block);
            if predecessors.len() < 2 {
                continue;
            }
            let stop = self.immediate_dominator(block);
            for predecessor in predecessors {
                let mut runner = Some(*predecessor);
                while runner.is_some() && runner != stop {
                    let current = runner.unwrap();
                    frontier.entry(current).or_default().insert(block);
                    runner = self.immediate_dominator(current);
                }
            }
        }
        frontier
    }
}

fn intersect(
    mut left: BlockId,
    mut right: BlockId,
    immediate: &BTreeMap<BlockId, Option<BlockId>>,
    rank: &BTreeMap<BlockId, usize>,
) -> BlockId {
    while left != right {
        while rank[&left] > rank[&right] {
            left = immediate[&left].expect("reachable idom");
        }
        while rank[&right] > rank[&left] {
            right = immediate[&right].expect("reachable idom");
        }
    }
    left
}

fn number_tree(
    block: BlockId,
    children: &BTreeMap<BlockId, Vec<BlockId>>,
    order: &mut BTreeMap<BlockId, (usize, usize)>,
    clock: &mut usize,
) {
    let start = *clock;
    *clock += 1;
    for child in children.get(&block).into_iter().flatten() {
        number_tree(*child, children, order, clock);
    }
    let end = *clock;
    *clock += 1;
    order.insert(block, (start, end));
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Loop {
    pub header: BlockId,
    pub latches: BTreeSet<BlockId>,
    pub body: BTreeSet<BlockId>,
    pub exits: BTreeSet<(BlockId, BlockId)>,
    pub parent: Option<BlockId>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoopForest {
    pub loops: BTreeMap<BlockId, Loop>,
}

impl LoopForest {
    pub fn compute(cfg: &ControlFlowGraph, dominators: &DominatorTree) -> Self {
        let mut loops = BTreeMap::<BlockId, Loop>::new();
        for from in cfg.blocks() {
            for to in cfg.successors(from) {
                if dominators.dominates(*to, from) {
                    let body = natural_loop(cfg, *to, from);
                    let entry = loops.entry(*to).or_insert_with(|| Loop {
                        header: *to,
                        latches: BTreeSet::new(),
                        body: BTreeSet::new(),
                        exits: BTreeSet::new(),
                        parent: None,
                    });
                    entry.latches.insert(from);
                    entry.body.extend(body);
                }
            }
        }
        for loop_info in loops.values_mut() {
            for block in &loop_info.body {
                for successor in cfg.successors(*block) {
                    if !loop_info.body.contains(successor) {
                        loop_info.exits.insert((*block, *successor));
                    }
                }
            }
        }
        let headers = loops.keys().copied().collect::<Vec<_>>();
        for header in &headers {
            let body = loops[header].body.clone();
            let parent = headers
                .iter()
                .copied()
                .filter(|other| other != header && loops[other].body.is_superset(&body))
                .min_by_key(|other| loops[other].body.len());
            loops.get_mut(header).unwrap().parent = parent;
        }
        Self { loops }
    }
}

fn natural_loop(cfg: &ControlFlowGraph, header: BlockId, latch: BlockId) -> BTreeSet<BlockId> {
    let mut body = BTreeSet::from([header, latch]);
    let mut stack = vec![latch];
    while let Some(block) = stack.pop() {
        for predecessor in cfg.predecessors(block) {
            if body.insert(*predecessor) {
                stack.push(*predecessor);
            }
        }
    }
    body
}
