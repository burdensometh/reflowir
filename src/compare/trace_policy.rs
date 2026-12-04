use crate::execute::{EventKind, Trace};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TracePolicy {
    pub compare_loads: bool,
    pub compare_stores: bool,
    pub compare_prints: bool,
    pub compare_calls: bool,
    pub compare_termination: bool,
    pub compare_steps: bool,
}

impl TracePolicy {
    pub const OBSERVABLE: Self = Self {
        compare_loads: true,
        compare_stores: true,
        compare_prints: true,
        compare_calls: true,
        compare_termination: true,
        compare_steps: false,
    };

    pub const EFFECTS_ONLY: Self = Self {
        compare_loads: false,
        compare_stores: true,
        compare_prints: true,
        compare_calls: true,
        compare_termination: true,
        compare_steps: false,
    };

    pub const STRICT: Self = Self {
        compare_loads: true,
        compare_stores: true,
        compare_prints: true,
        compare_calls: true,
        compare_termination: true,
        compare_steps: true,
    };

    fn includes(self, event: &EventKind) -> bool {
        match event {
            EventKind::Load(_, _) | EventKind::VolatileLoad(_, _) => self.compare_loads,
            EventKind::Store(_, _) => self.compare_stores,
            EventKind::Print(_) => self.compare_prints,
            EventKind::Call(_, _, _) => self.compare_calls,
            EventKind::Return(_) | EventKind::Trap(_) => self.compare_termination,
            EventKind::EnterBlock(_) | EventKind::Define(_, _) => false,
        }
    }
}

impl Default for TracePolicy {
    fn default() -> Self {
        Self::OBSERVABLE
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceDifference {
    pub index: usize,
    pub left: Option<EventKind>,
    pub right: Option<EventKind>,
    pub left_step: Option<u64>,
    pub right_step: Option<u64>,
}

pub fn compare_traces(
    left: &Trace,
    right: &Trace,
    policy: TracePolicy,
) -> Option<TraceDifference> {
    let left = selected(left, policy);
    let right = selected(right, policy);
    let length = left.len().max(right.len());
    for index in 0..length {
        let left_event = left.get(index);
        let right_event = right.get(index);
        let kind_differs = left_event.map(|event| &event.kind)
            != right_event.map(|event| &event.kind);
        let step_differs = policy.compare_steps
            && left_event.map(|event| event.step) != right_event.map(|event| event.step);
        if kind_differs || step_differs {
            return Some(TraceDifference {
                index,
                left: left_event.map(|event| event.kind.clone()),
                right: right_event.map(|event| event.kind.clone()),
                left_step: left_event.map(|event| event.step),
                right_step: right_event.map(|event| event.step),
            });
        }
    }
    None
}

fn selected(
    trace: &Trace,
    policy: TracePolicy,
) -> Vec<&crate::execute::Event> {
    trace
        .events
        .iter()
        .filter(|event| policy.includes(&event.kind))
        .collect()
}

