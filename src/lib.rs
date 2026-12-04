//! ReflowIR is a compact, deterministic SSA intermediate-representation engine.
//!
//! The crate intentionally separates parsing, validation, analysis, rewriting,
//! execution, and comparison.  A caller can therefore validate untrusted text,
//! run a legal rewrite pipeline, execute both versions, and compare observable
//! behavior without relying on a compiler backend.

pub mod analysis;
pub mod compare;
pub mod execute;
pub mod ir;
pub mod parse;
pub mod rewrite;
pub mod service;
pub mod verify;

pub use service::{Engine, EngineError, EngineOptions, RewriteReport};

// Atomic site-explicit SSA use replacement (see `rewrite::batch_replace` and
// `ir` for the same items).
pub use rewrite::{
    batch_replace_edits, replace_mapped_sites, replace_site_pairs, replace_uses_at_sites,
    replace_use_sites, BatchConflict, BatchConflictKind, BatchReplace, BatchReplaceError,
    BatchReplaceReport, BatchReplaceRequest, SiteChange, SiteReplacement, UseCountDelta,
};

