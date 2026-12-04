use std::collections::{BTreeMap, HashMap};
use std::fmt::{self, Write};

use crate::ir::{
    BinaryOp, Block, BlockId, Function, Instruction, Opcode, Parameter, Phi, PhiIncoming, Program,
    SourceSpan, Terminator, Type, ValueId,
};

use super::ParseError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyError {
    pub line: usize,
    pub message: String,
}

impl LegacyError {
    pub(crate) fn into_parse(self) -> ParseError {
        ParseError {
            span: SourceSpan::new(self.line, 1, 1),
            message: self.message,
        }
    }
}

impl fmt::Display for LegacyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.line, self.message)
    }
}

impl std::error::Error for LegacyError {}

/// Parses ReflowIR v1.  The old format used labels for phi predecessors and
/// allowed only integer, branch, and print instructions.  Migration resolves
/// labels to stable block identifiers before returning a v2 in-memory program.
pub fn parse_v1(source: &str) -> Result<Program, LegacyError> {
    let rows = source
        .lines()
        .enumerate()
        .map(|(index, raw)| (index + 1, raw.split('#').next().unwrap_or("").trim()))
        .filter(|(_, line)| !line.is_empty())
        .collect::<Vec<_>>();
    if rows.is_empty() {
        return Err(error(1, "empty legacy program"));
    }
    let mut cursor = usize::from(rows[0].1 == "format 1");
    let mut functions = Vec::new();
    while cursor < rows.len() {
        let (line_no, header) = rows[cursor];
        let Some(name) = header.strip_prefix("function ") else {
            return Err(error(line_no, "expected `function <name>`"));
        };
        cursor += 1;
        let mut entry_name = "entry".to_string();
        if cursor < rows.len() {
            if let Some(value) = rows[cursor].1.strip_prefix("entry ") {
                entry_name = value.trim().to_string();
                cursor += 1;
            }
        }
        let mut raw_blocks = Vec::<LegacyBlock>::new();
        let mut current: Option<LegacyBlock> = None;
        while cursor < rows.len() {
            let (number, text) = rows[cursor];
            cursor += 1;
            if text == "end" {
                if let Some(block) = current.take() {
                    raw_blocks.push(block);
                }
                break;
            }
            if let Some(name) = text.strip_prefix("block ") {
                if let Some(block) = current.take() {
                    raw_blocks.push(block);
                }
                current = Some(LegacyBlock {
                    name: name.trim().to_string(),
                    line: number,
                    statements: Vec::new(),
                });
            } else if let Some(block) = current.as_mut() {
                block.statements.push((number, text.to_string()));
            } else {
                return Err(error(number, "legacy statement appears before block"));
            }
        }
        let labels = raw_blocks
            .iter()
            .enumerate()
            .map(|(index, block)| (block.name.clone(), BlockId(index as u32)))
            .collect::<HashMap<_, _>>();
        let entry = labels
            .get(&entry_name)
            .copied()
            .ok_or_else(|| error(line_no, format!("unknown entry label `{entry_name}`")))?;
        let mut blocks = Vec::new();
        for (index, raw) in raw_blocks.into_iter().enumerate() {
            blocks.push(convert_block(raw, BlockId(index as u32), &labels)?);
        }
        functions.push(Function {
            name: name.trim().to_string(),
            parameters: Vec::<Parameter>::new(),
            return_type: Type::I64,
            entry,
            blocks,
        });
    }
    Ok(Program {
        format_version: 2,
        functions,
        metadata: BTreeMap::from([("migrated_from".to_string(), "1".to_string())]),
    })
}

struct LegacyBlock {
    name: String,
    line: usize,
    statements: Vec<(usize, String)>,
}

