//! Atomic, site-explicit batch replacement of SSA uses.
//!
//! A [`BatchReplaceRequest`] is a list of [`SiteReplacement`]s.  Every entry
//! names one exact [`UseSite`] — a phi incoming edge, an instruction operand,
//! or a terminator operand — together with the value that must be written at
//! that position.  The whole request is one checked transaction:
//!
//! 1. Every entry is validated against the *pre-request* IR.  Site indices must
//!    resolve, an optional `expected` source must match the value currently at
//!    the site, the target value must be defined, and it must be available at
//!    the site's exact point.  Phi sites are judged on their incoming edge
//!    (`Phi { block, phi, incoming }` identifies the edge
//!    `phi.incoming[incoming].predecessor -> block`), so a value defined on
//!    only one predecessor path is rejected for a phi edge on another path.
//! 2. If any entry conflicts, all conflicts are reported and the function is
//!    left byte-for-byte unchanged (the callers still own the `&mut Function`,
//!    but this function never writes before validation succeeds).
//! 3. On success every site receives its own requested target by a direct
//!    indexed write.  Request-local swaps and cycles (for example
//!    `%a -> %b` at one site and `%b -> %a` at another) are interpreted with
//!    pre-request value identities: targets are never chained through a
//!    mapping and cycle resolution never rewrites a second site.
//! 4. A [`BatchReplaceReport`] records one [`SiteChange`] per request entry
//!    (pre-request old value → requested new value) plus before/after use
//!    counts and their deltas.  A following dead-code elimination or
//!    verification pass therefore observes exactly this one committed result.
//!
//! The transaction enforces the same availability rule as
//! [`crate::verify::validate_function`] (definition order inside a block and
//! dominance across blocks; phi incoming values must dominate the predecessor
//! block) and additionally checks that each target type fits its slot.  It does
//! not run DCE or verification itself; those remain explicit subsequent steps.

use std::collections::BTreeMap;
use std::fmt;

use crate::analysis::{ControlFlowGraph, DominatorTree};
use crate::ir::{collect_uses, BlockId, Function, Opcode, Terminator, Type, UseSite, ValueId};

use super::{Pass, PassContext, PassError};

/// One requested substitution at a single, exact use site.
///
/// `replacement` names a value in the pre-request IR.  When several entries
/// swap or cycle values, each entry is still interpreted independently against
/// that pre-request naming.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SiteReplacement {
    /// The exact use position to rewrite.
    pub site: UseSite,
    /// The value to write at [`SiteReplacement::site`].
    pub replacement: ValueId,
    /// When `Some`, the site must currently hold this value (checked against
    /// the pre-request IR).  `None` accepts whatever the site currently uses.
    pub expected: Option<ValueId>,
}

impl SiteReplacement {
    /// Replace the value at `site` with `replacement`, without asserting the
    /// current source.
    pub fn new(site: UseSite, replacement: ValueId) -> Self {
        Self {
            site,
            replacement,
            expected: None,
        }
    }

    /// Assert that the site currently holds `expected` before replacing it.
    pub fn with_expected(mut self, expected: ValueId) -> Self {
        self.expected = Some(expected);
        self
    }
}

impl From<(UseSite, ValueId)> for SiteReplacement {
    fn from((site, replacement): (UseSite, ValueId)) -> Self {
        SiteReplacement::new(site, replacement)
    }
}

/// A complete batch request applied as one atomic transaction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BatchReplaceRequest {
    /// The site edits, in request order.  The order is preserved in the
    /// returned report; application order is irrelevant because every write is
    /// a direct assignment to a validated site.
    pub edits: Vec<SiteReplacement>,
}

impl BatchReplaceRequest {
    /// Build a request from explicit site edits.
    pub fn new(edits: Vec<SiteReplacement>) -> Self {
        Self { edits }
    }

    /// An empty request; applying it is a successful no-op report.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Build a request from `(site, new_value)` pairs.
    pub fn from_pairs(pairs: Vec<(UseSite, ValueId)>) -> Self {
        Self {
            edits: pairs.into_iter().map(SiteReplacement::from).collect(),
        }
    }

    /// Append one edit (anything converting into a [`SiteReplacement`]).
    pub fn push(&mut self, edit: impl Into<SiteReplacement>) -> &mut Self {
        self.edits.push(edit.into());
        self
    }

    /// Number of requested edits.
    pub fn len(&self) -> usize {
        self.edits.len()
    }

    /// Whether the request contains no edits.
    pub fn is_empty(&self) -> bool {
        self.edits.is_empty()
    }

    /// Iterate the edits in request order.
    pub fn iter(&self) -> std::slice::Iter<'_, SiteReplacement> {
        self.edits.iter()
    }
}

