use std::collections::BTreeMap;

use crate::analysis::{reachable_blocks, ControlFlowGraph};
use crate::ir::{BlockId, PhiIncoming, Terminator, ValueId};

use super::transaction::{run_legacy, RewriteTransaction, TxPass};
use super::{Pass, PassContext, PassError};

#[derive(Clone, Copy, Debug, Default)]
pub struct SimplifyCfg;

impl Pass for SimplifyCfg {
    fn name(&self) -> &'static str {
        "simplify-cfg"
    }

    fn run(
        &self,
        function: &mut crate::ir::Function,
        context: &mut PassContext,
    ) -> Result<bool, PassError> {
        run_legacy(self, function, context)
    }
}

impl TxPass for SimplifyCfg {
    fn name(&self) -> &'static str {
        "simplify-cfg"
    }

    fn run_tx(&self, tx: &mut RewriteTransaction<'_>) -> Result<bool, PassError> {
        let cfg = ControlFlowGraph::new(tx.function());
        let reachable = reachable_blocks(&cfg);
        let removed_unreachable = tx.retain_blocks(|block, _| reachable.contains(&block.id));
        let mut changed = removed_unreachable > 0;
        if removed_unreachable > 0 {
            tx.record_here(
                TxPass::name(self),
                format!("removed {removed_unreachable} unreachable blocks"),
            );
        }

        loop {
            let cfg = ControlFlowGraph::new(tx.function());
            let entry = tx.function().entry;
            let candidate = tx.function().blocks.iter().find_map(|block| {
                if block.id == entry || !block.phis.is_empty() || !block.instructions.is_empty() {
                    return None;
                }
                let Terminator::Jump(target) = block.terminator else {
                    return None;
                };
                let predecessors = cfg.predecessors(block.id);
                (predecessors.len() == 1).then_some((block.id, predecessors[0], target))
            });
            let Some((middle, predecessor, target)) = candidate else {
                break;
            };
            tx.redirect_edge(predecessor, middle, target)?;
            repair_phi_after_bypass(tx, target, middle, predecessor);
            tx.remove_block(middle);
            tx.record_here(TxPass::name(self), format!("bypassed empty block {middle}"));
            changed = true;
        }
        Ok(changed)
    }
}

/// Rewrite phi incoming edges after bypassing `removed` and deduplicate by
/// predecessor, keeping the first value for a repeated predecessor.
fn repair_phi_after_bypass(
    tx: &mut RewriteTransaction<'_>,
    target: BlockId,
    removed: BlockId,
    replacement: BlockId,
) {
    let phi_count = tx
        .function()
        .block(target)
        .map(|block| block.phis.len())
        .unwrap_or(0);
    for phi_index in 0..phi_count {
        let old_incoming = tx.function().block(target).unwrap().phis[phi_index]
            .incoming
            .clone();
        let mut unique = BTreeMap::<BlockId, ValueId>::new();
        for incoming in old_incoming {
            let predecessor = if incoming.predecessor == removed {
                replacement
            } else {
                incoming.predecessor
            };
            unique.entry(predecessor).or_insert(incoming.value);
        }
        let repaired: Vec<PhiIncoming> = unique
            .into_iter()
            .map(|(predecessor, value)| PhiIncoming { predecessor, value })
            .collect();
        let current = &tx.function().block(target).unwrap().phis[phi_index].incoming;
        if current != &repaired {
            tx.replace_phi_incoming(target, phi_index, repaired);
        }
    }
}
