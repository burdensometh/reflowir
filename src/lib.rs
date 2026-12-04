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

pub use service::{
    builtin_pass, comparison_contract, standard_steps, verification_contract, BehaviorEvidence,
    ConfirmedStep, Engine, EngineError, EngineOptions, IdentityMismatch, JobSpec,
    JournalInspection, ManifestInfo, PassBuilder, RecordInfo, RecoveryReport, ResumableJob,
    ResumeError, ResumeRun, RewriteReport, StepOutcome, StepSpec, TailReason, TailTruncation,
};
