use crate::execute::{execute, ExecutionError, ExecutionOptions, ExecutionResult, StandardHost};
use crate::ir::Function;

use super::{InputDomain, InputGenerator};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComparisonOptions {
    pub domains: Vec<InputDomain>,
    pub execution: ExecutionOptions,
    pub compare_memory: bool,
    pub compare_trace: bool,
    pub max_cases: usize,
}
impl Default for ComparisonOptions {
    fn default() -> Self {
        Self {
            domains: Vec::new(),
            execution: ExecutionOptions::default(),
            compare_memory: true,
            compare_trace: true,
            max_cases: 10_000,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Difference {
    Return,
    Printed,
    Memory,
    ObservableTrace,
    Failure,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Counterexample {
    pub input: Vec<i64>,
    pub difference: Difference,
    pub baseline: Result<ExecutionResult, ExecutionError>,
    pub candidate: Result<ExecutionResult, ExecutionError>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Comparison {
    pub checked_cases: usize,
    pub equivalent: bool,
    pub counterexample: Option<Counterexample>,
}

pub fn compare_functions(
    baseline: &Function,
    candidate: &Function,
    options: &ComparisonOptions,
) -> Comparison {
    let domains = if options.domains.is_empty() {
        baseline
            .parameters
            .iter()
            .map(|_| InputDomain::bounded(-2, 2))
            .collect()
    } else {
        options.domains.clone()
    };
    let mut checked = 0usize;
    for input in InputGenerator::new(domains).take(options.max_cases) {
        checked += 1;
        let left = execute(
            baseline,
            &input,
            &options.execution,
            &mut StandardHost::default(),
        );
        let right = execute(
            candidate,
            &input,
            &options.execution,
            &mut StandardHost::default(),
        );
        if let Some(difference) = difference(&left, &right, options) {
            return Comparison {
                checked_cases: checked,
                equivalent: false,
                counterexample: Some(Counterexample {
                    input,
                    difference,
                    baseline: left,
                    candidate: right,
                }),
            };
        }
    }
    Comparison {
        checked_cases: checked,
        equivalent: true,
        counterexample: None,
    }
}

fn difference(
    left: &Result<ExecutionResult, ExecutionError>,
    right: &Result<ExecutionResult, ExecutionError>,
    options: &ComparisonOptions,
) -> Option<Difference> {
    match (left, right) {
        (Err(left), Err(right)) => (left != right).then_some(Difference::Failure),
        (Err(_), Ok(_)) | (Ok(_), Err(_)) => Some(Difference::Failure),
        (Ok(left), Ok(right)) => {
            if left.returned != right.returned {
                Some(Difference::Return)
            } else if left.printed != right.printed {
                Some(Difference::Printed)
            } else if options.compare_memory && left.memory != right.memory {
                Some(Difference::Memory)
            } else if options.compare_trace && left.trace.observable() != right.trace.observable() {
                Some(Difference::ObservableTrace)
            } else {
                None
            }
        }
    }
}