impl From<Vec<SiteReplacement>> for BatchReplaceRequest {
    fn from(edits: Vec<SiteReplacement>) -> Self {
        Self::new(edits)
    }
}

impl IntoIterator for BatchReplaceRequest {
    type Item = SiteReplacement;
    type IntoIter = std::vec::IntoIter<SiteReplacement>;

    fn into_iter(self) -> Self::IntoIter {
        self.edits.into_iter()
    }
}

impl<'a> IntoIterator for &'a BatchReplaceRequest {
    type Item = &'a SiteReplacement;
    type IntoIter = std::slice::Iter<'a, SiteReplacement>;

    fn into_iter(self) -> Self::IntoIter {
        self.edits.iter()
    }
}

/// The kind of conflict that prevented a batch entry from being committed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BatchConflictKind {
    /// The block named by the site does not exist in the function.
    UnknownBlock,
    /// The phi index is out of range for the named block.
    InvalidPhi,
    /// The incoming-edge index is out of range for the named phi.
    InvalidIncoming,
    /// The instruction index is out of range for the named block.
    InvalidInstruction,
    /// The operand index is out of range for the instruction's opcode.
    InvalidOperand,
    /// The terminator has no operand at the requested index.
    InvalidTerminatorOperand,
    /// The optional `expected` source did not match the value at the site.
    StaleSource,
    /// Two request entries name the same site with different targets.
    DuplicateSite,
    /// The replacement value is not defined by any parameter, phi, or instruction.
    UndefinedValue,
    /// The replacement value is not available at the site's exact point; for
    /// phi sites this means it is not available on the named incoming edge.
    Unavailable,
    /// The replacement value's type does not fit the targeted slot.
    TypeMismatch,
}

impl BatchConflictKind {
    /// Stable machine-readable code for the conflict.
    pub fn code(self) -> &'static str {
        match self {
            Self::UnknownBlock => "batch.unknown_block",
            Self::InvalidPhi => "batch.invalid_phi",
            Self::InvalidIncoming => "batch.invalid_incoming",
            Self::InvalidInstruction => "batch.invalid_instruction",
            Self::InvalidOperand => "batch.invalid_operand",
            Self::InvalidTerminatorOperand => "batch.invalid_terminator_operand",
            Self::StaleSource => "batch.stale_source",
            Self::DuplicateSite => "batch.duplicate_site",
            Self::UndefinedValue => "batch.undefined_value",
            Self::Unavailable => "batch.unavailable",
            Self::TypeMismatch => "batch.type_mismatch",
        }
    }
}

impl fmt::Display for BatchConflictKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UnknownBlock => "unknown block",
            Self::InvalidPhi => "phi index out of range",
            Self::InvalidIncoming => "incoming edge index out of range",
            Self::InvalidInstruction => "instruction index out of range",
            Self::InvalidOperand => "operand index out of range",
            Self::InvalidTerminatorOperand => "terminator operand index out of range",
            Self::StaleSource => "source value does not match expected",
            Self::DuplicateSite => "site requested with conflicting replacements",
            Self::UndefinedValue => "replacement value is undefined",
            Self::Unavailable => "replacement value is not available at this use point",
            Self::TypeMismatch => "replacement type does not fit the slot",
        })
    }
}

/// A single rejected request entry, pinpointing the conflicting position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchConflict {
    /// Index of the offending entry in the request.
    pub request_index: usize,
    /// The site as requested (structural indices are preserved even when the
    /// position cannot be resolved).
    pub site: UseSite,
    /// The conflict category.
    pub kind: BatchConflictKind,
    /// Human-readable details, including the actual indices/values involved.
    pub message: String,
}

impl BatchConflict {
    fn new(
        request_index: usize,
        site: UseSite,
        kind: BatchConflictKind,
        message: impl Into<String>,
    ) -> Self {
        Self {
            request_index,
            site,
            kind,
            message: message.into(),
        }
    }
}

impl fmt::Display for BatchConflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "entry #{} at {} [{}]: {} ({})",
            self.request_index,
            describe_site(&self.site),
            self.kind.code(),
            self.kind,
            self.message
        )
    }
}

/// Error returned when a batch cannot be committed.
///
/// The variant carries every conflict discovered during validation, so a single
/// request can report all bad positions.  When this error is returned the
/// target function has not been modified.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BatchReplaceError {
    /// One or more request entries conflicted with the pre-request IR.
    Conflicts(Vec<BatchConflict>),
}

impl BatchReplaceError {
    /// All conflicts found while validating the request.
    pub fn conflicts(&self) -> &[BatchConflict] {
        match self {
            Self::Conflicts(conflicts) => conflicts,
        }
    }

