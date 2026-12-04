use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::ir::{BlockId, Function};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlFlowGraph {
    pub entry: BlockId,
    successors: BTreeMap<BlockId, Vec<BlockId>>,
    predecessors: BTreeMap<BlockId, Vec<BlockId>>,
}

impl ControlFlowGraph {
    pub fn new(function: &Function) -> Self {
        let mut successors = BTreeMap::new();
        let mut predecessors = function
            .blocks
            .iter()
            .map(|block| (block.id, Vec::new()))
            .collect::<BTreeMap<_, _>>();
        for block in &function.blocks {
            let next = block.successors();
            for successor in &next {
                predecessors.entry(*successor).or_default().push(block.id);
            }
            successors.insert(block.id, next);
        }
        for values in predecessors.values_mut() {
            values.sort();
            values.dedup();
        }
        Self {
            entry: function.entry,
            successors,
            predecessors,
        }
    }

    pub fn successors(&self, block: BlockId) -> &[BlockId] {
        self.successors
            .get(&block)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn predecessors(&self, block: BlockId) -> &[BlockId] {
        self.predecessors
            .get(&block)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn blocks(&self) -> impl Iterator<Item = BlockId> + '_ {
        self.successors.keys().copied()
    }

    pub fn edge_count(&self) -> usize {
        self.successors.values().map(Vec::len).sum()
    }

    pub fn exits(&self) -> Vec<BlockId> {
        self.successors
            .iter()
            .filter_map(|(block, next)| next.is_empty().then_some(*block))
            .collect()
    }

    pub fn has_edge(&self, from: BlockId, to: BlockId) -> bool {
        self.successors(from).contains(&to)
    }
}

pub fn reachable_blocks(cfg: &ControlFlowGraph) -> BTreeSet<BlockId> {
    let mut result = BTreeSet::new();
    let mut queue = VecDeque::from([cfg.entry]);
    while let Some(block) = queue.pop_front() {
        if !result.insert(block) {
            continue;
        }
        queue.extend(cfg.successors(block).iter().copied());
    }
    result
}

pub fn reverse_postorder(cfg: &ControlFlowGraph) -> Vec<BlockId> {
    fn visit(
        cfg: &ControlFlowGraph,
        block: BlockId,
        seen: &mut BTreeSet<BlockId>,
        order: &mut Vec<BlockId>,
    ) {
        if !seen.insert(block) {
            return;
        }
        for successor in cfg.successors(block) {
            visit(cfg, *successor, seen, order);
        }
        order.push(block);
    }
    let mut seen = BTreeSet::new();
    let mut order = Vec::new();
    visit(cfg, cfg.entry, &mut seen, &mut order);
    order.reverse();
    order
}

pub fn strongly_connected_components(cfg: &ControlFlowGraph) -> Vec<Vec<BlockId>> {
    struct Tarjan<'a> {
        cfg: &'a ControlFlowGraph,
        index: usize,
        indices: BTreeMap<BlockId, usize>,
        lowlink: BTreeMap<BlockId, usize>,
        stack: Vec<BlockId>,
        on_stack: BTreeSet<BlockId>,
        components: Vec<Vec<BlockId>>,
    }
    impl Tarjan<'_> {
        fn visit(&mut self, block: BlockId) {
            let index = self.index;
            self.index += 1;
            self.indices.insert(block, index);
            self.lowlink.insert(block, index);
            self.stack.push(block);
            self.on_stack.insert(block);
            for successor in self.cfg.successors(block) {
                if !self.indices.contains_key(successor) {
                    self.visit(*successor);
                    let low = self.lowlink[&block].min(self.lowlink[successor]);
                    self.lowlink.insert(block, low);
                } else if self.on_stack.contains(successor) {
                    let low = self.lowlink[&block].min(self.indices[successor]);
                    self.lowlink.insert(block, low);
                }
            }
            if self.lowlink[&block] == self.indices[&block] {
                let mut component = Vec::new();
                loop {
                    let item = self.stack.pop().expect("tarjan stack");
                    self.on_stack.remove(&item);
                    component.push(item);
                    if item == block {
                        break;
                    }
                }
                component.sort();
                self.components.push(component);
            }
        }
    }
    let mut state = Tarjan {
        cfg,
        index: 0,
        indices: BTreeMap::new(),
        lowlink: BTreeMap::new(),
        stack: Vec::new(),
        on_stack: BTreeSet::new(),
        components: Vec::new(),
    };
    for block in cfg.blocks() {
        if !state.indices.contains_key(&block) {
            state.visit(block);
        }
    }
    state.components.sort_by_key(|component| component[0]);
    state.components
}
