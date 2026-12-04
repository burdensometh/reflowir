use std::collections::{BTreeMap, BTreeSet};

use crate::analysis::{reachable_blocks, ControlFlowGraph};
use crate::ir::{BlockId, Function, PhiIncoming, Terminator};

use super::{Pass, PassContext, PassError};

#[derive(Clone, Copy, Debug, Default)]
pub struct SimplifyCfg;

impl Pass for SimplifyCfg {
    fn name(&self) -> &'static str {
        "simplify-cfg"
    }
    fn run(&self, function: &mut Function, context: &mut PassContext) -> Result<bool, PassError> {
        let cfg = ControlFlowGraph::new(function);
        let reachable = reachable_blocks(&cfg);
        let before = function.blocks.len();
        function
            .blocks
            .retain(|block| reachable.contains(&block.id));
        let removed = before - function.blocks.len();
        let mut changed = removed > 0;
        if removed > 0 {
            context.record(
                &function.name,
                self.name(),
                format!("removed {removed} unreachable blocks"),
            );
        }

        loop {
            let cfg = ControlFlowGraph::new(function);
            let candidate = function.blocks.iter().find_map(|block| {
                if block.id == function.entry
                    || !block.phis.is_empty()
                    || !block.instructions.is_empty()
                {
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
            redirect_edge(function, predecessor, middle, target)?;
            repair_phi_after_bypass(function, target, middle, predecessor);
            function.blocks.retain(|block| block.id != middle);
            context.record(
                &function.name,
                self.name(),
                format!("bypassed empty block {middle}"),
            );
            changed = true;
        }
        Ok(changed)
    }
}

fn redirect_edge(
    function: &mut Function,
    predecessor: BlockId,
    old: BlockId,
    new: BlockId,
) -> Result<(), PassError> {
    let block = function
        .block_mut(predecessor)
        .ok_or_else(|| PassError::Rejected {
            pass: "simplify-cfg".into(),
            reason: format!("predecessor {predecessor} disappeared"),
        })?;
    match &mut block.terminator {
        Terminator::Jump(target) if *target == old => *target = new,
        Terminator::Branch {
            then_block,
            else_block,
            ..
        } => {
            if *then_block == old {
                *then_block = new;
            }
            if *else_block == old {
                *else_block = new;
            }
        }
        _ => {
            return Err(PassError::Rejected {
                pass: "simplify-cfg".into(),
                reason: format!("edge {predecessor}->{old} not found"),
            })
        }
    }
    Ok(())
}

fn repair_phi_after_bypass(
    function: &mut Function,
    target: BlockId,
    removed: BlockId,
    replacement: BlockId,
) {
    if let Some(block) = function.block_mut(target) {
        for phi in &mut block.phis {
            for incoming in &mut phi.incoming {
                if incoming.predecessor == removed {
                    incoming.predecessor = replacement;
                }
            }
            let mut unique = BTreeMap::<BlockId, crate::ir::ValueId>::new();
            for incoming in phi.incoming.drain(..) {
                unique.entry(incoming.predecessor).or_insert(incoming.value);
            }
            phi.incoming = unique
                .into_iter()
                .map(|(predecessor, value)| PhiIncoming { predecessor, value })
                .collect();
        }
    }
}

#[allow(dead_code)]
fn _set_marker(_: BTreeSet<BlockId>) {}
