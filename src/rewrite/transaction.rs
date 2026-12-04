//! Unified rewrite transactions.
//!
//! A [`RewriteTransaction`] is the single rollback boundary for a rewrite
//! unit.  It coordinates three kinds of state that must always commit or
//! roll back together:
//!
//! 1. the candidate [`Function`] (IR), mutated through journaled operations so
//!    that undo costs proportional to the edits instead of cloning the whole
//!    function per pass;
//! 2. the change records and counters held in [`PassContext`];
//! 3. any derived side indexes implementing [`DerivedIndex`] (CFG views,
//!    value-number tables, use-def maps, future auxiliary indexes), whose
//!    checkpoints are restored alongside the IR journal.
//!
//! Savepoints (see [`RewriteTransaction::checkpoint`] and
//! [`RewriteTransaction::run_nested`]) form a nesting stack: a nested pass
//! that fails undoes only the edits made inside its own savepoint.  The outer
//! transaction stays alive with its earlier committed state intact.
//!
//! A transaction created with [`RewriteTransaction::new`] owns a private
//! candidate.  The candidate is not visible to anyone else until
//! [`RewriteTransaction::commit`] / [`RewriteTransaction::commit_into`]
//! publishes it, which is what lets the pipeline finish validation and
//! differential comparison before the caller observes the result.

use std::any::Any;
use std::collections::BTreeMap;

use crate::ir::{
    Block, BlockId, Function, Instruction, Opcode, Phi, PhiIncoming, Terminator, ValueId,
};

use super::{PassContext, PassError};

// ---------------------------------------------------------------------------
// Derived indexes
// ---------------------------------------------------------------------------

/// A derived side index that participates in a rewrite transaction.
///
/// Implementors mirror state derived from the IR (control-flow graphs,
/// dominance/numbering tables, use-def maps, ...).  The transaction takes an
/// opaque checkpoint at every savepoint and calls [`DerivedIndex::restore`]
/// when that savepoint is rolled back, so an index can never be left holding
/// state for IR that was undone.
///
/// For indexes that already implement [`Clone`], the [`CloneIndex`] adapter
/// (or [`RewriteTransaction::register_clone_index`]) provides the boilerplate.
pub trait DerivedIndex: Any {
    /// Stable name used in diagnostics and reports.
    fn name(&self) -> &str;
    /// Capture the index state at the current savepoint.
    fn checkpoint(&self) -> Box<dyn Any>;
    /// Restore a checkpoint produced by [`DerivedIndex::checkpoint`].
    fn restore(&mut self, checkpoint: &dyn Any);
    /// Type-erased access for typed lookup via
    /// [`RewriteTransaction::index`].
    fn as_any(&self) -> &dyn Any;
    /// Mutable type-erased access for typed lookup via
    /// [`RewriteTransaction::index_mut`].
    fn as_any_mut(&mut self) -> &mut dyn Any;
}

/// Adapter that treats any `Clone`-able derived index as a transaction
/// participant: checkpoints are cheap full clones of the side table (which is
/// normally far smaller than the IR function).
#[derive(Clone, Debug)]
pub struct CloneIndex<T: Clone + Any> {
    pub inner: T,
    label: String,
}

impl<T: Clone + Any> CloneIndex<T> {
    pub fn new(index: T) -> Self {
        Self {
            inner: index,
            label: std::any::type_name::<T>().to_string(),
        }
    }
    pub fn named(index: T, name: impl Into<String>) -> Self {
        Self {
            inner: index,
            label: name.into(),
        }
    }
}

