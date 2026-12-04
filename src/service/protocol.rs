use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use crate::compare::{Comparison, ComparisonOptions};
use crate::execute::ExecutionResult;
use crate::ir::{format_program, FunctionStats, Program, ProgramStats};
use crate::verify::{ValidationReport, VerificationOptions};

use super::{
    standard_steps, Engine, EngineError, JobSpec, ResumableJob, ResumeError, ResumeRun,
    RewriteReport, StepSpec,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    Load {
        name: String,
        source: String,
    },
    Validate {
        name: String,
    },
    Execute {
        name: String,
        function: String,
        arguments: Vec<i64>,
    },
    Rewrite {
        source: String,
        destination: String,
    },
    Compare {
        baseline: String,
        candidate: String,
        function: String,
        options: Option<ComparisonOptions>,
    },
    Format {
        name: String,
    },
    Stats {
        name: String,
        function: Option<String>,
    },
    Remove {
        name: String,
    },
    List,
    /// Run (or resume across a service restart) a durable multi-step rewrite
    /// journal.  When `journal` does not exist, `source` must supply the
    /// original program text and the job is created.  When the journal exists
    /// and `source`/`loaded` is given, the supplied identity and contracts
    /// must match the manifest or resume is rejected.  With neither source
    /// nor loaded program, the recorded manifest contract is adopted.
    ResumeRewrite {
        journal: String,
        source: Option<String>,
        loaded: Option<String>,
        function: String,
        steps: Option<Vec<StepSpec>>,
        verification: Option<VerificationOptions>,
        comparison: Option<ComparisonOptions>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Response {
    Loaded {
        name: String,
        functions: usize,
    },
    Validation(ValidationReport),
    Execution(ExecutionResult),
    Rewritten {
        destination: String,
        report: RewriteReport,
    },
    Comparison(Comparison),
    Text(String),
    ProgramStats(ProgramStats),
    FunctionStats(FunctionStats),
    Removed {
        name: String,
        existed: bool,
    },
    Names(Vec<String>),
    ResumeJob(ResumeRun),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProtocolError {
    Engine(EngineError),
    Resume(ResumeError),
    MissingProgram(String),
    MissingFunction { program: String, function: String },
    DuplicateDestination(String),
    InvalidName(String),
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Engine(error) => write!(f, "{error}"),
            Self::MissingProgram(name) => write!(f, "program `{name}` is not loaded"),
            Self::MissingFunction { program, function } => {
                write!(
                    f,
                    "function `{function}` is absent from program `{program}`"
                )
            }
            Self::DuplicateDestination(name) => {
                write!(f, "destination `{name}` already exists")
            }
            Self::InvalidName(name) => write!(f, "invalid program name `{name}`"),
            Self::Resume(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for ProtocolError {}

impl From<EngineError> for ProtocolError {
    fn from(value: EngineError) -> Self {
        Self::Engine(value)
    }
}

impl From<ResumeError> for ProtocolError {
    fn from(value: ResumeError) -> Self {
        Self::Resume(value)
    }
}

/// An in-process service session.  It keeps named, immutable program snapshots
/// while every rewrite writes a new destination.  This makes request ordering
/// explicit and prevents a failed rewrite from altering a loaded baseline.
pub struct Session {
    engine: Engine,
    programs: BTreeMap<String, Program>,
    comparison_override: Option<ComparisonOptions>,
}

impl Session {
    pub fn new(engine: Engine) -> Self {
        Self {
            engine,
            programs: BTreeMap::new(),
            comparison_override: None,
        }
    }

    pub fn handle(&mut self, request: Request) -> Result<Response, ProtocolError> {
        match request {
            Request::Load { name, source } => {
                validate_name(&name)?;
                let program = self.engine.load(&source)?;
                let functions = program.functions.len();
                self.programs.insert(name.clone(), program);
                Ok(Response::Loaded { name, functions })
            }
            Request::Validate { name } => {
                let program = self.program(&name)?;
                Ok(Response::Validation(self.engine.validate(program)))
            }
            Request::Execute {
                name,
                function,
                arguments,
            } => {
                let program = self.program(&name)?;
                if program.function(&function).is_none() {
                    return Err(ProtocolError::MissingFunction {
                        program: name,
                        function,
                    });
                }
                Ok(Response::Execution(
                    self.engine.execute(program, &function, &arguments)?,
                ))
            }
            Request::Rewrite {
                source,
                destination,
            } => {
                validate_name(&destination)?;
                if self.programs.contains_key(&destination) {
                    return Err(ProtocolError::DuplicateDestination(destination));
                }
                let baseline = self.program(&source)?;
                let report = self.engine.rewrite(baseline)?;
                self.programs
                    .insert(destination.clone(), report.program.clone());
                Ok(Response::Rewritten {
                    destination,
                    report,
                })
            }
            Request::Compare {
                baseline,
                candidate,
                function,
                options,
            } => {
                if let Some(options) = options {
                    self.comparison_override = Some(options);
                }
                let left = self.program(&baseline)?;
                let right = self.program(&candidate)?;
                // Engine owns the default comparison contract.  The optional
                // override is retained for a future prepared comparison API;
                // it is not silently applied to only one request path.
                let comparison = self.engine.compare(left, right, &function)?;
                Ok(Response::Comparison(comparison))
            }
            Request::Format { name } => Ok(Response::Text(format_program(self.program(&name)?))),
            Request::Stats { name, function } => {
                let program = self.program(&name)?;
                if let Some(function) = function {
                    let function = program.function(&function).ok_or_else(|| {
                        ProtocolError::MissingFunction {
                            program: name,
                            function,
                        }
                    })?;
                    Ok(Response::FunctionStats(FunctionStats::collect(function)))
                } else {
                    Ok(Response::ProgramStats(ProgramStats::collect(program)))
                }
            }
            Request::Remove { name } => Ok(Response::Removed {
                existed: self.programs.remove(&name).is_some(),
                name,
            }),
            Request::ResumeRewrite {
                journal,
                source,
                loaded,
                function,
                steps,
                verification,
                comparison,
            } => {
                let path = PathBuf::from(&journal);
                let verification =
                    verification.unwrap_or_else(|| self.engine.options().verification.clone());
                let comparison =
                    comparison.unwrap_or_else(|| self.engine.options().comparison.clone());
                let plan = steps.unwrap_or_else(standard_steps);

                let run = if !path.exists() {
                    // First run for this journal: the original must be supplied
                    // inline (a loaded name cannot name a program that does not
                    // exist yet in a fresh session).
                    let source_text = source.ok_or_else(|| {
                        ProtocolError::Resume(ResumeError::JournalNotFound(path.clone()))
                    })?;
                    let program = self.engine.parse(&source_text)?;
                    let original = program.function(&function).cloned().ok_or_else(|| {
                        ProtocolError::MissingFunction {
                            program: "<resume-source>".to_string(),
                            function: function.clone(),
                        }
                    })?;
                    let spec = JobSpec::new("session", original, plan, verification, comparison);
                    let mut job = ResumableJob::create(spec, &path)?;
                    job.run_all()?
                } else if source.is_some() || loaded.is_some() {
                    // Restart with the same request identity: strict contract
                    // comparison against the manifest; mismatch refuses.
                    let original = if let Some(source_text) = source {
                        let program = self.engine.parse(&source_text)?;
                        program.function(&function).cloned().ok_or_else(|| {
                            ProtocolError::MissingFunction {
                                program: "<resume-source>".to_string(),
                                function: function.clone(),
                            }
                        })?
                    } else {
                        let name = loaded.unwrap_or_default();
                        let program = self.program(&name)?;
                        program.function(&function).cloned().ok_or_else(|| {
                            ProtocolError::MissingFunction {
                                program: name,
                                function: function.clone(),
                            }
                        })?
                    };
                    let spec = JobSpec::new("session", original, plan, verification, comparison);
                    let mut job = ResumableJob::resume(spec, &path)?;
                    job.run_all()?
                } else {
                    // Restart with no resend of the source: adopt the
                    // manifest's recorded identity and contracts.
                    let mut job = ResumableJob::reopen_recorded(&path)?;
                    job.run_all()?
                };
                Ok(Response::ResumeJob(run))
            }
            Request::List => Ok(Response::Names(self.programs.keys().cloned().collect())),
        }
    }

    pub fn get(&self, name: &str) -> Option<&Program> {
        self.programs.get(name)
    }

    pub fn len(&self) -> usize {
        self.programs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.programs.is_empty()
    }

    fn program(&self, name: &str) -> Result<&Program, ProtocolError> {
        self.programs
            .get(name)
            .ok_or_else(|| ProtocolError::MissingProgram(name.to_string()))
    }
}

impl Default for Session {
    fn default() -> Self {
        Self::new(Engine::default())
    }
}

fn validate_name(name: &str) -> Result<(), ProtocolError> {
    let valid = !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'));
    if valid {
        Ok(())
    } else {
        Err(ProtocolError::InvalidName(name.to_string()))
    }
}
