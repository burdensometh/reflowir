use std::collections::BTreeMap;
use std::fmt;

use crate::compare::{compare_functions, ComparisonOptions, Counterexample};
use crate::ir::Function;
use crate::verify::{validate_function, VerificationOptions};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub function: String,
    pub pass: String,
    pub summary: String,
}

#[derive(Clone, Debug, Default)]
pub struct PassContext {
    pub changes: Vec<Change>,
    pub counters: BTreeMap<String, u64>,
}

impl PassContext {
    pub fn record(&mut self, function: &str, pass: &str, summary: impl Into<String>) {
        self.changes.push(Change {
            function: function.into(),
            pass: pass.into(),
            summary: summary.into(),
        });
    }
    pub fn increment(&mut self, name: &str, amount: u64) {
        *self.counters.entry(name.into()).or_default() += amount;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PassError {
    InvalidBefore {
        pass: String,
        diagnostics: Vec<String>,
    },
    InvalidAfter {
        pass: String,
        diagnostics: Vec<String>,
    },
    NotEquivalent {
        pass: String,
        counterexample: Counterexample,
    },
    Rejected {
        pass: String,
        reason: String,
    },
}
impl fmt::Display for PassError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self)
    }
}
impl std::error::Error for PassError {}

pub trait Pass: Send + Sync {
    fn name(&self) -> &'static str;
    fn run(&self, function: &mut Function, context: &mut PassContext) -> Result<bool, PassError>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PassReport {
    pub pass: String,
    pub changed: bool,
    pub changes: Vec<Change>,
}

pub struct Pipeline {
    passes: Vec<Box<dyn Pass>>,
    pub verify_each: bool,
    pub compare_each: bool,
    pub verification: VerificationOptions,
    pub comparison: ComparisonOptions,
}

impl Pipeline {
    pub fn new() -> Self {
        Self {
            passes: Vec::new(),
            verify_each: true,
            compare_each: false,
            verification: VerificationOptions::default(),
            comparison: ComparisonOptions::default(),
        }
    }
    pub fn push<P: Pass + 'static>(&mut self, pass: P) -> &mut Self {
        self.passes.push(Box::new(pass));
        self
    }
    pub fn run(&self, function: &mut Function) -> Result<Vec<PassReport>, PassError> {
        let initial = validate_function(function, &self.verification);
        if !initial.is_valid() {
            return Err(PassError::InvalidBefore {
                pass: "pipeline".into(),
                diagnostics: initial.errors().map(ToString::to_string).collect(),
            });
        }
        let mut reports = Vec::new();
        let mut context = PassContext::default();
        for pass in &self.passes {
            let before = function.clone();
            let offset = context.changes.len();
            let changed = pass.run(function, &mut context)?;
            if self.verify_each {
                let validation = validate_function(function, &self.verification);
                if !validation.is_valid() {
                    *function = before;
                    return Err(PassError::InvalidAfter {
                        pass: pass.name().into(),
                        diagnostics: validation.errors().map(ToString::to_string).collect(),
                    });
                }
            }
            if changed && self.compare_each {
                let comparison = compare_functions(&before, function, &self.comparison);
                if let Some(counterexample) = comparison.counterexample {
                    *function = before;
                    return Err(PassError::NotEquivalent {
                        pass: pass.name().into(),
                        counterexample,
                    });
                }
            }
            reports.push(PassReport {
                pass: pass.name().into(),
                changed,
                changes: context.changes[offset..].to_vec(),
            });
        }
        Ok(reports)
    }
}

impl Default for Pipeline {
    fn default() -> Self {
        Self::new()
    }
}
