use std::collections::{BTreeMap, BTreeSet};

use crate::analysis::{reachable_blocks, ControlFlowGraph};
use crate::ir::{BlockId, Function, Origin, PhiIncoming, Terminator};

use super::{Pass, PassContext, PassError};

#[derive(Clone, Copy, Debug, Default)]
pub struct SimplifyCfg;

impl Pass for SimplifyCfg {
    fn name(&self) -> &'static str { "simplify-cfg" }
    fn run(&self, function: &mut Function, context: &mut PassContext) -> Result<bool, PassError> {
        let cfg = ControlFlowGraph::new(function);
        let reachable = reachable_blocks(&cfg);
        let before = function.blocks.len();
        let mut removed_from = Vec::new();
        function.blocks.retain(|block| {
            let keep = reachable.contains(&block.id);
            if !keep && !block.origin.primary.is_unknown() {
                removed_from.push(format!("{} from {}", block.id, block.origin.primary));
            }
            keep
        });
        let removed = before - function.blocks.len();
        let mut changed = removed > 0;
        if removed > 0 {
            // Deleted blocks keep their source identity in the change record.
            let mut summary = format!("removed {removed} unreachable blocks");
            if !removed_from.is_empty() { summary.push_str(&format!(" ({})", removed_from.join(", "))); }
            context.record(&function.name, self.name(), summary);
        }

        loop {
            let cfg = ControlFlowGraph::new(function);
            let candidate = function.blocks.iter().find_map(|block| {
                if block.id == function.entry || !block.phis.is_empty() || !block.instructions.is_empty() { return None; }
                let Terminator::Jump(edge) = &block.terminator else { return None; };
                let predecessors = cfg.predecessors(block.id);
                (predecessors.len() == 1).then_some((block.id, predecessors[0], edge.target, edge.origin.clone(), block.origin.clone()))
            });
            let Some((middle, predecessor, target, bypassed_origin, middle_origin)) = candidate else { break; };
            redirect_edge(function, predecessor, middle, target, &bypassed_origin)?;
            repair_phi_after_bypass(function, target, middle, predecessor);
            function.blocks.retain(|block| block.id != middle);
            let mut summary = format!("bypassed empty block {middle}");
            if !middle_origin.primary.is_unknown() { summary.push_str(&format!(" (from {})", middle_origin.primary)); }
            context.record(&function.name, self.name(), summary);
            changed = true;
        }
        Ok(changed)
    }
}

/// Retargets the predecessor's edge `old -> new`.  The edge keeps its own
/// origin (it is still the same source statement) and absorbs the bypassed
/// jump's origin as a related source, so the composite edge remembers both
/// original targets.
fn redirect_edge(function: &mut Function, predecessor: BlockId, old: BlockId, new: BlockId, bypassed: &Origin) -> Result<(), PassError> {
    let block = function.block_mut(predecessor).ok_or_else(|| PassError::Rejected { pass: "simplify-cfg".into(), reason: format!("predecessor {predecessor} disappeared") })?;
    let mut found = false;
    for edge in block.terminator.edges_mut() {
        if edge.target == old {
            edge.target = new;
            edge.origin.absorb(bypassed);
            found = true;
        }
    }
    if !found {
        return Err(PassError::Rejected { pass: "simplify-cfg".into(), reason: format!("edge {predecessor}->{old} not found") });
    }
    Ok(())
}

fn repair_phi_after_bypass(function: &mut Function, target: BlockId, removed: BlockId, replacement: BlockId) {
    if let Some(block) = function.block_mut(target) {
        for phi in &mut block.phis {
            for incoming in &mut phi.incoming { if incoming.predecessor == removed { incoming.predecessor = replacement; } }
            let mut unique = BTreeMap::<BlockId, PhiIncoming>::new();
            for incoming in phi.incoming.drain(..) {
                match unique.entry(incoming.predecessor) {
                    std::collections::btree_map::Entry::Vacant(entry) => { entry.insert(incoming); }
                    // Two inputs collapse onto one predecessor: the survivor
                    // absorbs the dropped input's origin as a related source.
                    std::collections::btree_map::Entry::Occupied(mut entry) => {
                        entry.get_mut().origin.absorb(&incoming.origin);
                    }
                }
            }
            phi.incoming = unique.into_values().collect();
        }
    }
}

#[allow(dead_code)]
fn _set_marker(_: BTreeSet<BlockId>) {}
