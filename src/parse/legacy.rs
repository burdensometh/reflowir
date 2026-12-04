use std::collections::{BTreeMap, HashMap};
use std::fmt::{self, Write};

use crate::ir::{
    BinaryOp, Block, BlockId, Edge, Function, Instruction, Opcode, Origin, Parameter, Phi,
    PhiIncoming, Program, SourceSpan, Terminator, Type, ValueId,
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

/// One legacy source row: the trimmed code, plus the byte offset where it
/// starts in the raw line so token positions map back to 1-based columns of
/// the original v1 text.
#[derive(Clone, Copy)]
struct Row<'a> {
    number: usize,
    text: &'a str,
    offset: usize,
}

impl Row<'_> {
    fn span_at(&self, at: usize, length: usize) -> SourceSpan {
        SourceSpan::new(self.number, self.offset + at + 1, length)
    }

    fn find_token(&self, token: &str, from: usize) -> Option<usize> {
        self.text.get(from..)?.find(token).map(|index| from + index)
    }
}

/// Parses ReflowIR v1.  The old format used labels for phi predecessors and
/// allowed only integer, branch, and print instructions.  Migration resolves
/// labels to stable block identifiers before returning a v2 in-memory program.
/// Every value, phi input, and terminator edge keeps the line/column it had in
/// the v1 text, so later diagnostics still point at the author's original
/// input rather than at any reprinted form.
pub fn parse_v1(source: &str) -> Result<Program, LegacyError> {
    let rows = source
        .lines()
        .enumerate()
        .map(|(index, raw)| {
            let code = raw.split('#').next().unwrap_or("");
            let offset = code.len() - code.trim_start().len();
            Row {
                number: index + 1,
                text: code.trim(),
                offset,
            }
        })
        .filter(|row| !row.text.is_empty())
        .collect::<Vec<_>>();
    if rows.is_empty() {
        return Err(error(1, "empty legacy program"));
    }
    let mut cursor = usize::from(rows[0].text == "format 1");
    let mut functions = Vec::new();
    while cursor < rows.len() {
        let header = rows[cursor];
        let Some(name) = header.text.strip_prefix("function ") else {
            return Err(error(header.number, "expected `function <name>`"));
        };
        cursor += 1;
        let mut entry_name = "entry".to_string();
        if cursor < rows.len() {
            if let Some(value) = rows[cursor].text.strip_prefix("entry ") {
                entry_name = value.trim().to_string();
                cursor += 1;
            }
        }
        let mut raw_blocks = Vec::<LegacyBlock>::new();
        let mut current: Option<LegacyBlock> = None;
        while cursor < rows.len() {
            let row = rows[cursor];
            cursor += 1;
            if row.text == "end" {
                if let Some(block) = current.take() { raw_blocks.push(block); }
                break;
            }
            if let Some(name) = row.text.strip_prefix("block ") {
                if let Some(block) = current.take() { raw_blocks.push(block); }
                let label = name.trim();
                let position = row.find_token(label, 6).unwrap_or(6);
                current = Some(LegacyBlock {
                    name: label.to_string(),
                    origin: Origin::new(row.span_at(position, label.len())),
                    statements: Vec::new(),
                });
            } else if let Some(block) = current.as_mut() {
                block.statements.push(row);
            } else {
                return Err(error(row.number, "legacy statement appears before block"));
            }
        }
        let labels = raw_blocks.iter().enumerate().map(|(index, block)| (block.name.clone(), BlockId(index as u32))).collect::<HashMap<_, _>>();
        let entry = labels.get(&entry_name).copied().ok_or_else(|| error(header.number, format!("unknown entry label `{entry_name}`")))?;
        let mut blocks = Vec::new();
        for (index, raw) in raw_blocks.into_iter().enumerate() {
            blocks.push(convert_block(raw, BlockId(index as u32), &labels)?);
        }
        functions.push(Function { name: name.trim().to_string(), parameters: Vec::<Parameter>::new(), return_type: Type::I64, entry, blocks });
    }
    Ok(Program { format_version: 2, functions, metadata: BTreeMap::from([("migrated_from".to_string(), "1".to_string())]) })
}