    /// True when every conflict is of the given kind.
    pub fn all_of_kind(&self, kind: BatchConflictKind) -> bool {
        self.conflicts()
            .iter()
            .all(|conflict| conflict.kind == kind)
    }
}

impl fmt::Display for BatchReplaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflicts(conflicts) => {
                writeln!(
                    f,
                    "batch use-site replacement rejected: {} conflict(s)",
                    conflicts.len()
                )?;
                for conflict in conflicts {
                    writeln!(f, "  - {conflict}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for BatchReplaceError {}

/// The exact change made at one request entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SiteChange {
    /// Index of the entry in the originating request.
    pub request_index: usize,
    /// The rewritten site.
    pub site: UseSite,
    /// Value found at the site in the pre-request IR.
    pub old: ValueId,
    /// Value written by the request.
    pub new: ValueId,
}

impl SiteChange {
    /// Whether the write actually changed the referenced value (`old != new`).
    pub fn is_change(&self) -> bool {
        self.old != self.new
    }
}

/// Before/after use counts for one value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UseCountDelta {
    /// Number of use sites referencing the value before the batch.
    pub before: usize,
    /// Number of use sites referencing the value after the batch.
    pub after: usize,
}

impl UseCountDelta {
    /// Signed count change (`after as i64 - before as i64`).
    pub fn change(self) -> i64 {
        self.after as i64 - self.before as i64
    }
}

/// Accurate result of a committed batch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BatchReplaceReport {
    /// One record per request entry, in request order, using pre-request
    /// values for `old`.
    pub changes: Vec<SiteChange>,
    /// Total use-site counts in the pre-request IR, keyed by value.
    pub use_counts_before: BTreeMap<ValueId, usize>,
    /// Total use-site counts in the committed IR, keyed by value.
    pub use_counts_after: BTreeMap<ValueId, usize>,
    /// Values whose total use count moved, with before/after counts.
    pub count_deltas: BTreeMap<ValueId, UseCountDelta>,
}

impl BatchReplaceReport {
    /// Number of sites whose referenced value actually changed.
    pub fn replaced_sites(&self) -> usize {
        self.changes
            .iter()
            .filter(|change| change.is_change())
            .count()
    }

    /// Whether the batch committed at least one real value change.
    pub fn changed(&self) -> bool {
        self.replaced_sites() > 0
    }

    /// The change record for request entry `index`.
    pub fn change_at(&self, request_index: usize) -> Option<&SiteChange> {
        self.changes.get(request_index)
    }

    /// The change record for a particular site (first matching entry).
    pub fn change_for_site(&self, site: &UseSite) -> Option<&SiteChange> {
        self.changes.iter().find(|change| &change.site == site)
    }

    /// The use-count delta for `value`, if its count moved.
    pub fn delta_for(&self, value: ValueId) -> Option<UseCountDelta> {
        self.count_deltas.get(&value).copied()
    }
}

/// A [`Pass`] that applies a fixed [`BatchReplaceRequest`] as one transaction.
///
/// This lets a site-explicit batch participate in a [`crate::rewrite::Pipeline`]:
/// the pipeline's post-pass verification (and optional differential compare)
/// observes the complete committed batch result.  A rejected request surfaces
/// as [`PassError::Rejected`] with every conflict position in the reason.
#[derive(Clone, Debug)]
pub struct BatchReplace {
    request: BatchReplaceRequest,
}

impl BatchReplace {
    /// Wrap an existing request as a pass.
    pub fn new(request: BatchReplaceRequest) -> Self {
        Self { request }
    }

    /// Build the pass from raw site edits.
    pub fn edits(edits: Vec<SiteReplacement>) -> Self {
        Self::new(BatchReplaceRequest::new(edits))
    }

    /// Build the pass from `(site, new_value)` pairs.
    pub fn from_pairs(pairs: Vec<(UseSite, ValueId)>) -> Self {
        Self::new(BatchReplaceRequest::from_pairs(pairs))
    }

    /// The request carried by this pass.
    pub fn request(&self) -> &BatchReplaceRequest {
        &self.request
    }
}

impl Pass for BatchReplace {
    fn name(&self) -> &'static str {
        "batch-use-replace"
    }

    fn run(&self, function: &mut Function, context: &mut PassContext) -> Result<bool, PassError> {
        let report = replace_uses_at_sites(function, &self.request).map_err(|error| {
            PassError::Rejected {
                pass: self.name().into(),
                reason: error.to_string(),
            }
        })?;
        let moved = report.replaced_sites();
        if moved > 0 {
            context.increment("batch_use_sites_replaced", moved as u64);
            context.record(
                &function.name,
                self.name(),
                format!("replaced {moved} use site(s) in one atomic batch"),
            );
        }
        Ok(moved > 0)
    }
}

