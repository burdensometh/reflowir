use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FaultPoint {
    Step(u64),
    LoadNumber(u64),
    StoreNumber(u64),
    CallNumber(u64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FaultAction {
    Trap(i64),
    Fail(String),
    ReplaceValue(i64),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FaultPlan {
    actions: BTreeMap<FaultPoint, FaultAction>,
}

impl FaultPlan {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn at(mut self, point: FaultPoint, action: FaultAction) -> Self {
        self.actions.insert(point, action);
        self
    }

    pub fn insert(&mut self, point: FaultPoint, action: FaultAction) -> Option<FaultAction> {
        self.actions.insert(point, action)
    }

    pub fn action(&self, point: &FaultPoint) -> Option<&FaultAction> {
        self.actions.get(point)
    }

    pub fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }

    pub fn len(&self) -> usize {
        self.actions.len()
    }

    pub fn points(&self) -> impl Iterator<Item = (&FaultPoint, &FaultAction)> {
        self.actions.iter()
    }
}

