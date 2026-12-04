mod canonicalize;
mod cfg_simplify;
mod dce;
mod gvn;
mod local_fold;
mod pipeline;
mod transaction;

pub use canonicalize::Canonicalize;
pub use cfg_simplify::SimplifyCfg;
pub use dce::DeadCodeElimination;
pub use gvn::GlobalValueNumbering;
pub use local_fold::LocalConstantFolding;
pub use pipeline::{Change, Pass, PassContext, PassError, PassReport, Pipeline};
pub use transaction::{
    run_legacy, Checkpoint, CloneIndex, CommittedRewrite, DerivedIndex, RewriteTransaction,
    Savepoint, TxPass,
};

/// Convenience alias for the unified rewrite transaction.
pub type RewriteTx<'a> = RewriteTransaction<'a>;
/// Short alias for the unified rewrite transaction.
pub type Transaction<'a> = RewriteTransaction<'a>;
/// Convenience alias for a transaction savepoint.
pub type TxSavepoint = Checkpoint;
/// Alias naming the derived-index participant trait with the wording used in
/// the transaction contract.
pub use DerivedIndex as SideIndex;