/// Apply `request` to `function` atomically.
///
/// On conflict the function is untouched and [`BatchReplaceError::Conflicts`]
/// lists every conflicting entry.  On success the function holds exactly the
/// requested direct writes and the returned report describes the changes.
pub fn replace_uses_at_sites(
    function: &mut Function,
    request: &BatchReplaceRequest,
) -> Result<BatchReplaceReport, BatchReplaceError> {
    // Counts and the availability graph are snapshots of the PRE-request IR.
    let before_uses = collect_uses(function);
    let use_counts_before: BTreeMap<ValueId, usize> = before_uses
        .iter()
        .map(|(value, sites)| (*value, sites.len()))
        .collect();

    let cfg = ControlFlowGraph::new(function);
    let dominators = DominatorTree::compute(&cfg);
    let definitions = collect_definitions(function);

    let mut conflicts: Vec<BatchConflict> = Vec::new();

    // A site may appear at most once with one intended target.  Identical
    // duplicate entries are harmless (the direct write is idempotent);
    // conflicting duplicates are an ambiguous batch and reported at every
    // owning entry.
    let mut site_owners: BTreeMap<UseSite, Vec<usize>> = BTreeMap::new();
    for (index, edit) in request.edits.iter().enumerate() {
        site_owners
            .entry(edit.site.clone())
            .or_default()
            .push(index);
    }
    for (site, owners) in &site_owners {
        if owners.len() > 1 {
            let distinct_targets: BTreeMap<ValueId, ()> = owners
                .iter()
                .map(|index| (request.edits[*index].replacement, ()))
                .collect();
            if distinct_targets.len() > 1 {
                for index in owners {
                    conflicts.push(BatchConflict::new(
                        *index,
                        site.clone(),
                        BatchConflictKind::DuplicateSite,
                        format!(
                            "site {} is named by {} request entries with different replacement values",
                            describe_site(site),
                            owners.len()
                        ),
                    ));
                }
            }
        }
    }

    let mut planned: Vec<PlannedEdit> = Vec::with_capacity(request.edits.len());
    for (index, edit) in request.edits.iter().enumerate() {
        let Some((old, slot_type, point)) =
            resolve_site(function, &edit.site, index, &mut conflicts)
        else {
            continue;
        };

        if let Some(expected) = edit.expected {
            if expected != old {
                conflicts.push(BatchConflict::new(
                    index,
                    edit.site.clone(),
                    BatchConflictKind::StaleSource,
                    format!(
                        "site {} currently holds {} but the request expected {}",
                        describe_site(&edit.site),
                        old,
                        expected
                    ),
                ));
            }
        }

        let Some(target) = definitions.get(&edit.replacement).copied() else {
            conflicts.push(BatchConflict::new(
                index,
                edit.site.clone(),
                BatchConflictKind::UndefinedValue,
                format!(
                    "replacement {} is not defined in function `{}`",
                    edit.replacement, function.name
                ),
            ));
            continue;
        };

        if !is_available(&dominators, target, point) {
            conflicts.push(BatchConflict::new(
                index,
                edit.site.clone(),
                BatchConflictKind::Unavailable,
                format!(
                    "{} is defined at {} but is not available at {}",
                    edit.replacement,
                    describe_definition(target),
                    describe_point(point)
                ),
            ));
        }

        if let Some(slot_type) = slot_type {
            if target.ty != slot_type {
                conflicts.push(BatchConflict::new(
                    index,
                    edit.site.clone(),
                    BatchConflictKind::TypeMismatch,
                    format!(
                        "slot at {} expects {} but replacement {} has type {}",
                        describe_site(&edit.site),
                        slot_type,
                        edit.replacement,
                        target.ty
                    ),
                ));
            }
        }

        planned.push(PlannedEdit {
            index,
            site: edit.site.clone(),
            old,
            replacement: edit.replacement,
        });
    }

    if !conflicts.is_empty() {
        conflicts.sort_by(|left, right| {
            left.request_index
                .cmp(&right.request_index)
                .then_with(|| left.kind.cmp(&right.kind))
        });
        conflicts.dedup();
        return Err(BatchReplaceError::Conflicts(conflicts));
    }

    // Commit phase: direct writes only.  No mapping is resolved or chained,
    // so swaps and cycles land exactly as requested under pre-request names.
    for plan in &planned {
        write_site(function, &plan.site, plan.replacement);
    }

    let after_uses = collect_uses(function);
    let use_counts_after: BTreeMap<ValueId, usize> = after_uses
        .iter()
        .map(|(value, sites)| (*value, sites.len()))
        .collect();

    let mut count_deltas = BTreeMap::new();
    for (value, before) in &use_counts_before {
        let after = use_counts_after.get(value).copied().unwrap_or(0);
        if after != *before {
            count_deltas.insert(
                *value,
                UseCountDelta {
                    before: *before,
                    after,
                },
            );
        }
    }
    for (value, after) in &use_counts_after {
        if !use_counts_before.contains_key(value) {
            count_deltas.insert(
                *value,
                UseCountDelta {
                    before: 0,
                    after: *after,
                },
            );
        }
    }

    let changes = planned
        .into_iter()
        .map(|plan| SiteChange {
            request_index: plan.index,
            site: plan.site,
            old: plan.old,
            new: plan.replacement,
        })
        .collect();

    Ok(BatchReplaceReport {
        changes,
        use_counts_before,
        use_counts_after,
        count_deltas,
    })
}