fn convert_block(
    raw: LegacyBlock,
    id: BlockId,
    labels: &HashMap<String, BlockId>,
) -> Result<Block, LegacyError> {
    let mut phis = Vec::new();
    let mut instructions = Vec::new();
    let mut terminator = None;
    for (line, text) in raw.statements {
        if let Some(rest) = text.strip_prefix("jump ") {
            terminator = Some(Terminator::Jump(label(labels, rest.trim(), line)?));
            continue;
        }
        if let Some(rest) = text.strip_prefix("branch ") {
            let parts = rest.split_whitespace().collect::<Vec<_>>();
            if parts.len() != 3 {
                return Err(error(line, "legacy branch needs condition and two labels"));
            }
            terminator = Some(Terminator::Branch {
                condition: value(parts[0], line)?,
                then_block: label(labels, parts[1], line)?,
                else_block: label(labels, parts[2], line)?,
            });
            continue;
        }
        if let Some(rest) = text.strip_prefix("return") {
            let rest = rest.trim();
            terminator = Some(Terminator::Return(if rest.is_empty() {
                None
            } else {
                Some(value(rest, line)?)
            }));
            continue;
        }
        if let Some(rest) = text.strip_prefix("trap ") {
            terminator = Some(Terminator::Trap(
                rest.parse().map_err(|_| error(line, "invalid trap code"))?,
            ));
            continue;
        }
        let (binding, expression) = text
            .split_once('=')
            .ok_or_else(|| error(line, "legacy instruction requires result"))?;
        let result = value(binding.trim(), line)?;
        let expression = expression.trim();
        if let Some(list) = expression.strip_prefix("phi ") {
            let mut incoming = Vec::new();
            for item in list.split(',') {
                let (pred, val) = item
                    .trim()
                    .split_once(':')
                    .ok_or_else(|| error(line, "legacy phi needs label:value inputs"))?;
                incoming.push(PhiIncoming {
                    predecessor: label(labels, pred.trim(), line)?,
                    value: value(val.trim(), line)?,
                });
            }
            phis.push(Phi {
                result,
                ty: Type::I64,
                incoming,
                span: SourceSpan::new(line, 1, text.len()),
            });
            continue;
        }
        let (name, rest) = expression.split_once(' ').unwrap_or((expression, ""));
        let opcode = match name {
            "const" => Opcode::Const(rest.parse().map_err(|_| error(line, "invalid constant"))?),
            "copy" => Opcode::Copy(value(rest, line)?),
            "print" => Opcode::Print(value(rest, line)?),
            op => {
                let op = BinaryOp::parse(op)
                    .ok_or_else(|| error(line, format!("unknown legacy opcode `{op}`")))?;
                let args = rest.split_whitespace().collect::<Vec<_>>();
                if args.len() != 2 {
                    return Err(error(line, "legacy binary operation needs two operands"));
                }
                Opcode::Binary {
                    op,
                    lhs: value(args[0], line)?,
                    rhs: value(args[1], line)?,
                }
            }
        };
        instructions.push(Instruction {
            result: Some(result),
            ty: opcode.result_type(),
            opcode,
            span: SourceSpan::new(line, 1, text.len()),
        });
    }
    Ok(Block {
        id,
        name: raw.name,
        phis,
        instructions,
        terminator: terminator.unwrap_or(Terminator::Trap(9001)),
        span: SourceSpan::new(raw.line, 1, 1),
    })
}

pub fn format_v1(program: &Program) -> Result<String, LegacyError> {
    let mut out = String::from("format 1\n");
    for function in &program.functions {
        if !function.parameters.is_empty() {
            return Err(error(0, "v1 cannot represent parameters"));
        }
        let names = function
            .blocks
            .iter()
            .map(|block| (block.id, block.name.as_str()))
            .collect::<BTreeMap<_, _>>();
        writeln!(&mut out, "function {}", function.name).unwrap();
        writeln!(
            &mut out,
            "entry {}",
            names
                .get(&function.entry)
                .ok_or_else(|| error(0, "entry block missing"))?
        )
        .unwrap();
        for block in &function.blocks {
            writeln!(&mut out, "block {}", block.name).unwrap();
            for phi in &block.phis {
                let inputs = phi
                    .incoming
                    .iter()
                    .map(|incoming| {
                        Ok(format!(
                            "{}:{}",
                            names
                                .get(&incoming.predecessor)
                                .ok_or_else(|| error(0, "phi predecessor missing"))?,
                            incoming.value
                        ))
                    })
                    .collect::<Result<Vec<_>, LegacyError>>()?
                    .join(", ");
                writeln!(&mut out, "{} = phi {}", phi.result, inputs).unwrap();
            }
            for inst in &block.instructions {
                let result = inst
                    .result
                    .ok_or_else(|| error(0, "v1 cannot represent result-free instruction"))?;
                match &inst.opcode {
                    Opcode::Const(v) => writeln!(&mut out, "{} = const {}", result, v).unwrap(),
                    Opcode::Copy(v) => writeln!(&mut out, "{} = copy {}", result, v).unwrap(),
                    Opcode::Binary { op, lhs, rhs } => {
                        writeln!(&mut out, "{} = {} {} {}", result, op, lhs, rhs).unwrap()
                    }
                    _ => return Err(error(0, "v1 cannot represent this opcode")),
                }
            }
            match &block.terminator {
                Terminator::Jump(target) => writeln!(
                    &mut out,
                    "jump {}",
                    names
                        .get(target)
                        .ok_or_else(|| error(0, "target missing"))?
                )
                .unwrap(),
                Terminator::Branch {
                    condition,
                    then_block,
                    else_block,
                } => writeln!(
                    &mut out,
                    "branch {} {} {}",
                    condition,
                    names
                        .get(then_block)
                        .ok_or_else(|| error(0, "target missing"))?,
                    names
                        .get(else_block)
                        .ok_or_else(|| error(0, "target missing"))?
                )
                .unwrap(),
                Terminator::Return(Some(value)) => writeln!(&mut out, "return {}", value).unwrap(),
                Terminator::Return(None) => out.push_str("return\n"),
                Terminator::Trap(code) => writeln!(&mut out, "trap {}", code).unwrap(),
            }
        }
        out.push_str("end\n");
    }
    Ok(out)
}

fn value(text: &str, line: usize) -> Result<ValueId, LegacyError> {
    text.trim()
        .strip_prefix('%')
        .and_then(|v| v.parse::<u32>().ok())
        .map(ValueId)
        .ok_or_else(|| error(line, format!("invalid value `{text}`")))
}

fn label(
    labels: &HashMap<String, BlockId>,
    name: &str,
    line: usize,
) -> Result<BlockId, LegacyError> {
    labels
        .get(name)
        .copied()
        .ok_or_else(|| error(line, format!("unknown label `{name}`")))
}

fn error(line: usize, message: impl Into<String>) -> LegacyError {
    LegacyError {
        line,
        message: message.into(),
    }
}
