use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Address(pub i64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemoryError {
    InvalidAddress(Address),
    OutOfBounds(Address),
    Exhausted,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Memory {
    cells: BTreeMap<Address, i64>,
    allocations: BTreeMap<Address, u32>,
    next: i64,
    limit: u32,
}

impl Memory {
    pub fn new(limit: u32) -> Self {
        Self {
            cells: BTreeMap::new(),
            allocations: BTreeMap::new(),
            next: 1,
            limit,
        }
    }
    pub fn allocate(&mut self, cells: u32) -> Result<Address, MemoryError> {
        let used: u32 = self.allocations.values().sum();
        if cells == 0 || used.saturating_add(cells) > self.limit {
            return Err(MemoryError::Exhausted);
        }
        let base = Address(self.next);
        self.next = self.next.saturating_add(cells as i64).saturating_add(1);
        self.allocations.insert(base, cells);
        for offset in 0..cells {
            self.cells.insert(Address(base.0 + offset as i64), 0);
        }
        Ok(base)
    }
    pub fn load(&self, address: Address) -> Result<i64, MemoryError> {
        self.cells
            .get(&address)
            .copied()
            .ok_or(MemoryError::InvalidAddress(address))
    }
    pub fn store(&mut self, address: Address, value: i64) -> Result<(), MemoryError> {
        let Some(cell) = self.cells.get_mut(&address) else {
            return Err(MemoryError::InvalidAddress(address));
        };
        *cell = value;
        Ok(())
    }
    pub fn snapshot(&self) -> Vec<(Address, i64)> {
        self.cells
            .iter()
            .map(|(address, value)| (*address, *value))
            .collect()
    }
    pub fn allocated_cells(&self) -> usize {
        self.cells.len()
    }
}
