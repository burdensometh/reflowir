use std::fmt;

use crate::compare::{compare_functions, Comparison, ComparisonOptions};
use crate::execute::{execute, ExecutionError, ExecutionOptions, ExecutionResult, StandardHost};
use crate::ir::{format_program, Program};
use crate::parse::{parse_program, ParseError};
use crate::rewrite::{
    Canonicalize, DeadCodeElimination, GlobalValueNumbering, PassError, PassReport, Pipeline,
    SimplifyCfg,
};
use crate::verify::{validate_program, ValidationReport, VerificationOptions};

#[derive(Clone, Debug)]
pub struct EngineOptions {
    pub verification: VerificationOptions,
    pub execution: ExecutionOptions,
    pub comparison: ComparisonOptions,
    pub prove_rewrites: bool,
}
impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            verification: VerificationOptions::default(),
            execution: ExecutionOptions::default(),
            comparison: ComparisonOptions::default(),
            prove_rewrites: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RewriteReport {
    pub program: Program,
    pub passes: Vec<(String, Vec<PassReport>)>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EngineError {
    Parse(Vec<ParseError>),
    Invalid(ValidationReport),
    MissingFunction(String),
    Execute(ExecutionError),
    Rewrite(PassError),
}
impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self)
    }
}
impl std::error::Error for EngineError {}

pub struct Engine {
    options: EngineOptions,
}

impl Engine {
    pub fn new(options: EngineOptions) -> Self {
        Self { options }
    }
    pub fn options(&self) -> &EngineOptions {
        &self.options
    }
    pub fn parse(&self, source: &str) -> Result<Program, EngineError> {
        parse_program(source).map_err(EngineError::Parse)
    }
    pub fn validate(&self, program: &Program) -> ValidationReport {
        validate_program(program, &self.options.verification)
    }
    pub fn load(&self, source: &str) -> Result<Program, EngineError> {
        let program = self.parse(source)?;
        let report = self.validate(&program);
        if report.is_valid() {
            Ok(program)
        } else {
            Err(EngineError::Invalid(report))
        }
    }
    pub fn execute(
        &self,
        program: &Program,
        function: &str,
        arguments: &[i64],
    ) -> Result<ExecutionResult, EngineError> {
        let function = program
            .function(function)
            .ok_or_else(|| EngineError::MissingFunction(function.into()))?;
        execute(
            function,
            arguments,
            &self.options.execution,
            &mut StandardHost::default(),
        )
        .map_err(EngineError::Execute)
    }
    pub fn rewrite(&self, program: &Program) -> Result<RewriteReport, EngineError> {
        let mut result = program.clone();
        let mut reports = Vec::new();
        for function in &mut result.functions {
            let mut pipeline = Pipeline::new();
            pipeline.verification = self.options.verification.clone();
            pipeline.comparison = self.options.comparison.clone();
            pipeline.compare_each = self.options.prove_rewrites;
            pipeline
                .push(Canonicalize)
                .push(GlobalValueNumbering)
                .push(DeadCodeElimination::default())
                .push(SimplifyCfg)
                .push(Canonicalize);
            let function_reports = pipeline.run(function).map_err(EngineError::Rewrite)?;
            reports.push((function.name.clone(), function_reports));
        }
        let text = format_program(&result);
        Ok(RewriteReport {
            program: result,
            passes: reports,
            text,
        })
    }
    pub fn compare(
        &self,
        baseline: &Program,
        candidate: &Program,
        function: &str,
    ) -> Result<Comparison, EngineError> {
        let left = baseline
            .function(function)
            .ok_or_else(|| EngineError::MissingFunction(function.into()))?;
        let right = candidate
            .function(function)
            .ok_or_else(|| EngineError::MissingFunction(function.into()))?;
        Ok(compare_functions(left, right, &self.options.comparison))
    }
}

impl Default for Engine {
    fn default() -> Self {
        Self::new(EngineOptions::default())
    }
}
