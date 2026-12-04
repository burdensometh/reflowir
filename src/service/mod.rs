mod engine;
mod protocol;
pub mod resume;

/// Alternative entry path for the durable recovery journal
/// (`reflowir::service::recovery::ResumableJob`).
pub mod recovery {
    pub use super::resume::*;
}

pub use engine::{Engine, EngineError, EngineOptions, RewriteReport};
pub use protocol::{ProtocolError, Request, Response, Session};
pub use resume::{
    builtin_pass, comparison_contract, standard_steps, verification_contract, BehaviorEvidence,
    ConfirmedStep, IdentityMismatch, JobSpec, JournalInspection, ManifestInfo, PassBuilder,
    RecordInfo, RecoveryReport, ResumableJob, ResumeError, ResumeRun, StepOutcome, StepSpec,
    TailReason, TailTruncation,
};
