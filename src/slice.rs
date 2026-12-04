//! Convenience top-level path for executable program slicing.
//!
//! The canonical implementation lives in [`crate::analysis`] (module
//! `slice_gen`); this module re-exports its public API so callers can write
//! `reflowir::slice::slice_program(...)`.
pub use crate::analysis::{
    build_executable_slice, generate_executable_slice, generate_slice, generate_slice_with_options,
    generate_sliced_program, slice_for_value, slice_function, slice_function_spec,
    slice_function_with_options, slice_program, slice_program_spec, slice_to_function,
    slice_to_program, GeneratedSlice, SinkBehavior, SliceCriterion, SliceError, SliceOptions,
    SliceReport, SliceTarget, SLICE_SINK_TRAP_CODE, SLICE_UNREACHABLE_TRAP_CODE,
};
