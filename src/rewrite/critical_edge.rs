//! Critical-edge splitting for the ReflowIR rewrite pipeline.
//!
//! A *critical edge* is a CFG edge `from -> to` whose source has more than one
//! successor and whose target has more than one predecessor.  Such an edge has
//! no block of its own: an instruction placed in `from` affects every outgoing
//! edge of `from`, while an instruction placed in `to` affects every incoming
//! edge.  Splitting the edge inserts a fresh, empty relay block `split` with
//! the single terminator `jump to` and rewrites the designated edge so that
//! `from` reaches `to` only through `split`.
//!
//! The transformation is the standard SSA-preserving edge split:
//!
//! * the new block has exactly one predecessor (`from`) and one successor
//!   (`to`) -- it carries only the designated edge;
//! * every phi of `to` keeps the value it used for the original predecessor
//!   `from`; only the phi incoming's predecessor label is moved to the relay
//!   block, which is required for the phi set to match the new CFG
//!   predecessor set and for parallel phi selection at execution time;
//! * no existing block, value, or source span is renumbered or rewritten
//!   except the one terminator slot and the matching phi predecessor labels;
//! * relay blocks carry a stable marker in their (printed, parseable) block
//!   name so [`super::SimplifyCfg`] never collapses them back.
//!
//! `split_critical_edge` is the targeted entry point used by edge-local
//! rewrites; [`CriticalEdgeSplitter`] is the [`Pass`] form (targeted or
//! all-critical), and [`split_all_critical_edges`] splits every critical edge
//! to a fixpoint.

use std::collections::BTreeSet;

use crate::analysis::ControlFlowGraph;
use crate::ir::{Block, BlockId, Function, PhiIncoming, SourceSpan, Terminator};

use super::{Pass, PassContext, PassError};

/// Reserved prefix of the stable name given to an inserted relay block.
pub const SPLIT_NAME_PREFIX: &str = "__reflow_critical_edge_";
/// Separator between the original endpoint ids inside a relay name.
pub const SPLIT_NAME_SEPARATOR: &str = "_to_";
/// Reserved suffix of a relay name.
pub const SPLIT_NAME_SUFFIX: &str = "__";

/// Stable pass name used in reports and transaction errors.
pub const PASS_NAME: &str = "critical-edge-split";

/// Build the deterministic name of the relay that isolates the original edge
/// `from -> to`.  The name encodes both original endpoints, so the same edge
/// always maps to the same marker and repeated splits recognize their relay.
pub fn split_block_name(from: BlockId, to: BlockId) -> String {
    format!(
        "{SPLIT_NAME_PREFIX}b{}{SPLIT_NAME_SEPARATOR}b{}{SPLIT_NAME_SUFFIX}",
        from.0, to.0
    )
}

/// Parse a relay marker produced by [`split_block_name`].
///
/// Returns the original edge endpoints `(from, to)` when `name` is a relay
/// marker.  Names are preserved by the v2 printer/parser, so the marker
/// survives formatting and re-parsing.
pub fn split_marker(name: &str) -> Option<(BlockId, BlockId)> {
    let rest = name.strip_prefix(SPLIT_NAME_PREFIX)?;
    let rest = rest.strip_suffix(SPLIT_NAME_SUFFIX)?;
    let (from_text, to_text) = rest.split_once(SPLIT_NAME_SEPARATOR)?;
    let from = from_text.strip_prefix('b')?.parse::<u32>().ok()?;
    let to = to_text.strip_prefix('b')?.parse::<u32>().ok()?;
    Some((BlockId(from), BlockId(to)))
}

/// Whether `block` carries a critical-edge relay marker (by name).
pub fn is_edge_split_block(block: &Block) -> bool {
    split_marker(&block.name).is_some()
}

