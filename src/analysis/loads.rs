use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::ir::{BlockId, Effect, Function, Instruction, Opcode, ValueId};

use super::{reachable_blocks, AliasAnalysis, ControlFlowGraph};

/// Identifies a memory cell a load observes.
///
/// Addresses derived from an allocation carry an exact base and offset, so
/// two such addresses denote the same cell only when both fields agree.
/// Addresses the alias analysis cannot place (for example a raw pointer
/// parameter or an out-of-bounds integer) are symbolic: the same SSA value
/// still denotes the same address, but nothing can prove that value equal to
/// an allocation-derived cell or to a different symbolic value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LoadLocation {
    Cell { base: ValueId, offset: i64 },
    Symbolic(ValueId),
}

impl LoadLocation {
    pub fn is_symbolic(self) -> bool {
        matches!(self, Self::Symbolic(_))
    }
}

/// A forward must-analysis of the load results available at every program
/// point.
///
/// A load result stays available along a path until a write or a call whose
/// declared effect may write memory can touch the same cell.  A write proven
/// disjoint from a cell keeps that cell's result; a write to an unknown
/// address, or a volatile access, invalidates everything because this IR has
/// no provenance that would rule out an arbitrary integer aliasing a cell.
/// At a merge only results present on *every* reachable incoming edge with the
/// same value survive the intersection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AvailableLoads {
    entry: BTreeMap<BlockId, BTreeMap<LoadLocation, ValueId>>,
    exit: BTreeMap<BlockId, BTreeMap<LoadLocation, ValueId>>,
    before: BTreeMap<BlockId, Vec<BTreeMap<LoadLocation, ValueId>>>,
    locations: BTreeMap<ValueId, LoadLocation>,
    iterations: usize,
}

impl AvailableLoads {
    pub fn compute(function: &Function) -> Self {
        let cfg = ControlFlowGraph::new(function);
        let aliases = AliasAnalysis::compute(function);
        let locations = collect_locations(function, &aliases);
        let reachable = reachable_blocks(&cfg);
        let order = cfg
            .blocks()
            .filter(|block| reachable.contains(block))
            .collect::<Vec<_>>();

        let empty = || BTreeMap::<LoadLocation, ValueId>::new();
        let mut entry = order.iter().map(|block| (*block, empty())).collect::<BTreeMap<_, _>>();
        let mut exit = entry.clone();
        let mut queued = order.iter().copied().collect::<BTreeSet<_>>();
        let mut queue = VecDeque::from(order.clone());
        let mut iterations = 0usize;
        let cap = order.len().saturating_mul(8) + 16;
        let mut converged = true;
        while let Some(block) = queue.pop_front() {
            queued.remove(&block);
            iterations += 1;
            let incoming = if block == cfg.entry {
                empty()
            } else {
                merge_predecessors(&cfg, &exit, &reachable, block)
            };
            let outgoing = transfer(&locations, incoming.clone(), &function.block(block).map(|b| b.instructions.as_slice()).unwrap_or(&[]));
            if entry.get(&block) != Some(&incoming) || exit.get(&block) != Some(&outgoing) {
                entry.insert(block, incoming);
                exit.insert(block, outgoing);
                for successor in cfg.successors(block) {
                    if reachable.contains(successor) && queued.insert(*successor) {
                        queue.push_back(*successor);
                    }
                }
            }
            if iterations >= cap {
                // Do not trust a partially propagated must-analysis.  Fall
                // back to "nothing is available" so callers only lose reuse
                // opportunities, never legality.
                converged = false;
                break;
            }
        }
        if !converged {
            return Self { ..Self::default() };
        }

        // Replay each block once against its final entry facts to record the
        // facts visible immediately before every instruction.
        let mut before = BTreeMap::new();
        for block in &order {
            let Some(function_block) = function.block(*block) else { continue; };
            let incoming = entry.get(block).cloned().unwrap_or_default();
            let mut facts = incoming;
            let mut points = Vec::with_capacity(function_block.instructions.len());
            for instruction in &function_block.instructions {
                points.push(facts.clone());
                apply(&locations, &mut facts, instruction);
            }
            before.insert(*block, points);
        }

        Self { entry, exit, before, locations, iterations }
    }
    /// Location key used for an address value.
    pub fn location(&self, address: ValueId) -> LoadLocation {
        self.locations
            .get(&address)
            .copied()
            .unwrap_or(LoadLocation::Symbolic(address))
    }

