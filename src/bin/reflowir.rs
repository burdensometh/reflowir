use std::env;
use std::fs;
use std::process::ExitCode;

use reflowir::ir::{format_program, BlockId};
use reflowir::parse::{format_v1, parse_program};
use reflowir::rewrite::split_critical_edge;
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
            let result = engine.execute(&program, &function, &values).map_err(|error| error.to_string())?;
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
        "split-edge" => {
            let path = args.next().ok_or_else(usage)?;
            let from_text = args.next().ok_or_else(|| "usage: reflowir split-edge <file> <from-block> <to-block> [function]".to_string())?;
            let to_text = args.next().ok_or_else(|| "usage: reflowir split-edge <file> <from-block> <to-block> [function]".to_string())?;
            let function = args.next().unwrap_or_else(|| "main".into());
            let source = fs::read_to_string(&path).map_err(|error| format!("{path}: {error}"))?;
            let engine = Engine::default();
            let mut program = engine.load(&source).map_err(|error| error.to_string())?;
            let from = parse_block_arg(&from_text)?;
            let to = parse_block_arg(&to_text)?;
            let function_ref = program.function_mut(&function).ok_or_else(|| format!("missing function `{function}`"))?;
            let relay = split_critical_edge(function_ref, from, to).map_err(|error| error.to_string())?;
            print!("{}", format_program(&program));
            eprintln!("split edge {from}->{to} into relay {relay}");
            Ok(())
        }
        "emit-v1" => {
            let path = args.next().ok_or_else(usage)?; let source = fs::read_to_string(&path).map_err(|error| format!("{path}: {error}"))?;
            let program = parse_program(&source).map_err(format_parse)?; print!("{}", format_v1(&program).map_err(|error| error.to_string())?); Ok(())
        }
        "compare" => {
            let left_path = args.next().ok_or_else(usage)?; let right_path = args.next().ok_or_else(usage)?; let function = args.next().unwrap_or_else(|| "main".into());
            let left_text = fs::read_to_string(&left_path).map_err(|error| format!("{left_path}: {error}"))?; let right_text = fs::read_to_string(&right_path).map_err(|error| format!("{right_path}: {error}"))?;
            let engine = Engine::default(); let left = engine.load(&left_text).map_err(|error| error.to_string())?; let right = engine.load(&right_text).map_err(|error| error.to_string())?;
            let comparison = engine.compare(&left, &right, &function).map_err(|error| error.to_string())?; println!("equivalent={} checked={}", comparison.equivalent, comparison.checked_cases); if let Some(counterexample) = comparison.counterexample { println!("counterexample={:?} difference={:?}", counterexample.input, counterexample.difference); return Err("programs differ".into()); } Ok(())
        }
        _ => Err(usage()),
    }
}

fn format_parse(errors: Vec<reflowir::parse::ParseError>) -> String { errors.into_iter().map(|error| error.to_string()).collect::<Vec<_>>().join("\n") }
fn parse_block_arg(text: &str) -> Result<BlockId, String> {
    let digits = text.strip_prefix('b').unwrap_or(text);
    digits.parse::<u32>().map(BlockId).map_err(|_| format!("invalid block id `{text}`"))
}
fn usage() -> String { "usage: reflowir check|run|rewrite|migrate|emit-v1|compare|split-edge <files> [function] [integers...]".into() }