impl<T: Clone + Any> DerivedIndex for CloneIndex<T> {
    fn name(&self) -> &str {
        &self.label
    }
    fn checkpoint(&self) -> Box<dyn Any> {
        Box::new(self.inner.clone())
    }
    fn restore(&mut self, checkpoint: &dyn Any) {
        if let Some(snapshot) = checkpoint.downcast_ref::<T>() {
            self.inner = snapshot.clone();
        }
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[derive(Default)]
struct IndexRegistry {
    slots: Vec<IndexSlot>,
}

struct IndexSlot {
    name: String,
    index: Box<dyn DerivedIndex>,
}

impl IndexRegistry {
    fn register(&mut self, index: Box<dyn DerivedIndex>) -> usize {
        let name = index.name().to_string();
        let slot = IndexSlot { name, index };
        let id = self.slots.len();
        self.slots.push(slot);
        id
    }

    fn checkpoint_all(&self) -> Vec<Box<dyn Any>> {
        self.slots
            .iter()
            .map(|slot| slot.index.checkpoint())
            .collect()
    }

    fn restore_all(&mut self, checkpoints: &[Box<dyn Any>]) {
        for (slot, checkpoint) in self.slots.iter_mut().zip(checkpoints.iter()) {
            slot.index.restore(checkpoint.as_ref());
        }
    }

    fn get<T: Any>(&self) -> Option<&T> {
        self.slots
            .iter()
            .filter_map(|slot| slot.index.as_any().downcast_ref::<T>())
            .next()
    }

    fn get_mut<T: Any>(&mut self) -> Option<&mut T> {
        self.slots
            .iter_mut()
            .filter_map(|slot| slot.index.as_any_mut().downcast_mut::<T>())
            .next()
    }

    fn names(&self) -> Vec<String> {
        self.slots.iter().map(|slot| slot.name.clone()).collect()
    }

    /// Drop index slots registered after `len` (used when a savepoint that
    /// introduced an index is rolled back).
    fn truncate(&mut self, len: usize) {
        self.slots.truncate(len);
    }

    fn into_slots(self) -> Vec<Box<dyn DerivedIndex>> {
        self.slots.into_iter().map(|slot| slot.index).collect()
    }
}

// ---------------------------------------------------------------------------
// IR undo journal
// ---------------------------------------------------------------------------

/// Locates one mutable `ValueId` field inside the IR.  Sites are captured at
/// journal time and replayed in reverse journal order during rollback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OperandField {
    BinaryLhs,
    BinaryRhs,
    Copy,
    Print,
    SelectCondition,
    SelectTrue,
    SelectFalse,
    LoadAddress,
    StoreAddress,
    StoreValue,
    CallArgument(usize),
    AssertCondition,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TermField {
    BranchCondition,
    ReturnValue,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OperandSite {
    PhiIncoming {
        block: BlockId,
        phi: usize,
        incoming: usize,
    },
    Instruction {
        block: BlockId,
        instruction: usize,
        field: OperandField,
    },
    Terminator {
        block: BlockId,
        field: TermField,
    },
}

fn set_operand_field(opcode: &mut Opcode, field: OperandField, value: ValueId) {
    match (opcode, field) {
        (Opcode::Binary { lhs, .. }, OperandField::BinaryLhs) => *lhs = value,
        (Opcode::Binary { rhs, .. }, OperandField::BinaryRhs) => *rhs = value,
        (Opcode::Copy(target), OperandField::Copy)
        | (Opcode::Print(target), OperandField::Print) => {
            *target = value;
        }
        (Opcode::Select { condition, .. }, OperandField::SelectCondition) => *condition = value,
        (Opcode::Select { when_true, .. }, OperandField::SelectTrue) => *when_true = value,
        (Opcode::Select { when_false, .. }, OperandField::SelectFalse) => *when_false = value,
        (Opcode::Load { address, .. }, OperandField::LoadAddress) => *address = value,
        (Opcode::Store { address, .. }, OperandField::StoreAddress) => *address = value,
        (Opcode::Store { value: stored, .. }, OperandField::StoreValue) => *stored = value,
        (Opcode::Call { arguments, .. }, OperandField::CallArgument(index)) => {
            if let Some(argument) = arguments.get_mut(index) {
                *argument = value;
            }
        }
        (Opcode::Assert { condition, .. }, OperandField::AssertCondition) => *condition = value,
        _ => {}
    }
}

fn set_term_field(terminator: &mut Terminator, field: TermField, value: ValueId) {
    match (terminator, field) {
        (Terminator::Branch { condition, .. }, TermField::BranchCondition) => *condition = value,
        (Terminator::Return(Some(target)), TermField::ReturnValue) => *target = value,
        _ => {}
    }
}

fn restore_site(function: &mut Function, site: OperandSite, old: ValueId) {
    match site {
        OperandSite::PhiIncoming {
            block,
            phi,
            incoming,
        } => {
            if let Some(block) = function.block_mut(block) {
                if let Some(phi) = block.phis.get_mut(phi) {
                    if let Some(incoming) = phi.incoming.get_mut(incoming) {
                        incoming.value = old;
                    }
                }
            }
        }
        OperandSite::Instruction {
            block,
            instruction,
            field,
        } => {
            if let Some(block) = function.block_mut(block) {
                if let Some(instruction) = block.instructions.get_mut(instruction) {
                    set_operand_field(&mut instruction.opcode, field, old);
                }
            }
        }
        OperandSite::Terminator { block, field } => {
            if let Some(block) = function.block_mut(block) {
                set_term_field(&mut block.terminator, field, old);
            }
        }
    }
}

/// One inverse action in the undo log.  Entries are popped LIFO when a
/// savepoint is rolled back.
enum JournalEntry {
    /// An instruction opcode was replaced; restores the previous opcode.
    Opcode {
        block: BlockId,
        at: usize,
        old: Opcode,
    },
    /// A block terminator was replaced.
    Terminator { block: BlockId, old: Terminator },
    /// Operand references were rewritten; restores every captured old value.
    OperandRewrites {
        changes: Vec<(OperandSite, ValueId)>,
    },
    /// Instructions were removed; reinserts them at their original positions.
    InstructionsRemoved {
        block: BlockId,
        removed: Vec<(usize, Instruction)>,
    },
    /// Phi nodes were removed.
    PhisRemoved {
        block: BlockId,
        removed: Vec<(usize, Phi)>,
    },
    /// Blocks were removed.
    BlocksRemoved { removed: Vec<(usize, Block)> },
    /// A phi's incoming list was replaced.
    PhiIncomingReplaced {
        block: BlockId,
        phi: usize,
        old: Vec<PhiIncoming>,
    },
    /// Escape hatch for mutation patterns without a dedicated journaled method.
    CustomUndo(Box<dyn FnOnce(&mut Function)>),
}

impl JournalEntry {
    fn undo(self, function: &mut Function) {
        match self {
            JournalEntry::Opcode { block, at, old } => {
                if let Some(block) = function.block_mut(block) {
                    if let Some(instruction) = block.instructions.get_mut(at) {
                        instruction.opcode = old;
                    }
                }
            }
            JournalEntry::Terminator { block, old } => {
                if let Some(block) = function.block_mut(block) {
                    block.terminator = old;
                }
            }
            JournalEntry::OperandRewrites { changes } => {
                for (site, old) in changes {
                    restore_site(function, site, old);
                }
            }
            JournalEntry::InstructionsRemoved { block, removed } => {
                if let Some(block) = function.block_mut(block) {
                    for (position, instruction) in removed.into_iter().rev() {
                        block.instructions.insert(position, instruction);
                    }
                }
            }
            JournalEntry::PhisRemoved { block, removed } => {
                if let Some(block) = function.block_mut(block) {
                    for (position, phi) in removed.into_iter().rev() {
                        block.phis.insert(position, phi);
                    }
                }
            }
            JournalEntry::BlocksRemoved { removed } => {
                for (position, block) in removed.into_iter().rev() {
                    function.blocks.insert(position, block);
                }
            }
            JournalEntry::PhiIncomingReplaced { block, phi, old } => {
                if let Some(block) = function.block_mut(block) {
                    if let Some(phi) = block.phis.get_mut(phi) {
                        phi.incoming = old;
                    }
                }
            }
            JournalEntry::CustomUndo(undo) => undo(function),
        }
    }
}

fn resolve_value(mut value: ValueId, replacements: &BTreeMap<ValueId, ValueId>) -> ValueId {
    let mut steps = 0usize;
    while let Some(next) = replacements.get(&value) {
        if *next == value || steps > replacements.len() {
            break;
        }
        value = *next;
        steps += 1;
    }
    value
}

fn rewrite_recorded(
    site: OperandSite,
    current: &mut ValueId,
    replacements: &BTreeMap<ValueId, ValueId>,
    changes: &mut Vec<(OperandSite, ValueId)>,
) {
    let old = *current;
    let new = resolve_value(old, replacements);
    if new != old {
        changes.push((site, old));
        *current = new;
    }
}

/// Apply operand replacement while recording every changed site for undo.
fn rewrite_operands_journaled(
    function: &mut Function,
    replacements: &BTreeMap<ValueId, ValueId>,
    journal: &mut Vec<JournalEntry>,
) {
    let mut changes = Vec::new();
    for block in &mut function.blocks {
        let block_id = block.id;
        for (phi_index, phi) in block.phis.iter_mut().enumerate() {
            for (incoming_index, incoming) in phi.incoming.iter_mut().enumerate() {
                rewrite_recorded(
                    OperandSite::PhiIncoming {
                        block: block_id,
                        phi: phi_index,
                        incoming: incoming_index,
                    },
                    &mut incoming.value,
                    replacements,
                    &mut changes,
                );
            }
        }
        for (instruction_index, instruction) in block.instructions.iter_mut().enumerate() {
            let site = |field: OperandField| OperandSite::Instruction {
                block: block_id,
                instruction: instruction_index,
                field,
            };
            match &mut instruction.opcode {
                Opcode::Const(_) | Opcode::Alloc { .. } => {}
                Opcode::Binary { lhs, rhs, .. } => {
                    rewrite_recorded(
                        site(OperandField::BinaryLhs),
                        lhs,
                        replacements,
                        &mut changes,
                    );
                    rewrite_recorded(
                        site(OperandField::BinaryRhs),
                        rhs,
                        replacements,
                        &mut changes,
                    );
                }
                Opcode::Copy(value) => {
                    rewrite_recorded(site(OperandField::Copy), value, replacements, &mut changes);
                }
                Opcode::Print(value) => {
                    rewrite_recorded(site(OperandField::Print), value, replacements, &mut changes);
                }
                Opcode::Select {
                    condition,
                    when_true,
                    when_false,
                } => {
                    rewrite_recorded(
                        site(OperandField::SelectCondition),
                        condition,
                        replacements,
                        &mut changes,
                    );
                    rewrite_recorded(
                        site(OperandField::SelectTrue),
                        when_true,
                        replacements,
                        &mut changes,
                    );
                    rewrite_recorded(
                        site(OperandField::SelectFalse),
                        when_false,
                        replacements,
                        &mut changes,
                    );
                }
                Opcode::Load { address, .. } => {
                    rewrite_recorded(
                        site(OperandField::LoadAddress),
                        address,
                        replacements,
                        &mut changes,
                    );
                }
                Opcode::Store { address, value, .. } => {
                    rewrite_recorded(
                        site(OperandField::StoreAddress),
                        address,
                        replacements,
                        &mut changes,
                    );
                    rewrite_recorded(
                        site(OperandField::StoreValue),
                        value,
                        replacements,
                        &mut changes,
                    );
                }
                Opcode::Call { arguments, .. } => {
                    for (index, argument) in arguments.iter_mut().enumerate() {
                        rewrite_recorded(
                            site(OperandField::CallArgument(index)),
                            argument,
                            replacements,
                            &mut changes,
                        );
                    }
                }
                Opcode::Assert { condition, .. } => {
                    rewrite_recorded(
                        site(OperandField::AssertCondition),
                        condition,
                        replacements,
                        &mut changes,
                    );
                }
            }
        }
        match &mut block.terminator {
            Terminator::Branch { condition, .. } => {
                rewrite_recorded(
                    OperandSite::Terminator {
                        block: block_id,
                        field: TermField::BranchCondition,
                    },
                    condition,
                    replacements,
                    &mut changes,
                );
            }
            Terminator::Return(Some(value)) => {
                rewrite_recorded(
                    OperandSite::Terminator {
                        block: block_id,
                        field: TermField::ReturnValue,
                    },
                    value,
                    replacements,
                    &mut changes,
                );
            }
            _ => {}
        }
    }
    if !changes.is_empty() {
        journal.push(JournalEntry::OperandRewrites { changes });
    }
}

// ---------------------------------------------------------------------------
// Savepoints
// ---------------------------------------------------------------------------

/// An opaque rollback marker for a nested rewrite unit.
///
/// Create one with [`RewriteTransaction::checkpoint`] (journaled path) or
/// [`RewriteTransaction::checkpoint_full`] (legacy raw-mutation path), then
/// either [`Checkpoint::rollback`] or [`Checkpoint::commit`].  The type is also
/// exported as [`Savepoint`] for readers who prefer that name.
pub struct Checkpoint {
    name: String,
    ir_len: usize,
    changes_len: usize,
    index_count: usize,
    counters: BTreeMap<String, u64>,
    indexes: Vec<Box<dyn Any>>,
    ir_snapshot: Option<Function>,
}

impl Checkpoint {
    /// Name of the unit this checkpoint guards (usually the pass name).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Number of change records present when the checkpoint was taken.
    pub fn changes_len(&self) -> usize {
        self.changes_len
    }

    /// Roll back every mutation covered by this checkpoint.
    pub fn rollback(self, tx: &mut RewriteTransaction<'_>) {
        tx.rollback_to(self);
    }

    /// Release the checkpoint; its edits become part of the enclosing unit.
    pub fn commit(self, tx: &mut RewriteTransaction<'_>) {
        tx.commit_checkpoint(self);
    }
}

/// Alias for [`Checkpoint`].
pub type Savepoint = Checkpoint;

/// The result of committing an owned transaction.
pub struct CommittedRewrite {
    /// The published candidate IR.
    pub function: Function,
    /// The unified change records and counters.
    pub context: PassContext,
    /// Registered derived indexes, returned to the caller for inspection or
    /// retention as the next generation of side tables.
    pub indexes: Vec<Box<dyn DerivedIndex>>,
}

// ---------------------------------------------------------------------------
// Transaction
// ---------------------------------------------------------------------------

enum IrTarget<'a> {
    Owned(Function),
    Borrowed(&'a mut Function),
}

impl IrTarget<'_> {
    fn get(&self) -> &Function {
        match self {
            IrTarget::Owned(function) => function,
            IrTarget::Borrowed(function) => function,
        }
    }

    fn get_mut(&mut self) -> &mut Function {
        match self {
            IrTarget::Owned(function) => function,
            IrTarget::Borrowed(function) => function,
        }
    }
}

/// A unified rewrite transaction bundling the candidate IR, the change log,
/// and registered derived indexes.
///
/// See the module docs for the commit/rollback contract and nesting rules.
pub struct RewriteTransaction<'a> {
    ir: IrTarget<'a>,
    context: PassContext,
    journal: Vec<JournalEntry>,
    indexes: IndexRegistry,
}

impl RewriteTransaction<'static> {
    /// Start a transaction that owns its candidate.  The function is moved in
    /// and stays private until [`commit`](Self::commit).
    pub fn new(function: Function) -> Self {
        Self {
            ir: IrTarget::Owned(function),
            context: PassContext::default(),
            journal: Vec::new(),
            indexes: IndexRegistry::default(),
        }
    }

