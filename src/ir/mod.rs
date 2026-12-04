mod builder;
mod diff;
mod model;
mod print;
mod prov;
mod stats;
mod visit;

pub use builder::{BuildError, FunctionBuilder, ProgramBuilder};
pub use diff::{diff_functions, diff_programs, DifferenceKind, IrDifference};
pub use model::*;
pub use print::{format_function, format_program};
pub use prov::{format_prov_comment, parse_prov_comment, ProvAnnotation};
pub use stats::{FunctionStats, ProgramStats};
pub use visit::{collect_uses, rewrite_operands, UseSite, ValueUses};

