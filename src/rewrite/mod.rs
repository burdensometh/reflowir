mod canonicalize;
mod cfg_simplify;
mod dce;
mod gvn;
mod load_reuse;
mod local_fold;
mod pipeline;

pub use canonicalize::Canonicalize;
pub use cfg_simplify::SimplifyCfg;
pub use dce::DeadCodeElimination;
pub use gvn::GlobalValueNumbering;
pub use load_reuse::RedundantLoadElimination;
pub use local_fold::LocalConstantFolding;
pub use pipeline::{Change, Pass, PassContext, PassError, PassReport, Pipeline};