/// Find the relay block previously inserted for the original edge
/// `(from, to)`, if any.
pub fn existing_split_block(function: &Function, from: BlockId, to: BlockId) -> Option<BlockId> {
    function
        .blocks
        .iter()
        .find(|block| split_marker(&block.name) == Some((from, to)))
        .map(|block| block.id)
}

/// Whether `block` is a well-formed relay for the marker it carries *and* the
/// current CFG still routes the recorded edge through it.  The structural
/// cross-check prevents an ordinary empty block with a coincidental reserved
/// name from being treated as a split relay.
pub fn is_critical_edge_relay(block: &Block, cfg: &ControlFlowGraph) -> bool {
    let Some((from, to)) = split_marker(&block.name) else {
        return false;
    };
    if !block.phis.is_empty() || !block.instructions.is_empty() {
        return false;
    }
    if !matches!(&block.terminator, Terminator::Jump(target) if *target == to) {
        return false;
    }
    let predecessors = cfg.predecessors(block.id);
    let successors = cfg.successors(block.id);
    predecessors.len() == 1 && predecessors[0] == from && successors == &[to]
}

/// Test the strict critical-edge property on the current CFG: the source has
/// at least two distinct successors and the target has at least two distinct
/// predecessors.
pub fn is_critical_edge(function: &Function, from: BlockId, to: BlockId) -> bool {
    let cfg = ControlFlowGraph::new(function);
    cfg.successors(from).len() > 1 && cfg.predecessors(to).len() > 1
}

fn rejected(reason: impl Into<String>) -> PassError {
    PassError::Rejected { pass: PASS_NAME.into(), reason: reason.into() }
}

/// Split the single CFG edge `from -> to` by inserting a fresh relay block.
///
/// Returns the id of the inserted relay block.  The operation is idempotent
/// for the same original edge: if a relay marker for `(from, to)` already
/// exists, its id is returned and the function is left untouched.
///
/// # Contract
///
/// * `from` and `to` must name existing blocks and the edge must exist in the
///   function's CFG.  A `Jump` redirects its one target; a `Branch` redirects
///   exactly the slot(s) that name `to` (normally one slot -- the designated
///   side of the branch).
/// * Every phi in `to` keeps the incoming value originally supplied by
///   `from`; only the predecessor label becomes the new relay id.
/// * Existing block ids and all source spans are preserved; the new block gets
///   the next free block id and [`SourceSpan::UNKNOWN`].
pub fn split_critical_edge(
    function: &mut Function,
    from: BlockId,
    to: BlockId,
) -> Result<BlockId, PassError> {
    if let Some(existing) = existing_split_block(function, from, to) {
        return Ok(existing);
    }
    if function.block(from).is_none() {
        return Err(rejected(format!("edge source block {from} does not exist")));
    }
    if function.block(to).is_none() {
        return Err(rejected(format!("edge target block {to} does not exist")));
    }
    let cfg = ControlFlowGraph::new(function);
    if !cfg.has_edge(from, to) {
        return Err(rejected(format!("edge {from}->{to} is not present in the CFG")));
    }

    // Stable allocation: one past the highest id currently in the function.
    // Block ids are never reused while blocks exist, and appending keeps the
    // order of every existing block (and therefore every stored source span's
    // line layout) untouched.
    let new_id = BlockId(function.max_block_id().saturating_add(1));
    if function.block(new_id).is_some() {
        return Err(rejected(format!("could not allocate fresh block id {new_id}")));
    }

    redirect_edge_slots(function, from, to, new_id)?;
    rekey_phi_incomings(function, to, from, new_id);

    function.blocks.push(Block {
        id: new_id,
        name: split_block_name(from, to),
        phis: Vec::new(),
        instructions: Vec::new(),
        terminator: Terminator::Jump(to),
        span: SourceSpan::UNKNOWN,
    });
    Ok(new_id)
}

/// Convenience alias with the shorter edge-splitting name.
pub fn split_edge(
    function: &mut Function,
    from: BlockId,
    to: BlockId,
) -> Result<BlockId, PassError> {
    split_critical_edge(function, from, to)
}