struct LegacyBlock<'a> {
    name: String,
    origin: Origin,
    statements: Vec<Row<'a>>,
}

fn convert_block(raw: LegacyBlock<'_>, id: BlockId, labels: &HashMap<String, BlockId>) -> Result<Block, LegacyError> {
    let mut phis = Vec::new();
    let mut instructions = Vec::new();
    let mut terminator = None;
    let mut terminator_origin = Origin::UNKNOWN;
    for row in raw.statements {
        let text = row.text;
        if let Some(rest) = text.strip_prefix("jump ") {
            let target = rest.trim();
            let position = row.find_token(target, 5).unwrap_or(5);
            let edge = Edge::new(label(labels, target, row.number)?)
                .with_origin(Origin::new(row.span_at(position, target.len())));
            terminator = Some(Terminator::Jump(edge));
            terminator_origin = Origin::new(row.span_at(0, text.len()));
            continue;
        }
        if let Some(rest) = text.strip_prefix("branch ") {
            let parts = rest.split_whitespace().collect::<Vec<_>>();
            if parts.len() != 3 { return Err(error(row.number, "legacy branch needs condition and two labels")); }
            let mut cursor = row.find_token(parts[0], 7).map(|index| index + parts[0].len()).unwrap_or(7);
            let mut edge = |index: usize| -> Result<Edge, LegacyError> {
                let token = parts[index];
                let position = row.find_token(token, cursor).unwrap_or(cursor);
                cursor = position + token.len();
                Ok(Edge::new(label(labels, token, row.number)?)
                    .with_origin(Origin::new(row.span_at(position, token.len()))))
            };
            let then_edge = edge(1)?;
            let else_edge = edge(2)?;
            terminator = Some(Terminator::Branch {
                condition: value(parts[0], row.number)?,
                then_edge,
                else_edge,
            });
            terminator_origin = Origin::new(row.span_at(0, text.len()));
            continue;
        }
        if let Some(rest) = text.strip_prefix("return") {
            let rest = rest.trim();
            terminator = Some(Terminator::Return(if rest.is_empty() { None } else { Some(value(rest, row.number)?) }));
            terminator_origin = Origin::new(row.span_at(0, text.len()));
            continue;
        }
        if let Some(rest) = text.strip_prefix("trap ") {
            terminator = Some(Terminator::Trap(rest.parse().map_err(|_| error(row.number, "invalid trap code"))?));
            terminator_origin = Origin::new(row.span_at(0, text.len()));
            continue;
        }
        let (binding, expression) = text.split_once('=').ok_or_else(|| error(row.number, "legacy instruction requires result"))?;
        let binding = binding.trim();
        let result = value(binding, row.number)?;
        let result_origin = Origin::new(row.span_at(0, binding.len()));
        let expression = expression.trim();
        if let Some(list) = expression.strip_prefix("phi ") {
            let mut incoming = Vec::new();
            let mut cursor = row.find_token("phi ", 0).map(|index| index + 4).unwrap_or(0);
            for item in list.split(',') {
                let item = item.trim();
                let (pred, val) = item.split_once(':').ok_or_else(|| error(row.number, "legacy phi needs label:value inputs"))?;
                let position = row.find_token(item, cursor).unwrap_or(cursor);
                cursor = position + item.len();
                incoming.push(PhiIncoming {
                    predecessor: label(labels, pred.trim(), row.number)?,
                    value: value(val.trim(), row.number)?,
                    origin: Origin::new(row.span_at(position, item.len())),
                });
            }
            phis.push(Phi { result, ty: Type::I64, incoming, origin: result_origin });
            continue;
        }
        let (name, rest) = expression.split_once(' ').unwrap_or((expression, ""));
        let opcode = match name {
            "const" => Opcode::Const(rest.parse().map_err(|_| error(row.number, "invalid constant"))?),
            "copy" => Opcode::Copy(value(rest, row.number)?),
            "print" => Opcode::Print(value(rest, row.number)?),
            op => {
                let op = BinaryOp::parse(op).ok_or_else(|| error(row.number, format!("unknown legacy opcode `{op}`")))?;
                let args = rest.split_whitespace().collect::<Vec<_>>();
                if args.len() != 2 { return Err(error(row.number, "legacy binary operation needs two operands")); }
                Opcode::Binary { op, lhs: value(args[0], row.number)?, rhs: value(args[1], row.number)? }
            }
        };
        instructions.push(Instruction { result: Some(result), ty: opcode.result_type(), opcode, origin: result_origin });
    }
    Ok(Block {
        id,
        name: raw.name,
        phis,
        instructions,
        terminator: terminator.unwrap_or(Terminator::Trap(9001)),
        origin: raw.origin,
        terminator_origin,
    })
}

