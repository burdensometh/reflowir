use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::ir::{BlockId, Function, ValueId};

use super::ControlFlowGraph;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LiveRange {
    pub definition: Option<BlockId>,
    pub live_in: BTreeSet<BlockId>,
    pub live_out: BTreeSet<BlockId>,
    pub edge_uses: BTreeSet<(BlockId, BlockId)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Liveness {
    pub live_in: BTreeMap<BlockId, BTreeSet<ValueId>>,
    pub live_out: BTreeMap<BlockId, BTreeSet<ValueId>>,
    pub iterations: usize,
}

impl Liveness {
    pub fn compute(function: &Function) -> Self {
        let cfg = ControlFlowGraph::new(function);
        let mut defined = BTreeMap::<BlockId, BTreeSet<ValueId>>::new();
        let mut used = BTreeMap::<BlockId, BTreeSet<ValueId>>::new();
        let mut phi_defs = BTreeMap::<BlockId, BTreeSet<ValueId>>::new();
        let mut edge_uses = BTreeMap::<(BlockId, BlockId), BTreeSet<ValueId>>::new();
        for block in &function.blocks {
            let mut defs = BTreeSet::new();
            let mut uses = BTreeSet::new();
            let phis = block
                .phis
                .iter()
                .map(|phi| phi.result)
                .collect::<BTreeSet<_>>();
            defs.extend(&phis);
            for phi in &block.phis {
                for incoming in &phi.incoming {
                    edge_uses
                        .entry((incoming.predecessor, block.id))
                        .or_default()
                        .insert(incoming.value);
                }
            }
            for instruction in &block.instructions {
                for operand in instruction.opcode.operands() {
                    if !defs.contains(&operand) {
                        uses.insert(operand);
                    }
                }
                if let Some(result) = instruction.result {
                    defs.insert(result);
                }
            }
            for operand in block.terminator.operands() {
                if !defs.contains(&operand) {
                    uses.insert(operand);
                }
            }
            defined.insert(block.id, defs);
            used.insert(block.id, uses);
            phi_defs.insert(block.id, phis);
        }
        let mut live_in = function
            .blocks
            .iter()
            .map(|block| (block.id, BTreeSet::new()))
            .collect::<BTreeMap<_, _>>();
        let mut live_out = live_in.clone();
        let mut queue = VecDeque::from_iter(function.blocks.iter().map(|block| block.id));
        let mut queued = queue.iter().copied().collect::<BTreeSet<_>>();
        let mut iterations = 0usize;
        while let Some(block) = queue.pop_front() {
            queued.remove(&block);
            iterations += 1;
            let mut outgoing = BTreeSet::new();
            for successor in cfg.successors(block) {
                let mut successor_live = live_in[successor].clone();
                for phi in &phi_defs[successor] {
                    successor_live.remove(phi);
                }
                outgoing.extend(successor_live);
                outgoing.extend(
                    edge_uses
                        .get(&(block, *successor))
                        .into_iter()
                        .flatten()
                        .copied(),
                );
            }
            let mut incoming = used[&block].clone();
            incoming.extend(outgoing.difference(&defined[&block]).copied());
            if incoming != live_in[&block] || outgoing != live_out[&block] {
                live_in.insert(block, incoming);
                live_out.insert(block, outgoing);
                for predecessor in cfg.predecessors(block) {
                    if queued.insert(*predecessor) {
                        queue.push_back(*predecessor);
                    }
                }
            }
        }
        Self {
            live_in,
            live_out,
            iterations,
        }
    }

    pub fn range(&self, function: &Function, value: ValueId) -> LiveRange {
        let definition = function
            .blocks
            .iter()
            .find(|block| block.defined_values().any(|candidate| candidate == value))
            .map(|block| block.id);
        let live_in = self
            .live_in
            .iter()
            .filter_map(|(block, values)| values.contains(&value).then_some(*block))
            .collect();
        let live_out = self
            .live_out
            .iter()
            .filter_map(|(block, values)| values.contains(&value).then_some(*block))
            .collect();
        let edge_uses = function
            .blocks
            .iter()
            .flat_map(|block| {
                block.phis.iter().flat_map(move |phi| {
                    phi.incoming.iter().filter_map(move |incoming| {
                        (incoming.value == value).then_some((incoming.predecessor, block.id))
                    })
                })
            })
            .collect();
        LiveRange {
            definition,
            live_in,
            live_out,
            edge_uses,
        }
    }
}
