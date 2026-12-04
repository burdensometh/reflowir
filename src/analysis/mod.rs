mod alias;
mod cfg;
mod dominators;
mod dataflow;
mod effects;
mod liveness;
mod numbering;
mod postdominators;
mod ranges;
pub mod slice;
mod slice_gen;

pub use alias::{AliasAnalysis, AliasClass, MemoryLocation};
pub use cfg::{reverse_postorder, strongly_connected_components, reachable_blocks, ControlFlowGraph};
pub use dominators::{DominatorTree, Loop, LoopForest};
pub use dataflow::{DefinitionSite, ReachingDefinitions};
pub use effects::{EffectSummary, FunctionEffects, MemoryAccess, MemoryAccessKind};
pub use liveness::{LiveRange, Liveness};
pub use numbering::{ExpressionKey, ValueNumbering};
pub use postdominators::{ControlDependence, PostDominatorTree};
pub use ranges::{Interval, RangeAnalysis, RangeFact};
pub use slice::{backward_slice, ProgramSlice, SliceMember, SliceReason};
pub use slice_gen::{
    build_executable_slice, generate_executable_slice, generate_slice,
    generate_slice_with_options, generate_sliced_program, slice_for_value, slice_function,
    slice_function_spec, slice_function_with_options, slice_program, slice_program_spec,
    slice_to_function, slice_to_program, GeneratedSlice, SliceCriterion, SliceError,
    SliceOptions, SliceReport, SliceTarget, SinkBehavior, SLICE_SINK_TRAP_CODE,
    SLICE_UNREACHABLE_TRAP_CODE,
};