/// Convenience entry point: apply raw [`SiteReplacement`] edits.
pub fn batch_replace_edits(
    function: &mut Function,
    edits: Vec<SiteReplacement>,
) -> Result<BatchReplaceReport, BatchReplaceError> {
    replace_uses_at_sites(function, &BatchReplaceRequest::new(edits))
}

/// Apply a one-hop value map to exactly the named sites.
///
/// For each site the current pre-request value is read and looked up in
/// `mapping`; the site is rewritten to the mapped target.  The map is never
/// chained: if `mapping` contains a swap or cycle (`%a -> %b`, `%b -> %a`),
/// each site gets the direct image of its own pre-request value.  A site whose
/// current value is absent from the map is a [`BatchConflictKind::StaleSource`]
/// conflict and the whole batch is rejected.
pub fn replace_mapped_sites(
    function: &mut Function,
    sites: &[UseSite],
    mapping: &BTreeMap<ValueId, ValueId>,
) -> Result<BatchReplaceReport, BatchReplaceError> {
    let mut edits = Vec::with_capacity(sites.len());
    for site in sites {
        let Some(old) = site.read(function) else {
            // Position indices are stale; the main transaction resolves the
            // site again and reports the precise index conflict.  The
            // placeholder target is never committed because resolution fails.
            edits.push(SiteReplacement::new(site.clone(), ValueId(u32::MAX)));
            continue;
        };
        let Some(target) = mapping.get(&old).copied() else {
            return Err(BatchReplaceError::Conflicts(vec![BatchConflict::new(
                edits.len(),
                site.clone(),
                BatchConflictKind::StaleSource,
                format!(
                    "site {} uses {} which has no entry in the replacement map",
                    describe_site(site),
                    old
                ),
            )]));
        };
        edits.push(SiteReplacement {
            site: site.clone(),
            replacement: target,
            expected: Some(old),
        });
    }
    replace_uses_at_sites(function, &BatchReplaceRequest::new(edits))
}

/// Apply `(site, new_value)` pairs directly.
pub fn replace_site_pairs(
    function: &mut Function,
    pairs: &[(UseSite, ValueId)],
) -> Result<BatchReplaceReport, BatchReplaceError> {
    let request = BatchReplaceRequest::from_pairs(pairs.to_vec());
    replace_uses_at_sites(function, &request)
}

impl Function {
    /// Atomically apply a batch of site-explicit replacements; see
    /// [`replace_uses_at_sites`] for the full contract.
    pub fn replace_uses_at_sites(
        &mut self,
        request: &BatchReplaceRequest,
    ) -> Result<BatchReplaceReport, BatchReplaceError> {
        replace_uses_at_sites(self, request)
    }
}

#[derive(Clone, Copy, Debug)]
struct DefinitionInfo {
    /// `None` for function parameters (available everywhere).
    block: Option<BlockId>,
    /// Verifier-style definition order: parameters and phi results are 0;
    /// instruction result at index `i` is `i + 1`.
    order: usize,
    ty: Type,
}

#[derive(Clone, Debug)]
struct PlannedEdit {
    index: usize,
    site: UseSite,
    old: ValueId,
    replacement: ValueId,
}

/// The exact program point at which a site reads its operand.
#[derive(Clone, Copy, Debug)]
enum UsePoint {
    /// Operand of instruction `index` (0-based) in a block.
    Instruction { block: BlockId, index: usize },
    /// Operand of a block terminator.
    Terminator { block: BlockId },
    /// Value read on the edge `predecessor -> phi_block` (the phi incoming
    /// slot lives in the target phi but is evaluated in the predecessor).
    PhiEdge { predecessor: BlockId },
}