    /// Start an owned transaction from a shared reference by cloning once.
    /// This is the single candidate clone for a whole staged rewrite; unlike
    /// the legacy per-pass cloning, savepoints do not clone the IR.
    pub fn stage(function: &Function) -> Self {
        Self::new(function.clone())
    }
}

impl<'a> RewriteTransaction<'a> {
    /// Start a transaction over a caller-owned function borrowed mutably.
    /// Journaled mutations are applied in place and can be undone to any
    /// checkpoint without cloning the function.
    pub fn borrow(function: &'a mut Function) -> Self {
        Self {
            ir: IrTarget::Borrowed(function),
            context: PassContext::default(),
            journal: Vec::new(),
            indexes: IndexRegistry::default(),
        }
    }

    // -- candidate and records ------------------------------------------------

    /// The current candidate IR (includes all committed-within-this-tx edits).
    pub fn function(&self) -> &Function {
        self.ir.get()
    }

    /// Alias for [`RewriteTransaction::function`], emphasizing the staged
    /// candidate.
    pub fn candidate(&self) -> &Function {
        self.function()
    }

    /// Mutable access to the candidate IR.  Prefer the journaled mutators
    /// ([`RewriteTransaction::replace_opcode`],
    /// [`RewriteTransaction::retain_instructions`], ...) so savepoint
    /// rollback can undo the edit.  Raw edits through this escape hatch are
    /// only reversible via a full snapshot checkpoint
    /// ([`RewriteTransaction::checkpoint_full`]).
    pub fn function_mut(&mut self) -> &mut Function {
        self.ir.get_mut()
    }

