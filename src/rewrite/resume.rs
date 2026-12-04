//! Durable multi-step resume, re-exported at the rewrite layer.
//!
//! The implementation lives in [`crate::service::resume`] because the
//! journal is a service/operations concern; this path gives rewrite callers a
//! module-local entry point with the same API.
pub use crate::service::resume::{
    builtin_pass, comparison_contract, standard_steps, verification_contract, BehaviorEvidence,
    ConfirmedStep, IdentityMismatch, JobSpec, JournalInspection, ManifestInfo, PassBuilder,
    RecordInfo, RecoveryReport, ResumableJob, ResumeError, ResumeRun, StepOutcome, StepSpec,
    TailReason, TailTruncation,
};
