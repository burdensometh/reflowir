use crate::ir::{BlockId, ValueId};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EventKind {
    EnterBlock(BlockId),
    Define(ValueId, i64),
    Load(i64, i64),
    Store(i64, i64),
    Print(i64),
    Call(String, Vec<i64>, i64),
    Return(Option<i64>),
    Trap(i64),
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Event {
    pub step: u64,
    pub kind: EventKind,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Trace {
    pub events: Vec<Event>,
}

impl Trace {
    pub fn push(&mut self, step: u64, kind: EventKind) {
        self.events.push(Event { step, kind });
    }
    pub fn observable(&self) -> Vec<EventKind> {
        self.events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::Load(_, _)
                | EventKind::Store(_, _)
                | EventKind::Print(_)
                | EventKind::Call(_, _, _)
                | EventKind::Return(_)
                | EventKind::Trap(_) => Some(event.kind.clone()),
                _ => None,
            })
            .collect()
    }
}
