use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use reflowir::ir::format_program;
use reflowir::parse::{format_v1, parse_program};
use reflowir::{standard_steps, Engine, JobSpec, ResumableJob, StepSpec};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("reflowir: {error}");
            ExitCode::from(2)
        }
    }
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
            for diagnostic in &report.diagnostics {
                println!("{diagnostic}");
            }
            if report.is_valid() {
                println!(
                    "valid functions={} diagnostics={}",
                    program.functions.len(),
                    report.diagnostics.len()
                );
                Ok(())
            } else {
                Err(format!(
                    "validation failed with {} errors",
                    report.errors().count()
                ))
            }
        }
        "run" => {
            let path = args.next().ok_or_else(usage)?;
            let function = args.next().unwrap_or_else(|| "main".into());
            let values = args
                .map(|value| {
                    value
                        .parse::<i64>()
                        .map_err(|_| format!("invalid integer argument `{value}`"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let source = fs::read_to_string(&path).map_err(|error| format!("{path}: {error}"))?;
            let engine = Engine::default();
            let program = engine.load(&source).map_err(|error| error.to_string())?;
            let result = engine
                .execute(&program, &function, &values)
                .map_err(|error| error.to_string())?;
            println!("return={:?}", result.returned);
            println!("printed={:?}", result.printed);
            println!("steps={}", result.steps);
            Ok(())
        }
        "rewrite" => {
            let path = args.next().ok_or_else(usage)?;
            let source = fs::read_to_string(&path).map_err(|error| format!("{path}: {error}"))?;
            let engine = Engine::default();
            let program = engine.load(&source).map_err(|error| error.to_string())?;
            let report = engine
                .rewrite(&program)
                .map_err(|error| error.to_string())?;
            print!("{}", report.text);
            Ok(())
        }
        "migrate" => {
            let path = args.next().ok_or_else(usage)?;
            let source = fs::read_to_string(&path).map_err(|error| format!("{path}: {error}"))?;
            let program = parse_program(&source).map_err(format_parse)?;
            print!("{}", format_program(&program));
            Ok(())
        }
        "emit-v1" => {
            let path = args.next().ok_or_else(usage)?;
            let source = fs::read_to_string(&path).map_err(|error| format!("{path}: {error}"))?;
            let program = parse_program(&source).map_err(format_parse)?;
            print!(
                "{}",
                format_v1(&program).map_err(|error| error.to_string())?
            );
            Ok(())
        }
        "compare" => {
            let left_path = args.next().ok_or_else(usage)?;
            let right_path = args.next().ok_or_else(usage)?;
            let function = args.next().unwrap_or_else(|| "main".into());
            let left_text =
                fs::read_to_string(&left_path).map_err(|error| format!("{left_path}: {error}"))?;
            let right_text = fs::read_to_string(&right_path)
                .map_err(|error| format!("{right_path}: {error}"))?;
            let engine = Engine::default();
            let left = engine.load(&left_text).map_err(|error| error.to_string())?;
            let right = engine
                .load(&right_text)
                .map_err(|error| error.to_string())?;
            let comparison = engine
                .compare(&left, &right, &function)
                .map_err(|error| error.to_string())?;
            println!(
                "equivalent={} checked={}",
                comparison.equivalent, comparison.checked_cases
            );
            if let Some(counterexample) = comparison.counterexample {
                println!(
                    "counterexample={:?} difference={:?}",
                    counterexample.input, counterexample.difference
                );
                return Err("programs differ".into());
            }
            Ok(())
        }
        "resume" => run_resume(args),
        "journal-inspect" => {
            let journal = args.next().ok_or_else(usage)?;
            let info = ResumableJob::inspect(&journal).map_err(|error| error.to_string())?;
            println!("journal: {} ({} bytes)", info.path.display(), info.bytes);
            if let Some(manifest) = &info.manifest {
                println!(
                    "manifest: job=`{}` function=`{}` steps={} original_chars={}",
                    manifest.job_id,
                    manifest.function,
                    manifest.steps.len(),
                    manifest.original_chars
                );
                for (index, step) in manifest.steps.iter().enumerate() {
                    println!("  plan[{index}] = {} {}", step.id, step.config);
                }
                println!("verification: {}", manifest.verification_contract);
                println!("comparison:   {}", manifest.comparison_contract);
            }
            for record in &info.records {
                println!(
                    "record seq={:<3} kind={:<15} offset={:<8} payload={:<6} step={:?}",
                    record.seq,
                    record.kind_name,
                    record.offset,
                    record.payload_len,
                    record.step_index
                );
            }
            if let Some(tail) = &info.tail {
                println!("TAIL TRUNCATION: offset={} available={} kind={:?} seq={:?} declared_len={:?} reason={:?}", tail.offset, tail.available_bytes, tail.frame_kind, tail.seq, tail.declared_len, tail.reason);
            }
            Ok(())
        }
        _ => Err(usage()),
    }
}

fn parse_plan(value: &str) -> Result<Vec<StepSpec>, String> {
    let mut plan = Vec::new();
    for id in value.split(',') {
        let id = id.trim();
        if id.is_empty() {
            continue;
        }
        plan.push(match id {
            "dead-code-elimination" => StepSpec::dead_code_elimination(true, false),
            other => StepSpec::new(other),
        });
    }
    if plan.is_empty() {
        return Err("--plan must list at least one step".into());
    }
    Ok(plan)
}

fn run_resume(args: impl Iterator<Item = String>) -> Result<(), String> {
    let mut args = args;
    let journal = args.next().ok_or_else(usage)?;
    let mut positionals = Vec::new();
    let mut plan_override: Option<Vec<StepSpec>> = None;
    for arg in args {
        if let Some(value) = arg.strip_prefix("--plan=") {
            plan_override = Some(parse_plan(value)?);
        } else if arg == "--help" || arg == "-h" {
            return Err(usage());
        } else {
            positionals.push(arg);
        }
    }
    let source_path = positionals.first().map(String::as_str);
    let function = positionals.get(1).map(String::as_str).unwrap_or("main");
    let path = PathBuf::from(&journal);

    let run = if path.exists() {
        if let Some(source_path) = source_path {
            let source = fs::read_to_string(source_path)
                .map_err(|error| format!("{source_path}: {error}"))?;
            let program = parse_program(&source).map_err(format_parse)?;
            let original = program
                .function(function)
                .cloned()
                .ok_or_else(|| format!("function `{function}` not found in {source_path}"))?;
            let plan = plan_override.unwrap_or_else(standard_steps);
            let spec = JobSpec::new(
                "cli-resume",
                original,
                plan,
                reflowir::verify::VerificationOptions::default(),
                reflowir::compare::ComparisonOptions::default(),
            );
            let mut job = ResumableJob::resume(spec, &path).map_err(|error| error.to_string())?;
            job.run_all().map_err(|error| error.to_string())?
        } else {
            if plan_override.is_some() {
                return Err(
                    "--plan cannot override the recorded plan when resuming without a source"
                        .into(),
                );
            }
            let mut job =
                ResumableJob::reopen_recorded(&path).map_err(|error| error.to_string())?;
            job.run_all().map_err(|error| error.to_string())?
        }
    } else {
        let source_path = source_path
            .ok_or_else(|| "resume: a new journal requires <source.rir> [function]".to_string())?;
        let source =
            fs::read_to_string(source_path).map_err(|error| format!("{source_path}: {error}"))?;
        let program = parse_program(&source).map_err(format_parse)?;
        let original = program
            .function(function)
            .cloned()
            .ok_or_else(|| format!("function `{function}` not found in {source_path}"))?;
        let plan = plan_override.unwrap_or_else(standard_steps);
        let spec = JobSpec::new(
            "cli-resume",
            original,
            plan,
            reflowir::verify::VerificationOptions::default(),
            reflowir::compare::ComparisonOptions::default(),
        );
        let mut job = ResumableJob::create(spec, &path).map_err(|error| error.to_string())?;
        job.run_all().map_err(|error| error.to_string())?
    };

    eprintln!(
        "resume journal={} total={} replayed={:?} committed={:?} tail={:?} truncated_to={:?}",
        path.display(),
        run.total_steps,
        run.replayed_indices,
        run.committed_indices,
        run.recovery
            .discarded_tail
            .as_ref()
            .map(|tail| format!("{:?}@{}", tail.reason, tail.offset)),
        run.recovery.truncated_file_to,
    );
    print!("{}", run.final_text);
    Ok(())
}

fn format_parse(errors: Vec<reflowir::parse::ParseError>) -> String {
    errors
        .into_iter()
        .map(|error| error.to_string())
        .collect::<Vec<_>>()
        .join("\n")
}
fn usage() -> String {
    "usage: reflowir check|run|rewrite|migrate|emit-v1|compare|resume|journal-inspect <files> [function] [integers...]".into()
}