fn collect_definitions(function: &Function) -> BTreeMap<ValueId, DefinitionInfo> {
    let mut definitions = BTreeMap::new();
    for parameter in &function.parameters {
        definitions.insert(
            parameter.value,
            DefinitionInfo {
                block: None,
                order: 0,
                ty: parameter.ty,
            },
        );
    }
    for block in &function.blocks {
        for phi in &block.phis {
            definitions.insert(
                phi.result,
                DefinitionInfo {
                    block: Some(block.id),
                    order: 0,
                    ty: phi.ty,
                },
            );
        }
        for (index, instruction) in block.instructions.iter().enumerate() {
            if let Some(result) = instruction.result {
                definitions.insert(
                    result,
                    DefinitionInfo {
                        block: Some(block.id),
                        order: index + 1,
                        ty: instruction.ty,
                    },
                );
            }
        }
    }
    definitions
}

/// Resolve a requested site to its current value, the slot's expected type
/// (when the opcode rules constrain it), and the availability point.  Pushes
/// a precise conflict and returns `None` when the position does not resolve.
fn resolve_site(
    function: &Function,
    site: &UseSite,
    request_index: usize,
    conflicts: &mut Vec<BatchConflict>,
) -> Option<(ValueId, Option<Type>, UsePoint)> {
    match site {
        UseSite::Phi {
            block: block_id,
            phi: phi_index,
            incoming: incoming_index,
        } => {
            let Some(block) = function.block(*block_id) else {
                conflicts.push(BatchConflict::new(
                    request_index,
                    site.clone(),
                    BatchConflictKind::UnknownBlock,
                    format!("block {} does not exist", block_id),
                ));
                return None;
            };
            let Some(phi) = block.phis.get(*phi_index) else {
                conflicts.push(BatchConflict::new(
                    request_index,
                    site.clone(),
                    BatchConflictKind::InvalidPhi,
                    format!(
                        "block {} has {} phi(s); phi index {} is out of range",
                        block_id,
                        block.phis.len(),
                        phi_index
                    ),
                ));
                return None;
            };
            let Some(incoming) = phi.incoming.get(*incoming_index) else {
                conflicts.push(BatchConflict::new(
                    request_index,
                    site.clone(),
                    BatchConflictKind::InvalidIncoming,
                    format!(
                        "phi {} in block {} has {} incoming edge(s); incoming index {} is out of range",
                        phi.result,
                        block_id,
                        phi.incoming.len(),
                        incoming_index
                    ),
                ));
                return None;
            };
            Some((
                incoming.value,
                Some(phi.ty),
                UsePoint::PhiEdge {
                    predecessor: incoming.predecessor,
                },
            ))
        }
        UseSite::Instruction {
            block: block_id,
            instruction: instruction_index,
            operand: operand_index,
        } => {
            let Some(block) = function.block(*block_id) else {
                conflicts.push(BatchConflict::new(
                    request_index,
                    site.clone(),
                    BatchConflictKind::UnknownBlock,
                    format!("block {} does not exist", block_id),
                ));
                return None;
            };
            let Some(instruction) = block.instructions.get(*instruction_index) else {
                conflicts.push(BatchConflict::new(
                    request_index,
                    site.clone(),
                    BatchConflictKind::InvalidInstruction,
                    format!(
                        "block {} has {} instruction(s); instruction index {} is out of range",
                        block_id,
                        block.instructions.len(),
                        instruction_index
                    ),
                ));
                return None;
            };
            let operands = instruction.opcode.operands();
            let Some(value) = operands.get(*operand_index).copied() else {
                conflicts.push(BatchConflict::new(
                    request_index,
                    site.clone(),
                    BatchConflictKind::InvalidOperand,
                    format!(
                        "instruction #{} in block {} ({}) has {} operand(s); operand index {} is out of range",
                        instruction_index,
                        block_id,
                        opcode_name(&instruction.opcode),
                        operands.len(),
                        operand_index
                    ),
                ));
                return None;
            };
            let slot_type =
                instruction_operand_type(&instruction.opcode, *operand_index, instruction.ty);
            Some((
                value,
                slot_type,
                UsePoint::Instruction {
                    block: *block_id,
                    index: *instruction_index,
                },
            ))
        }
        UseSite::Terminator {
            block: block_id,
            operand: operand_index,
        } => {
            let Some(block) = function.block(*block_id) else {
                conflicts.push(BatchConflict::new(
                    request_index,
                    site.clone(),
                    BatchConflictKind::UnknownBlock,
                    format!("block {} does not exist", block_id),
                ));
                return None;
            };
            let operands = block.terminator.operands();
            let Some(value) = operands.get(*operand_index).copied() else {
                conflicts.push(BatchConflict::new(
                    request_index,
                    site.clone(),
                    BatchConflictKind::InvalidTerminatorOperand,
                    format!(
                        "terminator of block {} ({}) has {} operand(s); operand index {} is out of range",
                        block_id,
                        terminator_name(&block.terminator),
                        operands.len(),
                        operand_index
                    ),
                ));
                return None;
            };
            let slot_type =
                terminator_operand_type(&block.terminator, *operand_index, function.return_type);
            Some((value, slot_type, UsePoint::Terminator { block: *block_id }))
        }
    }
}