    /// The unified change-record context (changes + counters).
    pub fn context(&self) -> &PassContext {
        &self.context
    }

    /// Mutable change-record context.
    pub fn context_mut(&mut self) -> &mut PassContext {
        &mut self.context
    }

    /// Disjoint mutable access to the IR and the change records, used by
    /// legacy [`super::Pass`] adapters that need both at once.
    pub fn inputs(&mut self) -> (&mut Function, &mut PassContext) {
        (self.ir.get_mut(), &mut self.context)
    }

    /// Append a change record.
    pub fn record(&mut self, function: &str, pass: &str, summary: impl Into<String>) {
        self.context.record(function, pass, summary);
    }

    /// Append a change record naming the transaction's current function.
    pub fn record_here(&mut self, pass: &str, summary: impl Into<String>) {
        let function = self.function().name.clone();
        self.context.record(&function, pass, summary);
    }

    /// Add to a counter (rolled back with checkpoint restoration).
    pub fn increment(&mut self, name: &str, amount: u64) {
        self.context.increment(name, amount);
    }

    // -- derived indexes ------------------------------------------------------

    /// Register a derived index; it will be checkpointed and restored together
    /// with the IR and records at every rollback.  Returns the slot id.
    pub fn register_index<I: DerivedIndex + 'static>(&mut self, index: I) -> usize {
        self.indexes.register(Box::new(index))
    }

    /// Register a `Clone`-able derived index with automatic clone checkpoints.
    pub fn register_clone_index<T: Clone + Any + 'static>(&mut self, index: T) -> usize {
        self.register_index(CloneIndex::new(index))
    }

    /// Look up a registered index by concrete type.
    pub fn index<I: Any>(&self) -> Option<&I> {
        self.indexes.get::<I>()
    }

    /// Look up a registered index mutably by concrete type.
    pub fn index_mut<I: Any>(&mut self) -> Option<&mut I> {
        self.indexes.get_mut::<I>()
    }

    /// Names of all registered derived indexes, in registration order.
    pub fn index_names(&self) -> Vec<String> {
        self.indexes.names()
    }

    // -- savepoints and nesting ------------------------------------------------

    /// Take a lightweight savepoint: an IR journal marker plus change/counter
    /// and index checkpoints.  IR rollback replays the undo log LIFO.
    pub fn checkpoint(&mut self, name: impl Into<String>) -> Checkpoint {
        Checkpoint {
            name: name.into(),
            ir_len: self.journal.len(),
            changes_len: self.context.changes.len(),
            index_count: self.indexes.slots.len(),
            counters: self.context.counters.clone(),
            indexes: self.indexes.checkpoint_all(),
            ir_snapshot: None,
        }
    }

    /// Take a savepoint that additionally captures a full clone of the IR.
    /// Use this around legacy passes that mutate `&mut Function` directly
    /// and therefore cannot be journaled.
    pub fn checkpoint_full(&mut self, name: impl Into<String>) -> Checkpoint {
        let mut checkpoint = self.checkpoint(name);
        checkpoint.ir_snapshot = Some(self.function().clone());
        checkpoint
    }

    /// Roll the transaction back to a checkpoint, undoing exactly the edits
    /// made after it.
    pub fn rollback_to(&mut self, checkpoint: Checkpoint) {
        if let Some(snapshot) = checkpoint.ir_snapshot {
            // Legacy raw-mutation boundary: the snapshot is authoritative.
            *self.ir.get_mut() = snapshot;
            self.journal.truncate(checkpoint.ir_len);
        } else {
            while self.journal.len() > checkpoint.ir_len {
                if let Some(entry) = self.journal.pop() {
                    entry.undo(self.ir.get_mut());
                }
            }
        }
        self.context.changes.truncate(checkpoint.changes_len);
        self.context.counters = checkpoint.counters;
        self.indexes.restore_all(&checkpoint.indexes);
        // Indexes introduced inside the rolled-back unit are unregistered too,
        // so the participant registry has no split state either.
        self.indexes.truncate(checkpoint.index_count);
    }

    /// Mark a checkpoint as successfully committed.  Journal history is
    /// retained so an enclosing savepoint can still undo these edits.
    pub fn commit_checkpoint(&self, _checkpoint: Checkpoint) {}

    /// Run `f` inside a nested savepoint.  On `Err` only the nested unit's
    /// edits are rolled back and the error is returned; on `Ok` the nested
    /// edits merge into the enclosing transaction.
    pub fn run_nested<T, E>(
        &mut self,
        name: impl Into<String>,
        f: impl FnOnce(&mut RewriteTransaction<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        let checkpoint = self.checkpoint(name);
        match f(self) {
            Ok(value) => {
                self.commit_checkpoint(checkpoint);
                Ok(value)
            }
            Err(error) => {
                self.rollback_to(checkpoint);
                Err(error)
            }
        }
    }

    /// Undo every journaled IR edit in this transaction (used by the legacy
    /// pass adapter when a directly-invoked pass returns an error).
    pub(crate) fn rollback_journal(&mut self) {
        while let Some(entry) = self.journal.pop() {
            entry.undo(self.ir.get_mut());
        }
    }

    // -- commit ---------------------------------------------------------------

    /// Commit an owned transaction and publish the candidate plus records and
    /// indexes.  Panics for borrowed transactions; use
    /// [`RewriteTransaction::commit_into`] for those... actually borrowed
    /// transactions mutate their target in place and need no commit.
    pub fn commit(self) -> CommittedRewrite {
        let function = match self.ir {
            IrTarget::Owned(function) => function,
            IrTarget::Borrowed(_) => {
                panic!("RewriteTransaction::commit requires an owned transaction; borrowed transactions already mutate their target")
            }
        };
        CommittedRewrite {
            function,
            context: self.context,
            indexes: self.indexes.into_slots(),
        }
    }

    /// Publish an owned candidate into `target`, returning the accumulated
    /// change context.
    pub fn commit_into(self, target: &mut Function) -> PassContext {
        match self.ir {
            IrTarget::Owned(function) => {
                *target = function;
                self.context
            }
            IrTarget::Borrowed(_) => {
                panic!("RewriteTransaction::commit_into requires an owned transaction")
            }
        }
    }

    // -- journaled IR mutation API --------------------------------------------

    /// Replace the opcode of `instruction` in `block`, recording the previous
    /// opcode for rollback.
    pub fn replace_opcode(&mut self, block: BlockId, at: usize, opcode: Opcode) {
        let old = self
            .function()
            .block(block)
            .and_then(|block| block.instructions.get(at))
            .map(|instruction| instruction.opcode.clone());
        if let Some(old) = old {
            self.journal.push(JournalEntry::Opcode { block, at, old });
            if let Some(block) = self.ir.get_mut().block_mut(block) {
                if let Some(instruction) = block.instructions.get_mut(at) {
                    instruction.opcode = opcode;
                }
            }
        }
    }

    /// Swap the operands of a commutative binary instruction, journaling the
    /// previous opcode.  Returns `false` when the site is not a binary op.
    pub fn swap_binary_operands(&mut self, block: BlockId, at: usize) -> bool {
        let is_binary = self
            .function()
            .block(block)
            .and_then(|block| block.instructions.get(at))
            .map(|instruction| matches!(instruction.opcode, Opcode::Binary { .. }))
            .unwrap_or(false);
        if !is_binary {
            return false;
        }
        let old = self.function().block(block).unwrap().instructions[at]
            .opcode
            .clone();
        self.journal.push(JournalEntry::Opcode { block, at, old });
        if let Some(block) = self.ir.get_mut().block_mut(block) {
            if let Some(instruction) = block.instructions.get_mut(at) {
                if let Opcode::Binary { lhs, rhs, .. } = &mut instruction.opcode {
                    std::mem::swap(lhs, rhs);
                }
            }
        }
        true
    }

    /// Replace a block terminator, recording the previous one.
    pub fn set_terminator(&mut self, block: BlockId, terminator: Terminator) {
        let old = self
            .function()
            .block(block)
            .map(|block| block.terminator.clone());
        if let Some(old) = old {
            self.journal.push(JournalEntry::Terminator { block, old });
            if let Some(block) = self.ir.get_mut().block_mut(block) {
                block.terminator = terminator;
            }
        }
    }

    /// Redirect a successor edge of `predecessor` from `old` to `new`,
    /// mirroring the validation rules of the CFG simplification pass.
    pub fn redirect_edge(
        &mut self,
        predecessor: BlockId,
        old: BlockId,
        new: BlockId,
    ) -> Result<(), PassError> {
        let current = self
            .function()
            .block(predecessor)
            .map(|block| block.terminator.clone())
            .ok_or_else(|| PassError::Rejected {
                pass: "rewrite-transaction".into(),
                reason: format!("predecessor {predecessor} disappeared"),
            })?;
        let updated = match current {
            Terminator::Jump(target) if target == old => Terminator::Jump(new),
            Terminator::Branch {
                condition,
                then_block,
                else_block,
            } => {
                let then_block = if then_block == old { new } else { then_block };
                let else_block = if else_block == old { new } else { else_block };
                Terminator::Branch {
                    condition,
                    then_block,
                    else_block,
                }
            }
            _ => {
                return Err(PassError::Rejected {
                    pass: "rewrite-transaction".into(),
                    reason: format!("edge {predecessor}->{old} not found"),
                });
            }
        };
        self.set_terminator(predecessor, updated);
        Ok(())
    }

    /// Rewrite every operand reference through `replacements`, journaling each
    /// changed site so rollback restores the original references.
    pub fn rewrite_operands(&mut self, replacements: &BTreeMap<ValueId, ValueId>) {
        rewrite_operands_journaled(self.ir.get_mut(), replacements, &mut self.journal);
    }

    /// Retain only instructions for which `keep(instruction, original_index)`
    /// returns true.  Removed instructions are journaled with positions.
    pub fn retain_instructions<F>(&mut self, block_id: BlockId, mut keep: F) -> usize
    where
        F: FnMut(&Instruction, usize) -> bool,
    {
        let Some(block) = self.ir.get_mut().block_mut(block_id) else {
            return 0;
        };
        let mut removed = Vec::new();
        let mut position = 0usize;
        block.instructions.retain(|instruction| {
            let at = position;
            position += 1;
            if keep(instruction, at) {
                true
            } else {
                removed.push((at, instruction.clone()));
                false
            }
        });
        let count = removed.len();
        if count > 0 {
            self.journal.push(JournalEntry::InstructionsRemoved {
                block: block_id,
                removed,
            });
        }
        count
    }

    /// Retain only phi nodes for which `keep(phi)` returns true.
    pub fn retain_phis<F>(&mut self, block_id: BlockId, mut keep: F) -> usize
    where
        F: FnMut(&Phi) -> bool,
    {
        let Some(block) = self.ir.get_mut().block_mut(block_id) else {
            return 0;
        };
        let mut removed = Vec::new();
        let mut position = 0usize;
        block.phis.retain(|phi| {
            let at = position;
            position += 1;
            if keep(phi) {
                true
            } else {
                removed.push((at, phi.clone()));
                false
            }
        });
        let count = removed.len();
        if count > 0 {
            self.journal.push(JournalEntry::PhisRemoved {
                block: block_id,
                removed,
            });
        }
        count
    }

    /// Retain only blocks for which `keep(block, original_index)` returns true.
    pub fn retain_blocks<F>(&mut self, mut keep: F) -> usize
    where
        F: FnMut(&Block, usize) -> bool,
    {
        let mut removed = Vec::new();
        let mut position = 0usize;
        self.ir.get_mut().blocks.retain(|block| {
            let at = position;
            position += 1;
            if keep(block, at) {
                true
            } else {
                removed.push((at, block.clone()));
                false
            }
        });
        let count = removed.len();
        if count > 0 {
            self.journal.push(JournalEntry::BlocksRemoved { removed });
        }
        count
    }

    /// Remove a single block by id.
    pub fn remove_block(&mut self, id: BlockId) -> bool {
        self.retain_blocks(|block, _| block.id != id) > 0
    }

    /// Replace a phi's incoming list, journaling the previous list.
    pub fn replace_phi_incoming(&mut self, block: BlockId, phi: usize, incoming: Vec<PhiIncoming>) {
        let old = self
            .function()
            .block(block)
            .and_then(|block| block.phis.get(phi))
            .map(|phi| phi.incoming.clone());
        if let Some(old) = old {
            self.journal
                .push(JournalEntry::PhiIncomingReplaced { block, phi, old });
            if let Some(block) = self.ir.get_mut().block_mut(block) {
                if let Some(phi) = block.phis.get_mut(phi) {
                    phi.incoming = incoming;
                }
            }
        }
    }

    /// Record a custom inverse action for the current savepoint.  This is the
    /// extension point for mutation patterns without a dedicated method.
    pub fn record_undo(&mut self, undo: impl FnOnce(&mut Function) + 'static) {
        self.journal.push(JournalEntry::CustomUndo(Box::new(undo)));
    }
}

