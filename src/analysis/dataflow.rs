use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::ir::{BlockId, Function, ValueId};

use super::ControlFlowGraph;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DefinitionSite {
    Parameter(usize),
    Phi {
        block: BlockId,
        index: usize,
    },
    Instruction {
        block: BlockId,
        index: usize,
    },
}

/// A conventional forward may-analysis.  SSA makes each definition unique,
/// but explicit reaching sets remain useful to diagnostics, migration tools,
/// and malformed-program analysis before the verifier accepts a function.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReachingDefinitions {
    pub incoming: BTreeMap<BlockId, BTreeSet<ValueId>>,
    pub outgoing: BTreeMap<BlockId, BTreeSet<ValueId>>,
    pub sites: BTreeMap<ValueId, DefinitionSite>,
    pub iterations: usize,
}

impl ReachingDefinitions {
    pub fn compute(function: &Function) -> Self {
        let cfg = ControlFlowGraph::new(function);
        let mut sites = BTreeMap::<ValueId, DefinitionSite>::new();
        let parameters = function
            .parameters
            .iter()
            .enumerate()
            .map(|(index, parameter)| {
                sites.insert(parameter.value, DefinitionSite::Parameter(index));
                parameter.value
            })
            .collect::<BTreeSet<_>>();
        let mut generated = BTreeMap::<BlockId, BTreeSet<ValueId>>::new();
        for block in &function.blocks {
            let mut values = BTreeSet::new();
            for (index, phi) in block.phis.iter().enumerate() {
                sites.insert(
                    phi.result,
                    DefinitionSite::Phi {
                        block: block.id,
                        index,
                    },
                );
                values.insert(phi.result);
            }
            for (index, instruction) in block.instructions.iter().enumerate() {
                if let Some(result) = instruction.result {
                    sites.insert(
                        result,
                        DefinitionSite::Instruction {
                            block: block.id,
                            index,
                        },
                    );
                    values.insert(result);
                }
            }
            generated.insert(block.id, values);
        }

        let mut incoming = function
            .blocks
            .iter()
            .map(|block| (block.id, BTreeSet::new()))
            .collect::<BTreeMap<_, _>>();
        incoming.insert(function.entry, parameters.clone());
        let mut outgoing = incoming.clone();
        let mut queue = VecDeque::from_iter(function.blocks.iter().map(|block| block.id));
        let mut queued = queue.iter().copied().collect::<BTreeSet<_>>();
        let mut iterations = 0usize;
        while let Some(block) = queue.pop_front() {
            queued.remove(&block);
            iterations += 1;
            let mut next_in = if block == function.entry {
                parameters.clone()
            } else {
                BTreeSet::new()
            };
            for predecessor in cfg.predecessors(block) {
                next_in.extend(outgoing[predecessor].iter().copied());
            }
            let mut next_out = next_in.clone();
            next_out.extend(generated[&block].iter().copied());
            if next_in != incoming[&block] || next_out != outgoing[&block] {
                incoming.insert(block, next_in);
                outgoing.insert(block, next_out);
                for successor in cfg.successors(block) {
                    if queued.insert(*successor) {
                        queue.push_back(*successor);
                    }
                }
            }
        }
        Self {
            incoming,
            outgoing,
            sites,
            iterations,
        }
    }

    pub fn reaches_entry(&self, value: ValueId, block: BlockId) -> bool {
        self.incoming
            .get(&block)
            .map(|values| values.contains(&value))
            .unwrap_or(false)
    }

    pub fn reaches_exit(&self, value: ValueId, block: BlockId) -> bool {
        self.outgoing
            .get(&block)
            .map(|values| values.contains(&value))
            .unwrap_or(false)
    }

    pub fn definition(&self, value: ValueId) -> Option<DefinitionSite> {
        self.sites.get(&value).copied()
    }

    pub fn values_at_entry(&self, block: BlockId) -> &BTreeSet<ValueId> {
        static EMPTY: std::sync::OnceLock<BTreeSet<ValueId>> = std::sync::OnceLock::new();
        self.incoming
            .get(&block)
            .unwrap_or_else(|| EMPTY.get_or_init(BTreeSet::new))
    }
}

