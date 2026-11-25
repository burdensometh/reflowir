mod diagnostics;
mod verifier;

pub use diagnostics::{Diagnostic, DiagnosticCode, Severity, ValidationReport};
pub use verifier::{validate_function, validate_program, VerificationOptions};