/// Availability rule mirroring [`crate::verify::verifier`]'s use checks.
fn is_available(dominators: &DominatorTree, definition: DefinitionInfo, point: UsePoint) -> bool {
    let Some(def_block) = definition.block else {
        // Function parameters dominate every point in the function.
        return true;
    };
    match point {
        UsePoint::Instruction {
            block: use_block,
            index,
        } => {
            if def_block == use_block {
                // Use order of instruction `index` is `index + 1`; a
                // definition at order `definition.order` must precede it.
                definition.order < index + 1
            } else {
                dominators.dominates(def_block, use_block)
            }
        }
        UsePoint::Terminator { block: use_block } => {
            if def_block == use_block {
                // Every phi/instruction in the block precedes its terminator.
                true
            } else {
                dominators.dominates(def_block, use_block)
            }
        }
        UsePoint::PhiEdge { predecessor } => dominators.dominates(def_block, predecessor),
    }
}

/// Write `value` at the exact site.  Indices were validated against the same
/// function snapshot and no structural mutation happens between validation and
/// commit, so the lookups cannot fail.
fn write_site(function: &mut Function, site: &UseSite, value: ValueId) {
    match site {
        UseSite::Phi {
            block,
            phi,
            incoming,
        } => {
            let block = function.block_mut(*block).expect("validated block");
            block.phis[*phi].incoming[*incoming].value = value;
        }
        UseSite::Instruction {
            block,
            instruction,
            operand,
        } => {
            let block = function.block_mut(*block).expect("validated block");
            let opcode = &mut block.instructions[*instruction].opcode;
            let applied = set_opcode_operand(opcode, *operand, value);
            debug_assert!(applied, "validated operand index");
        }
        UseSite::Terminator { block, operand } => {
            let block = function.block_mut(*block).expect("validated block");
            let applied = set_terminator_operand(&mut block.terminator, *operand, value);
            debug_assert!(applied, "validated operand index");
        }
    }
}

/// Mutate operand `index` of an opcode, using the same ordering as
/// [`Opcode::operands`].  Returns `false` if the index does not exist.
fn set_opcode_operand(opcode: &mut Opcode, index: usize, value: ValueId) -> bool {
    match opcode {
        Opcode::Const(_) | Opcode::Alloc { .. } => false,
        Opcode::Binary { lhs, rhs, .. } => match index {
            0 => {
                *lhs = value;
                true
            }
            1 => {
                *rhs = value;
                true
            }
            _ => false,
        },
        Opcode::Copy(target) | Opcode::Print(target) => {
            if index == 0 {
                *target = value;
                true
            } else {
                false
            }
        }
        Opcode::Select {
            condition,
            when_true,
            when_false,
        } => match index {
            0 => {
                *condition = value;
                true
            }
            1 => {
                *when_true = value;
                true
            }
            2 => {
                *when_false = value;
                true
            }
            _ => false,
        },
        Opcode::Load { address, .. } => {
            if index == 0 {
                *address = value;
                true
            } else {
                false
            }
        }
        Opcode::Store {
            address,
            value: stored,
            ..
        } => match index {
            0 => {
                *address = value;
                true
            }
            1 => {
                *stored = value;
                true
            }
            _ => false,
        },
        Opcode::Call { arguments, .. } => arguments
            .get_mut(index)
            .map(|argument| {
                *argument = value;
            })
            .is_some(),
        Opcode::Assert { condition, .. } => {
            if index == 0 {
                *condition = value;
                true
            } else {
                false
            }
        }
    }
}

/// Mutate operand `index` of a terminator, using the same ordering as
/// [`Terminator::operands`].
fn set_terminator_operand(terminator: &mut Terminator, index: usize, value: ValueId) -> bool {
    match terminator {
        Terminator::Branch { condition, .. } => {
            if index == 0 {
                *condition = value;
                true
            } else {
                false
            }
        }
        Terminator::Return(returned) => match (index, returned) {
            (0, Some(current)) => {
                *current = value;
                true
            }
            _ => false,
        },
        Terminator::Jump(_) | Terminator::Trap(_) => false,
    }
}