    pub fn entry(&self, block: BlockId) -> Option<&BTreeMap<LoadLocation, ValueId>> {
        self.entry.get(&block)
    }

    pub fn exit(&self, block: BlockId) -> Option<&BTreeMap<LoadLocation, ValueId>> {
        self.exit.get(&block)
    }

    /// Available facts immediately before instruction `index` in `block`.
    pub fn before(&self, block: BlockId, index: usize) -> Option<&BTreeMap<LoadLocation, ValueId>> {
        self.before.get(&block)?.get(index)
    }

    /// The value a load of `address` could reuse immediately before
    /// instruction `index` in `block`, if one is available.
    pub fn reusable_value(&self, block: BlockId, index: usize, address: ValueId) -> Option<ValueId> {
        let facts = self.before(block, index)?;
        facts.get(&self.location(address)).copied()
    }

    pub fn iterations(&self) -> usize {
        self.iterations
    }
}

fn collect_locations(function: &Function, aliases: &AliasAnalysis) -> BTreeMap<ValueId, LoadLocation> {
    let mut locations = BTreeMap::new();
    for block in &function.blocks {
        for instruction in &block.instructions {
            let address = match &instruction.opcode {
                Opcode::Load { address, .. } | Opcode::Store { address, .. } => *address,
                _ => continue,
            };
            let key = match aliases.location(address) {
                Some(location) => LoadLocation::Cell { base: location.base, offset: location.offset },
                None => LoadLocation::Symbolic(address),
            };
            locations.insert(address, key);
        }
    }
    locations
}

fn merge_predecessors(
    cfg: &ControlFlowGraph,
    exit: &BTreeMap<BlockId, BTreeMap<LoadLocation, ValueId>>,
    reachable: &BTreeSet<BlockId>,
    block: BlockId,
) -> BTreeMap<LoadLocation, ValueId> {
    let mut predecessors = cfg
        .predecessors(block)
        .iter()
        .filter(|pred| reachable.contains(pred))
        .copied();
    let Some(first) = predecessors.next() else { return BTreeMap::new(); };
    let mut facts = exit.get(&first).cloned().unwrap_or_default();
    for predecessor in predecessors {
        let other = exit.get(&predecessor).cloned().unwrap_or_default();
        facts.retain(|key, value| other.get(key) == Some(value));
        if facts.is_empty() {
            break;
        }
    }
    facts
}

fn transfer(
    locations: &BTreeMap<ValueId, LoadLocation>,
    mut facts: BTreeMap<LoadLocation, ValueId>,
    instructions: &[Instruction],
) -> BTreeMap<LoadLocation, ValueId> {
    for instruction in instructions {
        apply(locations, &mut facts, instruction);
    }
    facts
}

fn key(locations: &BTreeMap<ValueId, LoadLocation>, address: ValueId) -> LoadLocation {
    locations
        .get(&address)
        .copied()
        .unwrap_or(LoadLocation::Symbolic(address))
}

fn apply(locations: &BTreeMap<ValueId, LoadLocation>, facts: &mut BTreeMap<LoadLocation, ValueId>, instruction: &Instruction) {
    match &instruction.opcode {
        Opcode::Load { address, volatile } => {
            if *volatile {
                // A volatile read is an observation point: do not carry any
                // previously loaded value across it, and do not seed a new
                // reusable fact from its result.
                facts.clear();
            } else if let Some(result) = instruction.result {
                facts.insert(key(locations, *address), result);
            }
        }
        Opcode::Store { address, volatile, .. } => {
            if *volatile {
                facts.clear();
                return;
            }
            let stored = key(locations, *address);
            match stored {
                LoadLocation::Cell { base, offset } => {
                    // The store writes exactly one cell.  A load from a
                    // different allocation or a different offset in the same
                    // allocation is disjoint and remains available.  Symbolic
                    // addresses have no proven provenance, so any symbolic
                    // load may alias this cell and is dropped.
                    facts.retain(|candidate, _| match candidate {
                        LoadLocation::Symbolic(_) => false,
                        LoadLocation::Cell { base: other_base, offset: other_offset } => {
                            !(*other_base == base && *other_offset == offset)
                        }
                    });
                }
                LoadLocation::Symbolic(_) => facts.clear(),
            }
        }
        Opcode::Call { effect, .. } => {
            if *effect == Effect::Write || *effect == Effect::Io || *effect == Effect::Control {
                // A call whose declared effect may write can touch any cell.
                facts.clear();
            }
        }
        _ => {}
    }
}