// ---------------------------------------------------------------------------
// Transaction-native pass interface and legacy bridge
// ---------------------------------------------------------------------------

/// A pass implemented against the unified transaction.
///
/// New passes should use this trait: all mutations go through
/// [`RewriteTransaction`]'s journaled API, so the pipeline can roll back the
/// pass atomically with its records and registered indexes without cloning
/// the function.
pub trait TxPass: Send + Sync {
    fn name(&self) -> &'static str;
    fn run_tx(&self, tx: &mut RewriteTransaction<'_>) -> Result<bool, PassError>;
}

/// Bridge a transaction-native pass to the legacy
/// [`super::Pass`] interface.  The pass runs on a borrowed transaction over
/// the caller's function; on success its records and counters are merged
/// into the caller's [`PassContext`], and on error the IR journal is fully
/// undone so a directly-invoked legacy pass never leaves partial edits.
pub fn run_legacy<P: TxPass>(
    pass: &P,
    function: &mut Function,
    context: &mut PassContext,
) -> Result<bool, PassError> {
    let mut tx = RewriteTransaction::borrow(function);
    match pass.run_tx(&mut tx) {
        Ok(changed) => {
            context.changes.append(&mut tx.context.changes);
            for (name, amount) in tx.context.counters {
                *context.counters.entry(name).or_default() += amount;
            }
            Ok(changed)
        }
        Err(error) => {
            tx.rollback_journal();
            Err(error)
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::parse_program;

    const DIAMOND: &str = include_str!("../../examples/diamond.rir");

    fn diamond_main() -> Function {
        parse_program(DIAMOND)
            .unwrap()
            .function("main")
            .unwrap()
            .clone()
    }

    /// A fake derived index mirroring the set of block ids plus a revision.
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct FakeIndex {
        blocks: Vec<BlockId>,
        revision: u64,
    }

    impl FakeIndex {
        fn from_function(function: &Function) -> Self {
            Self {
                blocks: function.blocks.iter().map(|block| block.id).collect(),
                revision: 0,
            }
        }
        fn touch(&mut self) {
            self.revision += 1;
            self.blocks.sort();
        }
    }

    impl DerivedIndex for FakeIndex {
        fn name(&self) -> &str {
            "fake-block-index"
        }
        fn checkpoint(&self) -> Box<dyn Any> {
            Box::new(self.clone())
        }
        fn restore(&mut self, checkpoint: &dyn Any) {
            *self = checkpoint.downcast_ref::<FakeIndex>().unwrap().clone();
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }

    #[test]
    fn journaled_opcode_and_removal_rollback_without_full_clone() {
        let original = diamond_main();
        let mut tx = RewriteTransaction::new(original.clone());
        let cp = tx.checkpoint("pass");
        let b0 = BlockId(0);
        // b0 has %1 = const 0 at index 0 and %2 = gt at index 1.
        tx.replace_opcode(b0, 0, Opcode::Const(999));
        assert_eq!(
            tx.function().blocks[0].instructions[0].opcode,
            Opcode::Const(999)
        );
        // Remove only the replaced constant (the Gt at index 1 survives).
        let removed = tx.retain_instructions(b0, |instruction, _| {
            !matches!(instruction.opcode, Opcode::Const(999))
        });
        assert_eq!(removed, 1);
        assert_eq!(tx.function().blocks[0].instructions.len(), 1);
        assert!(matches!(
            tx.function().blocks[0].instructions[0].opcode,
            Opcode::Binary {
                op: crate::ir::BinaryOp::Gt,
                ..
            }
        ));
        tx.rollback_to(cp);
        assert_eq!(tx.function(), &original);
    }

    #[test]
    fn records_counters_and_index_roll_back_together_with_ir() {
        let original = diamond_main();
        let base_index = FakeIndex::from_function(&original);
        let mut tx = RewriteTransaction::new(original.clone());
        tx.register_index(base_index.clone());

        // Outer unit: one record, one counter bump, one index revision.
        let outer = tx.checkpoint("outer");
        tx.record_here("outer-pass", "outer change");
        tx.increment("outer_counter", 3);
        tx.index_mut::<FakeIndex>().unwrap().touch();
        let outer_index = tx.index::<FakeIndex>().unwrap().clone();
        assert_eq!(outer_index.revision, 1);

        // Inner unit: adds records/counters, mutates IR and the index.
        let inner = tx.checkpoint("inner");
        tx.record_here("inner-pass", "inner change");
        tx.increment("inner_counter", 7);
        tx.replace_opcode(BlockId(0), 0, Opcode::Const(123));
        let inner_index = tx.index_mut::<FakeIndex>().unwrap();
        inner_index.touch();
        inner_index.blocks.push(BlockId(999));
        assert_eq!(tx.index::<FakeIndex>().unwrap().revision, 2);

        // Inner failure: only inner edits undone; outer state survives.
        tx.rollback_to(inner);
        assert_eq!(tx.function(), &original);
        assert_eq!(tx.context().changes.len(), 1);
        assert_eq!(tx.context().changes[0].pass, "outer-pass");
        assert_eq!(tx.context().counters.get("outer_counter"), Some(&3));
        assert!(!tx.context().counters.contains_key("inner_counter"));
        assert_eq!(tx.index::<FakeIndex>().unwrap(), &outer_index);

        // Outer commits and the published bundle carries IR + records + index.
        outer.commit(&mut tx);
        let outcome = tx.commit();
        assert_eq!(outcome.function, original);
        assert_eq!(outcome.context.changes.len(), 1);
        assert_eq!(outcome.context.changes[0].summary, "outer change");
        let published_index = outcome
            .indexes
            .into_iter()
            .find_map(|slot| slot.as_any().downcast_ref::<FakeIndex>().cloned())
            .unwrap();
        assert_eq!(published_index, outer_index);

        // Rolling the outer marker back instead restores the pristine index too.
        let mut tx2 = RewriteTransaction::new(original.clone());
        tx2.register_index(base_index.clone());
        let cp = tx2.checkpoint("outer");
        tx2.index_mut::<FakeIndex>().unwrap().touch();
        tx2.record_here("x", "y");
        tx2.rollback_to(cp);
        assert_eq!(tx2.index::<FakeIndex>().unwrap(), &base_index);
        assert!(tx2.context().changes.is_empty());
    }

    #[test]
    fn index_registered_inside_rolled_back_unit_is_unregistered() {
        let mut tx = RewriteTransaction::new(diamond_main());
        let outer = tx.checkpoint("outer");
        assert!(tx.index_names().is_empty());
        let inner = tx.checkpoint("inner");
        tx.register_index(FakeIndex::from_function(tx.function()));
        assert_eq!(tx.index_names(), vec!["fake-block-index"]);
        tx.rollback_to(inner);
        assert!(tx.index_names().is_empty());
        // The outer transaction remains usable and commits with no indexes.
        outer.commit(&mut tx);
        let outcome = tx.commit();
        assert!(outcome.indexes.is_empty());
    }

    #[test]
    fn run_nested_failure_isolates_only_nested_unit() {
        let original = diamond_main();
        let mut tx = RewriteTransaction::new(original.clone());
        tx.record_here("outer", "committed outer record");
        tx.replace_opcode(BlockId(0), 0, Opcode::Const(1));

        let result = tx.run_nested("failing-inner", |tx| {
            tx.record_here("inner", "should vanish");
            tx.replace_opcode(BlockId(1), 0, Opcode::Const(2));
            Err::<(), PassError>(PassError::Rejected {
                pass: "inner".into(),
                reason: "boom".into(),
            })
        });
        assert!(matches!(result, Err(PassError::Rejected { .. })));

        // Outer edits survive; inner IR/records are gone.
        assert_eq!(
            tx.function().blocks[0].instructions[0].opcode,
            Opcode::Const(1)
        );
        assert_eq!(
            tx.function().blocks[1].instructions[0].opcode,
            Opcode::Const(2)
        );
        assert_eq!(tx.context().changes.len(), 1);
        assert_eq!(tx.context().changes[0].pass, "outer");

        // A successful nested unit merges.
        tx.run_nested("good-inner", |tx| {
            tx.record_here("inner-ok", "nested success");
            Ok::<(), PassError>(())
        })
        .unwrap();
        assert_eq!(tx.context().changes.len(), 2);
        assert_eq!(tx.context().changes[1].pass, "inner-ok");

        let committed = tx.commit();
        assert_eq!(committed.context.changes.len(), 2);
    }

    #[test]
    fn owned_candidate_is_invisible_until_commit() {
        let original = diamond_main();
        let mut tx = RewriteTransaction::stage(&original);
        tx.replace_opcode(BlockId(0), 0, Opcode::Const(42));
        // The staged candidate differs; the caller's original is untouched
        // because `stage` cloned and `new` owns.
        assert_ne!(tx.function(), &original);
        let published = tx.commit();
        assert_eq!(
            published.function.blocks[0].instructions[0].opcode,
            Opcode::Const(42)
        );
        assert_eq!(original.blocks[0].instructions[0].opcode, Opcode::Const(0));
    }

    #[test]
    fn clone_index_adapter_checkpoints_small_side_table() {
        let mut tx = RewriteTransaction::new(diamond_main());
        tx.register_clone_index(BTreeMap::<BlockId, usize>::from([
            (BlockId(0), 1),
            (BlockId(1), 2),
        ]));
        let cp = tx.checkpoint("unit");
        if let Some(map) = tx.index_mut::<CloneIndex<BTreeMap<BlockId, usize>>>() {
            map.inner.insert(BlockId(7), 99);
        }
        tx.rollback_to(cp);
        let map = tx.index::<CloneIndex<BTreeMap<BlockId, usize>>>().unwrap();
        assert_eq!(map.inner.len(), 2);
        assert!(!map.inner.contains_key(&BlockId(7)));
    }

    #[test]
    fn rewrite_operands_journal_restores_all_sites() {
        let original = diamond_main();
        let mut replacements = BTreeMap::new();
        // %4 (mul in b1) is consumed by the b3 phi incoming.
        replacements.insert(ValueId(4), ValueId(7));

        let mut tx = RewriteTransaction::new(original.clone());
        let cp = tx.checkpoint("unit");
        tx.rewrite_operands(&replacements);
        // b1: index 0 is %3 = const 2; index 1 is %4 = mul %0, %3.
        let mul = &tx.function().blocks[1].instructions[1];
        assert!(matches!(mul.opcode, Opcode::Binary { .. }));
        let phi = &tx.function().blocks[3].phis[0];
        assert_eq!(phi.incoming[0].value, ValueId(7));
        tx.rollback_to(cp);
        assert_eq!(tx.function(), &original);
    }

    #[test]
    fn legacy_adapter_merges_records_and_rolls_back_error() {
        use super::super::{Pass, PassContext};

        struct OkLegacy;
        impl TxPass for OkLegacy {
            fn name(&self) -> &'static str {
                "ok-legacy"
            }
            fn run_tx(&self, tx: &mut RewriteTransaction<'_>) -> Result<bool, PassError> {
                tx.record_here("ok-legacy", "did things");
                tx.increment("ok_counter", 2);
                tx.replace_opcode(BlockId(0), 0, Opcode::Const(7));
                Ok(true)
            }
        }
        // The same TxPass bridged through the legacy Pass trait shape.
        struct LegacyShim;
        impl Pass for LegacyShim {
            fn name(&self) -> &'static str {
                "ok-legacy"
            }
            fn run(
                &self,
                function: &mut Function,
                context: &mut PassContext,
            ) -> Result<bool, PassError> {
                run_legacy(&OkLegacy, function, context)
            }
        }

        let mut function = diamond_main();
        let mut context = PassContext::default();
        let changed = LegacyShim.run(&mut function, &mut context).unwrap();
        assert!(changed);
        assert_eq!(function.blocks[0].instructions[0].opcode, Opcode::Const(7));
        assert_eq!(context.changes.len(), 1);
        assert_eq!(context.changes[0].summary, "did things");
        assert_eq!(context.counters.get("ok_counter"), Some(&2));

        struct BadLegacy;
        impl TxPass for BadLegacy {
            fn name(&self) -> &'static str {
                "bad-legacy"
            }
            fn run_tx(&self, tx: &mut RewriteTransaction<'_>) -> Result<bool, PassError> {
                tx.replace_opcode(BlockId(0), 0, Opcode::Const(8));
                tx.record_here("bad-legacy", "partial");
                Err(PassError::Rejected {
                    pass: "bad-legacy".into(),
                    reason: "nope".into(),
                })
            }
        }
        let mut function2 = diamond_main();
        let original2 = function2.clone();
        let mut context2 = PassContext::default();
        let error = run_legacy(&BadLegacy, &mut function2, &mut context2);
        assert!(matches!(error, Err(PassError::Rejected { .. })));
        assert_eq!(function2, original2);
        assert!(context2.changes.is_empty());
    }
}
