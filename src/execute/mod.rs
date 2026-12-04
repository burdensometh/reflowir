mod fault;
mod interpreter;
mod memory;
mod trace;

pub use interpreter::{
    execute, ExecutionError, ExecutionOptions, ExecutionResult, Host, StandardHost,
};
pub use memory::{Address, Memory, MemoryError};
pub use trace::{Event, EventKind, Trace};

pub use fault::{FaultAction, FaultPlan, FaultPoint};
