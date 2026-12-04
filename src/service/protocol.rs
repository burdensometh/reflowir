use std::collections::BTreeMap;
use std::fmt;

use crate::compare::{Comparison, ComparisonOptions};
use crate::execute::ExecutionResult;
use crate::ir::{format_program, FunctionStats, Program, ProgramStats};
use crate::verify::ValidationReport;

use super::{Engine, EngineError, RewriteReport};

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
    Slice {
        source: String,
        function: String,
        target: String,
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
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProtocolError {
    Engine(EngineError),
    MissingProgram(String),
    MissingFunction {
        program: String,
        function: String,
    },
    DuplicateDestination(String),
    InvalidName(String),
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Engine(error) => write!(f, "{error}"),
            Self::MissingProgram(name) => write!(f, "program `{name}` is not loaded"),
            Self::MissingFunction { program, function } => {
                write!(f, "function `{function}` is absent from program `{program}`")
            }
            Self::DuplicateDestination(name) => {
                write!(f, "destination `{name}` already exists")
            }
            Self::InvalidName(name) => write!(f, "invalid program name `{name}`"),
        }
    }
}

impl std::error::Error for ProtocolError {}

impl From<EngineError> for ProtocolError {
    fn from(value: EngineError) -> Self {
        Self::Engine(value)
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
            Request::Format { name } => {
                Ok(Response::Text(format_program(self.program(&name)?)))
            }
            Request::Slice {
                source,
                function,
                target,
            } => {
                let program = self.engine.load(&source)?;
                let Some(function_obj) = program.function(&function) else {
                    return Err(ProtocolError::MissingFunction {
                        program: source.clone(),
                        function: function.clone(),
                    });
                };
                let slice_target = crate::analysis::SliceTarget::parse_spec(function_obj, &target)
                    .map_err(EngineError::Slice)?;
                let generated =
                    self.engine
                        .slice(&program, &function, slice_target, &Default::default())?;
                Ok(Response::Text(format_program(&generated.program)))
            }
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