/// Expected type of an instruction operand slot, mirroring the verifier's
/// type rules.  `None` means the opcode does not constrain that slot.
fn instruction_operand_type(opcode: &Opcode, index: usize, result_type: Type) -> Option<Type> {
    match opcode {
        Opcode::Binary { .. } => Some(Type::I64),
        Opcode::Copy(_) | Opcode::Print(_) => None,
        Opcode::Select { .. } => match index {
            0 => Some(Type::I1),
            1 | 2 => Some(result_type),
            _ => None,
        },
        Opcode::Load { .. } => Some(Type::Ptr),
        Opcode::Store { .. } => match index {
            0 => Some(Type::Ptr),
            1 => Some(Type::I64),
            _ => None,
        },
        Opcode::Call { .. } => None,
        Opcode::Assert { .. } => Some(Type::I1),
        Opcode::Const(_) | Opcode::Alloc { .. } => None,
    }
}

/// Expected type of a terminator operand slot.  Resolution already proved
/// that `index` names an existing operand, so the terminator kind determines
/// the slot type.
fn terminator_operand_type(
    terminator: &Terminator,
    _index: usize,
    return_type: Type,
) -> Option<Type> {
    match terminator {
        Terminator::Branch { .. } => Some(Type::I1),
        Terminator::Return(_) => Some(return_type),
        Terminator::Jump(_) | Terminator::Trap(_) => None,
    }
}

fn describe_site(site: &UseSite) -> String {
    match site {
        UseSite::Phi {
            block,
            phi,
            incoming,
        } => {
            format!("phi#{phi}@block {block} incoming#{incoming}")
        }
        UseSite::Instruction {
            block,
            instruction,
            operand,
        } => {
            format!("instruction#{instruction}@block {block} operand#{operand}")
        }
        UseSite::Terminator { block, operand } => {
            format!("terminator@block {block} operand#{operand}")
        }
    }
}

fn describe_definition(definition: DefinitionInfo) -> String {
    match definition.block {
        None => "a function parameter".into(),
        Some(block) => format!("block {block} (order {})", definition.order),
    }
}

fn describe_point(point: UsePoint) -> String {
    match point {
        UsePoint::Instruction { block, index } => format!("instruction #{index} in block {block}"),
        UsePoint::Terminator { block } => format!("terminator of block {block}"),
        UsePoint::PhiEdge { predecessor } => format!("the incoming edge from block {predecessor}"),
    }
}

fn opcode_name(opcode: &Opcode) -> &'static str {
    match opcode {
        Opcode::Const(_) => "const",
        Opcode::Binary { .. } => "binary",
        Opcode::Copy(_) => "copy",
        Opcode::Select { .. } => "select",
        Opcode::Alloc { .. } => "alloc",
        Opcode::Load { .. } => "load",
        Opcode::Store { .. } => "store",
        Opcode::Call { .. } => "call",
        Opcode::Print(_) => "print",
        Opcode::Assert { .. } => "assert",
    }
}

fn terminator_name(terminator: &Terminator) -> &'static str {
    match terminator {
        Terminator::Jump(_) => "jump",
        Terminator::Branch { .. } => "branch",
        Terminator::Return(_) => "return",
        Terminator::Trap(_) => "trap",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn availability_matches_verifier_ordering() {
        // Hand-built snapshot: b0 defines %1 at instruction 0 and %2 at
        // instruction 1; b1 uses them.
        let source = r#"reflow 2
func main(%0:i64) -> i64 entry b0 {
  block b0 "e":
    %1:i64 = const 1
    %2:i64 = add %1, %0
    jump b1
  block b1 "u":
    %3:i64 = add %2, %1
    return %3
}
"#;
        let program = crate::parse::parse_program(source).expect("parses");
        let function = program.function("main").expect("main");
        let cfg = ControlFlowGraph::new(function);
        let dom = DominatorTree::compute(&cfg);
        let defs = collect_definitions(function);

        // %1 (instr 0, order 1) is available at instr 0 of b1? Cross-block:
        // b0 dominates b1 -> yes regardless of order.
        assert!(is_available(
            &dom,
            defs[&ValueId(1)],
            UsePoint::Instruction {
                block: BlockId(1),
                index: 0
            }
        ));
        // Same-block forward use of %2 at the instruction defining %2 itself
        // would be use-before-def; here %3 is index 0 in b1, so cross-block.
        assert!(is_available(
            &dom,
            defs[&ValueId(2)],
            UsePoint::Terminator { block: BlockId(0) }
        ));
        // Phi edge from b0: b0 definitions are available.
        assert!(is_available(
            &dom,
            defs[&ValueId(1)],
            UsePoint::PhiEdge {
                predecessor: BlockId(0)
            }
        ));
        // Parameter available everywhere.
        assert!(is_available(
            &dom,
            defs[&ValueId(0)],
            UsePoint::PhiEdge {
                predecessor: BlockId(1)
            }
        ));
    }
}
