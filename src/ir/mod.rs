mod arith;
mod builder;
mod diff;
mod model;
mod print;
mod stats;
mod visit;

pub use arith::{eval_integer_binary, fold_integer_constant, IntegerArithmetic};
pub use builder::{BuildError, FunctionBuilder, ProgramBuilder};
pub use diff::{diff_functions, diff_programs, DifferenceKind, IrDifference};
pub use model::*;
pub use print::{format_function, format_program};
pub use stats::{FunctionStats, ProgramStats};
pub use visit::{collect_uses, rewrite_operands, UseSite, ValueUses};