pub fn format_v1(program: &Program) -> Result<String, LegacyError> {
    let mut out = String::from("format 1\n");
    for function in &program.functions {
        if !function.parameters.is_empty() { return Err(error(0, "v1 cannot represent parameters")); }
        let names = function.blocks.iter().map(|block| (block.id, block.name.as_str())).collect::<BTreeMap<_, _>>();
        writeln!(&mut out, "function {}", function.name).unwrap();
        writeln!(&mut out, "entry {}", names.get(&function.entry).ok_or_else(|| error(0, "entry block missing"))?).unwrap();
        for block in &function.blocks {
            writeln!(&mut out, "block {}", block.name).unwrap();
            for phi in &block.phis {
                let inputs = phi.incoming.iter().map(|incoming| Ok(format!("{}:{}", names.get(&incoming.predecessor).ok_or_else(|| error(0, "phi predecessor missing"))?, incoming.value))).collect::<Result<Vec<_>, LegacyError>>()?.join(", ");
                writeln!(&mut out, "{} = phi {}", phi.result, inputs).unwrap();
            }
            for inst in &block.instructions {
                let result = inst.result.ok_or_else(|| error(0, "v1 cannot represent result-free instruction"))?;
                match &inst.opcode {
                    Opcode::Const(v) => writeln!(&mut out, "{} = const {}", result, v).unwrap(),
                    Opcode::Copy(v) => writeln!(&mut out, "{} = copy {}", result, v).unwrap(),
                    Opcode::Binary { op, lhs, rhs } => writeln!(&mut out, "{} = {} {} {}", result, op, lhs, rhs).unwrap(),
                    _ => return Err(error(0, "v1 cannot represent this opcode")),
                }
            }
            match &block.terminator {
                Terminator::Jump(edge) => writeln!(&mut out, "jump {}", names.get(&edge.target).ok_or_else(|| error(0, "target missing"))?).unwrap(),
                Terminator::Branch { condition, then_edge, else_edge } => writeln!(&mut out, "branch {} {} {}", condition, names.get(&then_edge.target).ok_or_else(|| error(0, "target missing"))?, names.get(&else_edge.target).ok_or_else(|| error(0, "target missing"))?).unwrap(),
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
    text.trim().strip_prefix('%').and_then(|v| v.parse::<u32>().ok()).map(ValueId).ok_or_else(|| error(line, format!("invalid value `{text}`")))
}

fn label(labels: &HashMap<String, BlockId>, name: &str, line: usize) -> Result<BlockId, LegacyError> {
    labels.get(name).copied().ok_or_else(|| error(line, format!("unknown label `{name}`")))
}

fn error(line: usize, message: impl Into<String>) -> LegacyError { LegacyError { line, message: message.into() } }
