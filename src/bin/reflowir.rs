use std::env;
use std::fs;
use std::process::ExitCode;

use reflowir::analysis::{SliceOptions, SliceTarget};
use reflowir::ir::format_program;
use reflowir::parse::{format_v1, parse_program};
use reflowir::verify::validate_program;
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
        "slice" | "slicer" | "slice-program" => run_slice(args),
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
            let comparison = engine.compare(&left, &right, &function).map_err(|error| error.to_string())?; println!("equivalent={} checked={}", comparison.equivalent, comparison.checked_cases); if let Some(counterexample) = comparison.counterexample { println!("counterexample={:?} difference={:?}", counterexample.input, counterexample.difference); return Err("programs differ".into()); } Ok(())
        }
        _ => Err(usage()),
    }
}

fn format_parse(errors: Vec<reflowir::parse::ParseError>) -> String { errors.into_iter().map(|error| error.to_string()).collect::<Vec<_>>().join("\n") }
fn usage() -> String { "usage: reflowir check|run|slice|rewrite|migrate|emit-v1|compare <files> [function] [integers...]".into() }

fn is_block_token(token: &str) -> bool {
    token
        .strip_prefix('b')
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Resolve flexible positional arguments into a target spec and a function
/// name.  Accepted target spellings include `b3:return`, `b3:print:0`,
/// `%7`, and the space-separated forms `b3 return`, `b3 print 0`.
fn resolve_target_tokens(
    tokens: &[String],
    program: &reflowir::ir::Program,
    function: &mut String,
) -> Result<Option<String>, String> {
    let mut spec: Option<String> = None;
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        let complete_spec = token.starts_with('%')
            || (token.starts_with('b') && token.contains(':'));
        if complete_spec {
            if spec.is_some() {
                return Err("more than one slice target given".into());
            }
            spec = Some(token.clone());
            index += 1;
            continue;
        }
        if program.function(token).is_some() {
            *function = token.clone();
            index += 1;
            continue;
        }
        if is_block_token(token) {
            if spec.is_some() {
                return Err("more than one slice target given".into());
            }
            let mut built = token.clone();
            index += 1;
            if index < tokens.len() && (tokens[index] == "return" || tokens[index] == "print") {
                let kind = tokens[index].clone();
                built.push(':');
                built.push_str(&kind);
                index += 1;
                if kind == "print" && index < tokens.len() && tokens[index].parse::<usize>().is_ok() {
                    built.push(':');
                    built.push_str(&tokens[index]);
                    index += 1;
                }
            }
            spec = Some(built);
            continue;
        }
        if spec.is_none() {
            // Let the target parser emit the precise diagnostic.
            spec = Some(token.clone());
            index += 1;
        } else {
            return Err(format!("unexpected positional argument `{token}`"));
        }
    }
    Ok(spec)
}

const SLICE_USAGE: &str = "usage: reflowir slice <file> <target> [function] [--check] [--out <path>] [--optimize] [--sink trap|return]\n\
       target: b<id>:return | b<id>:print | b<id>:print:<print-ordinal> | %<value-id>\n\
       positional order is flexible: the function name may appear before or after the target";

fn run_slice(mut args: impl Iterator<Item = String>) -> Result<(), String> {
    let Some(path) = args.next() else {
        return Err(SLICE_USAGE.to_string());
    };
    if path == "--help" || path == "-h" {
        println!("{SLICE_USAGE}");
        return Ok(());
    }
    let mut function = "main".to_string();
    let mut target_spec: Option<String> = None;
    let mut check_only = false;
    let mut optimize = false;
    let mut sink = reflowir::analysis::SinkBehavior::Trap;
    let mut out_path: Option<String> = None;
    let mut positionals: Vec<String> = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--check" | "--verify" => check_only = true,
            "--optimize" => optimize = true,
            "--sink" => {
                let value = args.next().ok_or_else(|| "--sink requires `trap` or `return`".to_string())?;
                sink = match value.as_str() {
                    "trap" => reflowir::analysis::SinkBehavior::Trap,
                    "return" | "neutral" => reflowir::analysis::SinkBehavior::NeutralReturn,
                    other => return Err(format!("unknown sink `{other}` (expected trap|return)")),
                };
            }
            "--out" => out_path = args.next(),
            "--target" => target_spec = args.next(),
            "--function" | "--func" => function = args.next().ok_or_else(|| "--function requires a name".to_string())?,
            "-h" | "--help" => {
                println!("{SLICE_USAGE}");
                return Ok(());
            }
            other if other.starts_with("--") => return Err(format!("unknown flag `{other}`")),
            other => positionals.push(other.to_string()),
        }
    }
    let source = fs::read_to_string(&path).map_err(|error| format!("{path}: {error}"))?;
    let program = parse_program(&source).map_err(format_parse)?;
    if target_spec.is_none() {
        target_spec = resolve_target_tokens(&positionals, &program, &mut function)?;
    } else {
        // A `--target` spec was given; remaining positionals may name the
        // function.
        for token in &positionals {
            if program.function(token).is_some() {
                function = token.clone();
            } else {
                return Err(format!("unexpected positional argument `{token}`"));
            }
        }
    }
    let spec = target_spec.ok_or_else(|| SLICE_USAGE.to_string())?;
    let Some(function_obj) = program.function(&function) else {
        return Err(format!("function `{function}` not found in {path}"));
    };
    let target = SliceTarget::parse_spec(function_obj, &spec).map_err(|error| error.to_string())?;
    let options = SliceOptions {
        sink,
        run_dce: optimize,
        ..SliceOptions::default()
    };
    let generated = reflowir::analysis::generate_slice_with_options(&program, &function, target, &options)
        .map_err(|error| error.to_string())?;
    let text = format_program(&generated.program);
    if check_only {
        let report = validate_program(&generated.program, &reflowir::verify::VerificationOptions::default());
        for diagnostic in &report.diagnostics {
            println!("{diagnostic}");
        }
        if report.is_valid() {
            let report = &generated.report;
            println!(
                "slice valid function={function} target={} reachable={} blocks={}/{} instructions={}/{} phis={}/{} sink={:?} trap_code={}",
                report.target.description(),
                report.target_reachable,
                report.core_blocks, report.source_blocks,
                report.kept_instructions, report.source_instructions,
                report.kept_phis, report.source_phis,
                report.sink_behavior, report.sink_trap_code,
            );
            Ok(())
        } else {
            Err(format!("slice failed validation with {} errors", report.errors().count()))
        }
    } else if let Some(out) = out_path {
        fs::write(&out, &text).map_err(|error| format!("{out}: {error}"))?;
        let report = &generated.report;
        println!(
            "wrote {out}: target={} reachable={} kept instructions={}/{} phis={}/{} blocks={}/{}",
            report.target.description(),
            report.target_reachable,
            report.kept_instructions, report.source_instructions,
            report.kept_phis, report.source_phis,
            report.core_blocks, report.source_blocks,
        );
        Ok(())
    } else {
        print!("{text}");
        Ok(())
    }
}

