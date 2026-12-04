use std::env;
use std::fs;
use std::process::ExitCode;

use reflowir::ir::format_program;
use reflowir::parse::{format_v1, parse_program};
use reflowir::Engine;

fn main() -> ExitCode {
    match run() { Ok(()) => ExitCode::SUCCESS, Err(error) => { eprintln!("reflowir: {error}"); ExitCode::from(2) } }
}

fn run() -> Result<(), String> {
    let mut args = env::args().skip(1);
    let command = args.next().ok_or_else(usage)?;
    match command.as_str() {
        "check" => {
            let path = args.next().ok_or_else(usage)?;
            let source = fs::read_to_string(&path).map_err(|error| format!("{path}: {error}"))?;
            let program = parse_program(&source).map_err(format_parse)?;
            let report = Engine::default().validate(&program);
            for diagnostic in &report.diagnostics { println!("{diagnostic}"); }
            if report.is_valid() { println!("valid functions={} diagnostics={}", program.functions.len(), report.diagnostics.len()); Ok(()) } else { Err(format!("validation failed with {} errors", report.errors().count())) }
        }
        "run" => {
            let path = args.next().ok_or_else(usage)?;
            let function = args.next().unwrap_or_else(|| "main".into());
            let values = args.map(|value| value.parse::<i64>().map_err(|_| format!("invalid integer argument `{value}`"))).collect::<Result<Vec<_>, _>>()?;
            let source = fs::read_to_string(&path).map_err(|error| format!("{path}: {error}"))?;
            let engine = Engine::default(); let program = engine.load(&source).map_err(|error| error.to_string())?;
            let rule = program.function(&function).map(|function| function.integer_rule).unwrap_or_default();
            let result = engine.execute(&program, &function, &values).map_err(|error| error.to_string())?;
            println!("integer_rule={rule}");
            println!("return={:?}", result.returned); println!("printed={:?}", result.printed); println!("steps={}", result.steps); Ok(())
        }
        "rewrite" => {
            let path = args.next().ok_or_else(usage)?;
            let source = fs::read_to_string(&path).map_err(|error| format!("{path}: {error}"))?;
            let engine = Engine::default(); let program = engine.load(&source).map_err(|error| error.to_string())?;
            let report = engine.rewrite(&program).map_err(|error| error.to_string())?; print!("{}", report.text); Ok(())
        }
        "migrate" => {
            let path = args.next().ok_or_else(usage)?; let source = fs::read_to_string(&path).map_err(|error| format!("{path}: {error}"))?;
            let program = parse_program(&source).map_err(format_parse)?; print!("{}", format_program(&program)); Ok(())
        }
        "emit-v1" => {
            let path = args.next().ok_or_else(usage)?; let source = fs::read_to_string(&path).map_err(|error| format!("{path}: {error}"))?;
            let program = parse_program(&source).map_err(format_parse)?; print!("{}", format_v1(&program).map_err(|error| error.to_string())?); Ok(())
        }
        "compare" => {
            let left_path = args.next().ok_or_else(usage)?; let right_path = args.next().ok_or_else(usage)?; let function = args.next().unwrap_or_else(|| "main".into());
            let left_text = fs::read_to_string(&left_path).map_err(|error| format!("{left_path}: {error}"))?; let right_text = fs::read_to_string(&right_path).map_err(|error| format!("{right_path}: {error}"))?;
            let engine = Engine::default(); let left = engine.load(&left_text).map_err(|error| error.to_string())?; let right = engine.load(&right_text).map_err(|error| error.to_string())?;
            let comparison = engine.compare(&left, &right, &function).map_err(|error| error.to_string())?;
            println!("equivalent={} checked={}", comparison.equivalent, comparison.checked_cases);
            println!("contracts: baseline={} candidate={}", comparison.contracts.baseline, comparison.contracts.candidate);
            if let Some(note) = comparison.contracts.mismatch_note() { println!("contract-note: {note}"); }
            if let Some(counterexample) = comparison.counterexample {
                println!("counterexample={:?} difference={:?}", counterexample.input, counterexample.difference);
                return Err("programs differ".into());
            }
            Ok(())
        }
        "extract" => {
            // Prints a standalone, savable v2 program containing one function.
            // The function's `integer=` header attribute travels with it, so the
            // arithmetic contract survives independent extraction and reopen.
            let path = args.next().ok_or_else(usage)?;
            let function = args.next().unwrap_or_else(|| "main".into());
            let source = fs::read_to_string(&path).map_err(|error| format!("{path}: {error}"))?;
            let program = parse_program(&source).map_err(format_parse)?;
            let extracted = program
                .function(&function)
                .ok_or_else(|| format!("function `{function}` not found in {path}"))?
                .clone();
            let standalone = reflowir::ir::Program { format_version: 2, functions: vec![extracted], metadata: std::collections::BTreeMap::new() };
            print!("{}", format_program(&standalone));
            Ok(())
        }
        _ => Err(usage()),
    }
}

fn format_parse(errors: Vec<reflowir::parse::ParseError>) -> String { errors.into_iter().map(|error| error.to_string()).collect::<Vec<_>>().join("\n") }
fn usage() -> String { "usage: reflowir check|run|rewrite|migrate|emit-v1|compare|extract <files> [function] [integers...]".into() }

