use std::fmt::Write;

use super::{format_prov_comment, BlockId, Effect, Function, Opcode, Program, Terminator, ValueId};

pub fn format_program(program: &Program) -> String {
    let mut out = String::new();
    let _ = writeln!(&mut out, "reflow {}", program.format_version);
    for (key, value) in &program.metadata {
        let _ = writeln!(&mut out, "meta {}={}", escape(key), escape(value));
    }
    for function in &program.functions {
        if !out.ends_with("\n\n") {
            out.push('\n');
        }
        out.push_str(&format_function(function));
    }
    out
}

pub fn format_function(function: &Function) -> String {
    let mut out = String::new();
    let params = function
        .parameters
        .iter()
        .map(|parameter| format!("{}:{}", parameter.value, parameter.ty))
        .collect::<Vec<_>>()
        .join(", ");
    let _ = write!(
        &mut out,
        "func {}({}) -> {} entry {} {{",
        function.name, params, function.return_type, function.entry
    );
    let parameter_origins = function
        .parameters
        .iter()
        .map(|parameter| parameter.origin.clone())
        .collect::<Vec<_>>();
    push_prov(&mut out, format_prov_comment(None, None, None, Some(&parameter_origins)));
    out.push('\n');
    for block in &function.blocks {
        let _ = write!(&mut out, "  block {} \"{}\":", block.id, escape(&block.name));
        push_prov(&mut out, format_prov_comment(Some(&block.origin), None, None, None));
        out.push('\n');
        for phi in &block.phis {
            let incoming = phi
                .incoming
                .iter()
                .map(|item| format!("{}:{}", item.predecessor, item.value))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = write!(
                &mut out,
                "    {}:{} = phi [{}]",
                phi.result, phi.ty, incoming
            );
            let input_origins = phi
                .incoming
                .iter()
                .map(|item| item.origin.clone())
                .collect::<Vec<_>>();
            push_prov(&mut out, format_prov_comment(Some(&phi.origin), Some(&input_origins), None, None));
            out.push('\n');
        }
        for instruction in &block.instructions {
            out.push_str("    ");
            if let Some(result) = instruction.result {
                let _ = write!(&mut out, "{}:{} = ", result, instruction.ty);
            }
            format_opcode(&mut out, &instruction.opcode);
            push_prov(&mut out, format_prov_comment(Some(&instruction.origin), None, None, None));
            out.push('\n');
        }
        out.push_str("    ");
        format_terminator(&mut out, &block.terminator);
        let edge_origins = block
            .terminator
            .edges()
            .into_iter()
            .map(|edge| edge.origin.clone())
            .collect::<Vec<_>>();
        push_prov(&mut out, format_prov_comment(Some(&block.terminator_origin), None, Some(&edge_origins), None));
        out.push('\n');
    }
    out.push_str("}\n");
    out
}

fn push_prov(out: &mut String, comment: Option<String>) {
    if let Some(comment) = comment {
        let _ = write!(out, "  # {comment}");
    }
}

fn format_opcode(out: &mut String, opcode: &Opcode) {
    match opcode {
        Opcode::Const(value) => {
            let _ = write!(out, "const {}", value);
        }
        Opcode::Binary { op, lhs, rhs } => {
            let _ = write!(out, "{} {}, {}", op, lhs, rhs);
        }
        Opcode::Copy(value) => {
            let _ = write!(out, "copy {}", value);
        }
        Opcode::Select {
            condition,
            when_true,
            when_false,
        } => {
            let _ = write!(out, "select {}, {}, {}", condition, when_true, when_false);
        }
        Opcode::Alloc { cells } => {
            let _ = write!(out, "alloc {}", cells);
        }
        Opcode::Load { address, volatile } => {
            let _ = write!(out, "load {}{}", address, if *volatile { " volatile" } else { "" });
        }
        Opcode::Store {
            address,
            value,
            volatile,
        } => {
            let _ = write!(
                out,
                "store {}, {}{}",
                address,
                value,
                if *volatile { " volatile" } else { "" }
            );
        }
        Opcode::Call {
            function,
            arguments,
            effect,
        } => {
            let args = arguments
                .iter()
                .map(ValueId::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            let _ = write!(out, "call {}({}) effect={}", function, args, effect_name(*effect));
        }
        Opcode::Print(value) => {
            let _ = write!(out, "print {}", value);
        }
        Opcode::Assert { condition, code } => {
            let _ = write!(out, "assert {} code={}", condition, code);
        }
    }
}

fn format_terminator(out: &mut String, terminator: &Terminator) {
    match terminator {
        Terminator::Jump(edge) => {
            let _ = write!(out, "jump {}", edge.target);
        }
        Terminator::Branch {
            condition,
            then_edge,
            else_edge,
        } => {
            let _ = write!(out, "branch {}, {}, {}", condition, then_edge.target, else_edge.target);
        }
        Terminator::Return(Some(value)) => {
            let _ = write!(out, "return {}", value);
        }
        Terminator::Return(None) => out.push_str("return"),
        Terminator::Trap(code) => {
            let _ = write!(out, "trap {}", code);
        }
    }
}

fn effect_name(effect: Effect) -> &'static str {
    match effect {
        Effect::Pure => "pure",
        Effect::Read => "read",
        Effect::Write => "write",
        Effect::Io => "io",
        Effect::Control => "control",
    }
}

fn escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

#[allow(dead_code)]
fn _block_name(id: BlockId) -> String {
    id.to_string()
}
