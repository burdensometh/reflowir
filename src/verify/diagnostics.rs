use std::fmt;

use crate::ir::{Origin, SourceSpan};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity { Error, Warning }

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiagnosticCode {
    DuplicateFunction,
    EmptyFunction,
    MissingEntry,
    DuplicateBlock,
    UnknownSuccessor,
    UnreachableBlock,
    DuplicateDefinition,
    UndefinedValue,
    UseBeforeDefinition,
    NonDominatingDefinition,
    PhiPredecessorMismatch,
    PhiDuplicatePredecessor,
    PhiTypeMismatch,
    OperandTypeMismatch,
    ResultTypeMismatch,
    ReturnTypeMismatch,
    InvalidConditionType,
    UnitResultBound,
    MissingResult,
    InvalidAllocation,
    InconsistentCall,
}

impl fmt::Display for DiagnosticCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{:?}", self) }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub code: DiagnosticCode,
    pub severity: Severity,
    pub function: Option<String>,
    pub block: Option<String>,
    pub span: SourceSpan,
    /// Other original-source locations this diagnostic also speaks for: the
    /// sites of nodes that were merged into (or deleted in favor of) the node
    /// the primary span points at, plus earlier conflicting definitions.
    pub related: Vec<SourceSpan>,
    pub message: String,
    pub notes: Vec<String>,
}

impl Diagnostic {
    pub fn error(code: DiagnosticCode, message: impl Into<String>) -> Self {
        Self { code, severity: Severity::Error, function: None, block: None, span: SourceSpan::UNKNOWN, related: Vec::new(), message: message.into(), notes: Vec::new() }
    }
    pub fn warning(code: DiagnosticCode, message: impl Into<String>) -> Self {
        Self { severity: Severity::Warning, ..Self::error(code, message) }
    }
    pub fn in_function(mut self, function: impl Into<String>) -> Self { self.function = Some(function.into()); self }
    pub fn in_block(mut self, block: impl Into<String>) -> Self { self.block = Some(block.into()); self }
    pub fn at(mut self, span: SourceSpan) -> Self { self.span = span; self }
    /// Anchors the diagnostic at a node's provenance: the primary span becomes
    /// the diagnostic location and every related source travels along.
    pub fn at_origin(mut self, origin: &Origin) -> Self {
        self.span = origin.primary;
        self.related.extend(origin.related.iter().copied());
        self
    }
    pub fn with_related(mut self, span: SourceSpan) -> Self {
        if !span.is_unknown() && !self.related.contains(&span) { self.related.push(span); }
        self
    }
    pub fn note(mut self, note: impl Into<String>) -> Self { self.notes.push(note.into()); self }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}[{}]", self.severity, self.code)?;
        if let Some(function) = &self.function { write!(f, " in {}", function)?; }
        if let Some(block) = &self.block { write!(f, "/{}", block)?; }
        if self.span.line > 0 { write!(f, " at {}:{}", self.span.line, self.span.column)?; }
        write!(f, ": {}", self.message)?;
        if !self.related.is_empty() {
            let related = self.related.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
            write!(f, " (related: {related})")?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ValidationReport { pub diagnostics: Vec<Diagnostic> }

impl ValidationReport {
    pub fn is_valid(&self) -> bool { !self.diagnostics.iter().any(|diagnostic| diagnostic.severity == Severity::Error) }
    pub fn errors(&self) -> impl Iterator<Item = &Diagnostic> { self.diagnostics.iter().filter(|diagnostic| diagnostic.severity == Severity::Error) }
    pub fn warnings(&self) -> impl Iterator<Item = &Diagnostic> { self.diagnostics.iter().filter(|diagnostic| diagnostic.severity == Severity::Warning) }
    pub fn push(&mut self, diagnostic: Diagnostic) { self.diagnostics.push(diagnostic); }
    pub fn extend(&mut self, other: ValidationReport) { self.diagnostics.extend(other.diagnostics); }
    pub fn sort(&mut self) {
        self.diagnostics.sort_by_key(|diagnostic| (diagnostic.span.line, diagnostic.span.column, diagnostic.severity, diagnostic.code));
    }
}

