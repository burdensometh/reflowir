pub mod batch_replace;
mod canonicalize;
mod cfg_simplify;
mod dce;
mod gvn;
mod local_fold;
mod pipeline;

pub use batch_replace::{
    batch_replace_edits, replace_mapped_sites, replace_site_pairs, replace_uses_at_sites,
    BatchConflict, BatchConflictKind, BatchReplace, BatchReplaceError, BatchReplaceReport,
    BatchReplaceRequest, SiteChange, SiteReplacement, UseCountDelta,
};
/// Alias matching the common "replace uses at these sites" wording.
pub use batch_replace::replace_uses_at_sites as replace_use_sites;
pub use canonicalize::Canonicalize;
pub use cfg_simplify::SimplifyCfg;
pub use dce::DeadCodeElimination;
pub use gvn::GlobalValueNumbering;
pub use local_fold::LocalConstantFolding;
pub use pipeline::{Change, Pass, PassContext, PassError, PassReport, Pipeline};
