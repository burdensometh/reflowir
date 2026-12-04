use crate::ir::{BlockId, ValueId};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EventKind {
    EnterBlock(BlockId),
    Define(ValueId, i64),
    /// A plain memory read.  Its value is not an observable side effect: any
    /// legal rewrite may remove a redundant plain read as long as it keeps
    /// the values, traps, and effect order intact.
    Load(i64, i64),
    /// A volatile read is an observable effect.  It must stay in place even
    /// when a plain read of the same address remains available.
    VolatileLoad(i64, i64),
    Store(i64, i64),
    Print(i64),
    Call(String, Vec<i64>, i64),
    Return(Option<i64>),
    Trap(i64),
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Event { pub step: u64, pub kind: EventKind }

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Trace { pub events: Vec<Event> }

impl Trace {
    pub fn push(&mut self, step: u64, kind: EventKind) { self.events.push(Event { step, kind }); }

    /// Effects a legal rewrite must preserve: runs, traps, printed values,
    /// host calls, and volatile accesses.  Plain loads are deliberately
    /// excluded here; a rewrite may drop a redundant plain read, and the
    /// differential oracle in `compare` still checks return values and
    /// memory content cell by cell.
    pub fn observable(&self) -> Vec<EventKind> {
        self.events.iter().filter_map(|event| match &event.kind {
            EventKind::VolatileLoad(_, _) | EventKind::Store(_, _) | EventKind::Print(_) | EventKind::Call(_, _, _) | EventKind::Return(_) | EventKind::Trap(_) => Some(event.kind.clone()),
            EventKind::Load(_, _) | EventKind::EnterBlock(_) | EventKind::Define(_, _) => None,
        }).collect()
    }

    /// Every memory, call, and output event, including plain loads.  Useful
    /// for diagnostics that want to count actual accesses.
    pub fn all_effects(&self) -> Vec<EventKind> {
        self.events.iter().filter_map(|event| match &event.kind {
            EventKind::Load(_, _) | EventKind::VolatileLoad(_, _) | EventKind::Store(_, _) | EventKind::Print(_) | EventKind::Call(_, _, _) | EventKind::Return(_) | EventKind::Trap(_) => Some(event.kind.clone()),
            EventKind::EnterBlock(_) | EventKind::Define(_, _) => None,
        }).collect()
    }
}

