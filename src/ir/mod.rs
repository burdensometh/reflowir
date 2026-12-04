mod builder;
mod diff;
mod model;
mod print;
mod stats;
mod visit;

pub use builder::{BuildError, FunctionBuilder, ProgramBuilder};
pub use diff::{diff_functions, diff_programs, DifferenceKind, IrDifference};
pub use model::*;
pub use print::{format_function, format_program};
pub use stats::{FunctionStats, ProgramStats};
pub use visit::{collect_uses, rewrite_operands, UseSite, ValueUses};

// The atomic site-explicit batch replacement transaction lives in `rewrite`
// (it owns the checked-transaction contract), but its request/report types
// and entry points are also re-exported here because `UseSite` is an IR
// identity and callers often reach for both together.
pub use crate::rewrite::{
    batch_replace_edits, replace_mapped_sites, replace_site_pairs, replace_uses_at_sites,
    replace_use_sites, BatchConflict, BatchConflictKind, BatchReplaceError, BatchReplaceReport,
    BatchReplaceRequest, SiteChange, SiteReplacement, UseCountDelta,
};