/// Split every strictly critical edge of `function` until a fixpoint.
///
/// Returns the ids of the relay blocks created in application order.  Each
/// split only replaces one edge with a two-hop relay whose endpoints have
/// degree one, so the pass converges immediately and is safe to re-run.
pub fn split_all_critical_edges(function: &mut Function) -> Result<Vec<BlockId>, PassError> {
    let mut inserted = Vec::new();
    loop {
        let cfg = ControlFlowGraph::new(function);
        let next = function
            .blocks
            .iter()
            .flat_map(|block| cfg.successors(block.id).iter().map(move |target| (block.id, *target)))
            .find(|(from, to)| {
                cfg.successors(*from).len() > 1 && cfg.predecessors(*to).len() > 1
            });
        let Some((from, to)) = next else { break };
        inserted.push(split_critical_edge(function, from, to)?);
    }
    Ok(inserted)
}

/// Rewrite the terminator slots of `from` that refer to `old` so they refer
/// to `new`.  For a branch whose two slots coincide on `old` (a degenerate
/// two-sides-one-target branch), both slots are moved to the relay so the
/// single CFG edge is fully isolated.
fn redirect_edge_slots(
    function: &mut Function,
    from: BlockId,
    old: BlockId,
    new: BlockId,
) -> Result<(), PassError> {
    let block = function
        .block_mut(from)
        .ok_or_else(|| rejected(format!("edge source block {from} disappeared")))?;
    match &mut block.terminator {
        Terminator::Jump(target) if *target == old => {
            *target = new;
            Ok(())
        }
        Terminator::Branch { then_block, else_block, .. } => {
            let mut redirected = false;
            if *then_block == old {
                *then_block = new;
                redirected = true;
            }
            if *else_block == old {
                *else_block = new;
                redirected = true;
            }
            if redirected {
                Ok(())
            } else {
                Err(rejected(format!("terminator of {from} has no slot referencing {old}")))
            }
        }
        _ => Err(rejected(format!("block {from} terminator cannot carry edge {old}"))),
    }
}

/// Move every phi incoming of `merge` that is keyed by `original` to the
/// relay `relay`, preserving its value and the original incoming order.
///
/// The value itself is never changed: the phi still selects exactly the SSA
/// value the original predecessor supplied.  A defensive de-duplication keeps
/// the phi contract if the input was not already canonical.
fn rekey_phi_incomings(
    function: &mut Function,
    merge: BlockId,
    original: BlockId,
    relay: BlockId,
) {
    let Some(block) = function.block_mut(merge) else { return };
    for phi in &mut block.phis {
        for incoming in &mut phi.incoming {
            if incoming.predecessor == original {
                incoming.predecessor = relay;
            }
        }
        let mut seen = BTreeSet::new();
        phi.incoming.retain(|incoming: &PhiIncoming| seen.insert(incoming.predecessor));
    }
}

/// Unit pass that splits every strictly critical edge to a fixpoint.
///
/// Use the free function [`split_critical_edge`] (or the configured
/// [`CriticalEdgeSplit`] pass) to isolate one designated edge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CriticalEdgeSplitter;

impl CriticalEdgeSplitter {
    /// Construct the all-critical splitting pass.
    pub fn new() -> Self {
        Self
    }

    /// Alias of [`CriticalEdgeSplitter::new`] for callers that prefer the
    /// explicit policy name.
    pub fn all_critical() -> Self {
        Self
    }

    /// Targeted constructor bridging to the configured [`CriticalEdgeSplit`]
    /// pass, so `CriticalEdgeSplitter::edge(from, to)` can be pushed directly
    /// into a [`super::Pipeline`].
    pub fn edge(from: BlockId, to: BlockId) -> CriticalEdgeSplit {
        CriticalEdgeSplit::edge(from, to)
    }
}

