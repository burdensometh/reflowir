mod canonicalize;
mod cfg_simplify;
pub mod critical_edge;
mod dce;
mod gvn;
mod local_fold;
mod pipeline;

pub use canonicalize::Canonicalize;
pub use cfg_simplify::SimplifyCfg;
pub use critical_edge::{
    existing_split_block, is_critical_edge_relay, is_critical_edge, is_edge_split_block,
    split_all_critical_edges, split_block_name, split_edge, split_critical_edge, split_marker,
    CriticalEdgeSplit, CriticalEdgeSplitPass, CriticalEdgeSplitter, PASS_NAME,
    SPLIT_NAME_PREFIX, SPLIT_NAME_SEPARATOR, SPLIT_NAME_SUFFIX,
};
pub use dce::DeadCodeElimination;
pub use gvn::GlobalValueNumbering;
pub use local_fold::LocalConstantFolding;
pub use pipeline::{Change, Pass, PassContext, PassError, PassReport, Pipeline};

/// Alternative module path for callers that name the operation `edge_split`.
pub mod edge_split {
    pub use super::critical_edge::{
        existing_split_block, is_critical_edge_relay, is_critical_edge, is_edge_split_block,
        split_all_critical_edges, split_block_name, split_edge, split_critical_edge, split_marker,
        CriticalEdgeSplit, CriticalEdgeSplitPass, CriticalEdgeSplitter, PASS_NAME,
    };
}
