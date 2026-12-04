mod alias;
mod cfg;
mod dataflow;
mod dominators;
mod effects;
mod liveness;
mod numbering;
mod postdominators;
mod ranges;
mod slice;

pub use alias::{AliasAnalysis, AliasClass, MemoryLocation};
pub use cfg::{
    reachable_blocks, reverse_postorder, strongly_connected_components, ControlFlowGraph,
};
pub use dataflow::{DefinitionSite, ReachingDefinitions};
pub use dominators::{DominatorTree, Loop, LoopForest};
pub use effects::{EffectSummary, FunctionEffects, MemoryAccess, MemoryAccessKind};
pub use liveness::{LiveRange, Liveness};
pub use numbering::{ExpressionKey, ValueNumbering};
pub use postdominators::{ControlDependence, PostDominatorTree};
pub use ranges::{Interval, RangeAnalysis, RangeFact};
pub use slice::{backward_slice, ProgramSlice, SliceMember, SliceReason};