impl Pass for CriticalEdgeSplitter {
    fn name(&self) -> &'static str {
        "critical-edge-splitter"
    }

    fn run(&self, function: &mut Function, context: &mut PassContext) -> Result<bool, PassError> {
        run_split_pass(function, context, None, self.name())
    }
}

/// Configurable critical-edge splitting pass.
///
/// With [`CriticalEdgeSplit::new`] (or [`Default`]) every strictly critical
/// edge is split.  With [`CriticalEdgeSplit::edge`] exactly one designated
/// edge is split, which is the entry point for edge-local rewrites that need
/// to touch only one side of a converging branch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CriticalEdgeSplit {
    target: Option<(BlockId, BlockId)>,
}

impl CriticalEdgeSplit {
    /// Split all critical edges (fixpoint mode).
    pub fn new() -> Self {
        Self { target: None }
    }

    /// Alias of [`CriticalEdgeSplit::new`] for the all-critical policy.
    pub fn all_critical() -> Self {
        Self::new()
    }

    /// Split exactly the edge `from -> to`.  The edge need not satisfy the
    /// strict criticality degree test; this is the targeted edge-rewrite hook.
    pub fn edge(from: BlockId, to: BlockId) -> Self {
        Self { target: Some((from, to)) }
    }

    /// Builder-style setter for the targeted edge.
    pub fn with_edge(mut self, from: BlockId, to: BlockId) -> Self {
        self.target = Some((from, to));
        self
    }

    /// The targeted edge, if this pass instance is in targeted mode.
    pub fn target(&self) -> Option<(BlockId, BlockId)> {
        self.target
    }
}

impl Pass for CriticalEdgeSplit {
    fn name(&self) -> &'static str {
        PASS_NAME
    }

    fn run(&self, function: &mut Function, context: &mut PassContext) -> Result<bool, PassError> {
        run_split_pass(function, context, self.target, self.name())
    }
}

/// Compatibility alias for callers using the `CriticalEdgeSplitPass` spelling.
pub type CriticalEdgeSplitPass = CriticalEdgeSplit;

/// Inherent method form of [`split_critical_edge`], for callers that prefer
/// `function.split_critical_edge(from, to)`.
impl Function {
    /// Split the designated CFG edge `from -> to`; see
    /// [`split_critical_edge`] for the full contract.
    pub fn split_critical_edge(
        &mut self,
        from: BlockId,
        to: BlockId,
    ) -> Result<BlockId, PassError> {
        split_critical_edge(self, from, to)
    }

    /// Short alias for [`Function::split_critical_edge`].
    pub fn split_edge(&mut self, from: BlockId, to: BlockId) -> Result<BlockId, PassError> {
        split_edge(self, from, to)
    }
}

/// Shared pass body; `pass_name` is used for the recorded [`Change`] and for
/// transaction error attribution.
fn run_split_pass(
    function: &mut Function,
    context: &mut PassContext,
    target: Option<(BlockId, BlockId)>,
    pass_name: &str,
) -> Result<bool, PassError> {
    match target {
        Some((from, to)) => {
            if existing_split_block(function, from, to).is_some() {
                // Re-running the targeted pass is a stable no-op: the same
                // relay identity and spans are retained.
                return Ok(false);
            }
            let relay = split_critical_edge(function, from, to)?;
            context.increment("critical_edges_split", 1);
            context.record(
                &function.name,
                pass_name,
                format!("split edge {from}->{to} into relay {relay}"),
            );
            Ok(true)
        }
        None => {
            let relays = split_all_critical_edges(function)?;
            if relays.is_empty() {
                return Ok(false);
            }
            context.increment("critical_edges_split", relays.len() as u64);
            context.record(
                &function.name,
                pass_name,
                format!("split {} critical edge(s): {}", relays.len(), format_ids(&relays)),
            );
            Ok(true)
        }
    }
}

fn format_ids(ids: &[BlockId]) -> String {
    ids.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
}
