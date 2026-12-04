use std::collections::BTreeMap;
use std::fmt;

use crate::ir::{
    parse_prov_comment, BinaryOp, Block, BlockId, Edge, Effect, Function, Instruction, Opcode,
    Origin, Parameter, Phi, PhiIncoming, Program, ProvAnnotation, SourceSpan, Terminator, Type,
    ValueId,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub span: SourceSpan,
    pub message: String,
}

impl ParseError {
    fn at(line: usize, column: usize, message: impl Into<String>) -> Self {
        Self {
            span: SourceSpan::new(line, column, 1),
            message: message.into(),
        }
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.span.line, self.span.column, self.message)
    }
}

impl std::error::Error for ParseError {}

/// One source line.  `text` is the code with comments and surrounding
/// whitespace stripped; `offset` is the byte index where `text` starts in the
/// raw line, so token positions inside `text` map back to 1-based source
/// columns.  `comment` is the raw comment body, which may carry a provenance
/// annotation emitted by a previous format.
#[derive(Clone)]
struct Line<'a> {
    number: usize,
    text: &'a str,
    offset: usize,
    comment: Option<&'a str>,
}

impl Line<'_> {
    /// Builds a span from a byte range inside `text`.
    fn span_at(&self, at: usize, length: usize) -> SourceSpan {
        SourceSpan::new(self.number, self.offset + at + 1, length)
    }

    /// Locates `token` inside `text` at or after `from`, returning its byte
    /// offset.  Tokens are searched left to right so repeated tokens (for
    /// example two identical phi inputs) resolve in order.
    fn find_token(&self, token: &str, from: usize) -> Option<usize> {
        self.text.get(from..)?.find(token).map(|index| from + index)
    }

    fn provenance(&self) -> Option<ProvAnnotation> {
        self.comment.and_then(parse_prov_comment)
    }
}

pub fn parse_program(source: &str) -> Result<Program, Vec<ParseError>> {
    let lines = source
        .lines()
        .enumerate()
        .filter_map(|(index, raw)| {
            let (code, comment) = match raw.split_once('#') {
                Some((code, comment)) => (code, Some(comment.trim())),
                None => (raw, None),
            };
            let text = code.trim();
            let offset = code.len() - code.trim_start().len();
            (!text.is_empty()).then_some(Line {
                number: index + 1,
                text,
                offset,
                comment,
            })
        })
        .collect::<Vec<_>>();
    let Some(first) = lines.first() else {
        return Err(vec![ParseError::at(1, 1, "empty input")]);
    };
    if !first.text.starts_with("reflow ") {
        if first.text.starts_with("format 1") || first.text.starts_with("function ") {
            return super::legacy::parse_v1(source).map_err(|error| vec![error.into_parse()]);
        }
        return Err(vec![ParseError::at(
            first.number,
            1,
            "expected `reflow <version>` header",
        )]);
    }
    let version = first.text[7..].trim().parse::<u32>().map_err(|_| {
        vec![ParseError::at(first.number, 8, "format version must be an integer")]
    })?;
    if version != 2 {
        return Err(vec![ParseError::at(
            first.number,
            8,
            format!("unsupported format version {version}"),
        )]);
    }

    let mut program = Program {
        format_version: version,
        functions: Vec::new(),
        metadata: BTreeMap::new(),
    };
    let mut errors = Vec::new();
    let mut cursor = 1usize;
    while cursor < lines.len() {
        let line = &lines[cursor];
        if let Some(rest) = line.text.strip_prefix("meta ") {
            if let Some((key, value)) = rest.split_once('=') {
                program.metadata.insert(unescape(key.trim()), unescape(value.trim()));
            } else {
                errors.push(ParseError::at(line.number, 1, "metadata requires key=value"));
            }
            cursor += 1;
            continue;
        }
        if line.text.starts_with("func ") {
            match parse_function(&lines, &mut cursor) {
                Ok(function) => program.functions.push(function),
                Err(mut function_errors) => errors.append(&mut function_errors),
            }
            continue;
        }
        errors.push(ParseError::at(line.number, 1, "expected metadata or function"));
        cursor += 1;
    }
    if errors.is_empty() { Ok(program) } else { Err(errors) }
}

fn parse_function(lines: &[Line<'_>], cursor: &mut usize) -> Result<Function, Vec<ParseError>> {
    let header = &lines[*cursor];
    let mut errors = Vec::new();
    let text = header.text.strip_prefix("func ").unwrap_or("");
    let header_base = header.text.len() - text.len();
    let Some(open) = text.find('(') else {
        *cursor += 1;
        return Err(vec![ParseError::at(header.number, 1, "function requires parameter list")]);
    };
    let Some(close) = text[open..].find(')').map(|offset| open + offset) else {
        *cursor += 1;
        return Err(vec![ParseError::at(header.number, open + 1, "unclosed parameter list")]);
    };
    let name = text[..open].trim().to_string();
    if name.is_empty() {
        errors.push(ParseError::at(header.number, 6, "function name is empty"));
    }
    let mut parameters = parse_parameters(header, header_base + open + 1, &text[open + 1..close], &mut errors);
    if let Some(annotation) = header.provenance() {
        if let Some(origins) = annotation.params {
            if origins.len() == parameters.len() {
                for (parameter, origin) in parameters.iter_mut().zip(origins) {
                    parameter.origin = origin;
                }
            }
        }
    }
    let tail = text[close + 1..].trim();
    let Some((return_text, entry_text)) = tail
        .strip_prefix("-> ")
        .and_then(|rest| rest.split_once(" entry "))
    else {
        *cursor += 1;
        return Err(vec![ParseError::at(
            header.number,
            close + 2,
            "expected `-> <type> entry <block> {`",
        )]);
    };
    let return_type = parse_type(return_text.trim(), header.number, &mut errors);
    let entry_token = entry_text.trim().trim_end_matches('{').trim();
    let entry = parse_block_id(entry_token, header.number, &mut errors);
    *cursor += 1;

    let mut blocks = Vec::new();
    let mut current: Option<Block> = None;
    let mut closed = false;
    while *cursor < lines.len() {
        let line = &lines[*cursor];
        if line.text == "}" {
            if let Some(block) = current.take() {
                blocks.push(block);
            }
            *cursor += 1;
            closed = true;
            break;
        }
        if line.text.starts_with("block ") {
            if let Some(block) = current.take() {
                blocks.push(block);
            }
            match parse_block_header(line) {
                Ok(block) => current = Some(block),
                Err(error) => errors.push(error),
            }
            *cursor += 1;
            continue;
        }
        let Some(block) = current.as_mut() else {
            errors.push(ParseError::at(line.number, 1, "instruction appears before a block"));
            *cursor += 1;
            continue;
        };
        match parse_statement(line) {
            Ok(Statement::Phi(mut phi)) => {
                if let Some(annotation) = line.provenance() {
                    if let Some(origin) = annotation.statement {
                        phi.origin = origin;
                    }
                    if let Some(origins) = annotation.inputs {
                        if origins.len() == phi.incoming.len() {
                            for (incoming, origin) in phi.incoming.iter_mut().zip(origins) {
                                incoming.origin = origin;
                            }
                        }
                    }
                }
                block.phis.push(phi);
            }
            Ok(Statement::Instruction(mut instruction)) => {
                if let Some(annotation) = line.provenance() {
                    if let Some(origin) = annotation.statement {
                        instruction.origin = origin;
                    }
                }
                block.instructions.push(instruction);
            }
            Ok(Statement::Terminator(mut terminator, mut origin)) => {
                if let Some(annotation) = line.provenance() {
                    if let Some(statement) = annotation.statement {
                        origin = statement;
                    }
                    if let Some(origins) = annotation.edges {
                        let edges = terminator.edges_mut();
                        if origins.len() == edges.len() {
                            for (edge, edge_origin) in edges.into_iter().zip(origins) {
                                edge.origin = edge_origin;
                            }
                        }
                    }
                }
                block.terminator = terminator;
                block.terminator_origin = origin;
            }
            Err(error) => errors.push(error),
        }
        *cursor += 1;
    }
    if !closed {
        errors.push(ParseError::at(header.number, 1, "function is missing closing brace"));
    }
    if errors.is_empty() {
        Ok(Function {
            name,
            parameters,
            return_type,
            entry,
            blocks,
        })
    } else {
        Err(errors)
    }
}

fn parse_parameters(line: &Line<'_>, base: usize, text: &str, errors: &mut Vec<ParseError>) -> Vec<Parameter> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    let mut cursor = 0usize;
    text.split(',')
        .filter_map(|item| {
            let trimmed = item.trim();
            let start = text[cursor..]
                .find(trimmed)
                .map(|index| cursor + index)
                .unwrap_or(cursor);
            cursor = start + trimmed.len();
            let Some((value, ty)) = trimmed.split_once(':') else {
                errors.push(ParseError::at(line.number, 1, "parameter requires value:type"));
                return None;
            };
            let value_text = value.trim();
            let origin = Origin::new(line.span_at(base + start, value_text.len()));
            Some(Parameter {
                value: parse_value_id(value_text, line.number, errors),
                ty: parse_type(ty.trim(), line.number, errors),
                name: None,
                origin,
            })
        })
        .collect()
}

fn parse_block_header(line: &Line<'_>) -> Result<Block, ParseError> {
    let text = line.text.strip_prefix("block ").unwrap_or("");
    let Some((id_text, name_text)) = text.split_once(' ') else {
        return Err(ParseError::at(line.number, 1, "block requires id and quoted name"));
    };
    let mut errors = Vec::new();
    let id = parse_block_id(id_text.trim(), line.number, &mut errors);
    if let Some(error) = errors.pop() {
        return Err(error);
    }
    let name = unescape(name_text.trim().trim_end_matches(':').trim_matches('"'));
    let mut origin = Origin::new(line.span_at(6, id_text.trim().len()));
    if let Some(annotation) = line.provenance() {
        if let Some(statement) = annotation.statement {
            origin = statement;
        }
    }
    Ok(Block {
        id,
        name,
        phis: Vec::new(),
        instructions: Vec::new(),
        terminator: Terminator::Trap(9001),
        origin,
        terminator_origin: Origin::UNKNOWN,
    })
}

enum Statement {
    Phi(Phi),
    Instruction(Instruction),
    Terminator(Terminator, Origin),
}

fn parse_statement(line: &Line<'_>) -> Result<Statement, ParseError> {
    let mut errors = Vec::new();
    let text = line.text.trim();
    if text.starts_with("jump ") || text.starts_with("branch ") || text.starts_with("return") || text.starts_with("trap ") {
        return parse_terminator(line, text, &mut errors)
            .map(|(terminator, origin)| Statement::Terminator(terminator, origin));
    }
    let (result, result_span, ty, operation) = if text.starts_with('%') {
        let Some((binding, operation)) = text.split_once('=') else {
            return Err(ParseError::at(line.number, 1, "result instruction requires `=`"));
        };
        let Some((result, ty)) = binding.trim().split_once(':') else {
            return Err(ParseError::at(line.number, 1, "result binding requires value:type"));
        };
        let result = result.trim();
        (
            Some(parse_value_id(result, line.number, &mut errors)),
            line.span_at(0, result.len()),
            parse_type(ty.trim(), line.number, &mut errors),
            operation.trim(),
        )
    } else {
        (None, line.span_at(0, text.len()), Type::Unit, text)
    };
    if operation.starts_with("phi ") {
        let Some(result) = result else {
            return Err(ParseError::at(line.number, 1, "phi requires result value"));
        };
        let list = operation[4..].trim().trim_start_matches('[').trim_end_matches(']');
        let mut incoming = Vec::new();
        if !list.is_empty() {
            let mut cursor = line.find_token("[", 0).map(|index| index + 1).unwrap_or(0);
            for item in list.split(',') {
                let item = item.trim();
                let Some((predecessor, value)) = item.split_once(':') else {
                    errors.push(ParseError::at(line.number, 1, "phi input requires block:value"));
                    continue;
                };
                let position = line.find_token(item, cursor).unwrap_or(cursor);
                cursor = position + item.len();
                incoming.push(PhiIncoming {
                    predecessor: parse_block_id(predecessor.trim(), line.number, &mut errors),
                    value: parse_value_id(value.trim(), line.number, &mut errors),
                    origin: Origin::new(line.span_at(position, item.len())),
                });
            }
        }
        if let Some(error) = errors.into_iter().next() {
            return Err(error);
        }
        return Ok(Statement::Phi(Phi {
            result,
            ty,
            incoming,
            origin: Origin::new(result_span),
        }));
    }
    let opcode = parse_opcode(operation, line.number, &mut errors)?;
    if let Some(error) = errors.into_iter().next() {
        return Err(error);
    }
    Ok(Statement::Instruction(Instruction {
        result,
        ty,
        opcode,
        origin: Origin::new(result_span),
    }))
}

fn parse_opcode(text: &str, line: usize, errors: &mut Vec<ParseError>) -> Result<Opcode, ParseError> {
    let (name, rest) = text.split_once(' ').unwrap_or((text, ""));
    if let Some(op) = BinaryOp::parse(name) {
        let values = parse_values(rest, line, errors);
        if values.len() != 2 {
            return Err(ParseError::at(line, 1, "binary operation requires two operands"));
        }
        return Ok(Opcode::Binary { op, lhs: values[0], rhs: values[1] });
    }
    match name {
        "const" => rest.parse::<i64>().map(Opcode::Const).map_err(|_| ParseError::at(line, 1, "invalid integer constant")),
        "copy" => Ok(Opcode::Copy(parse_value_id(rest.trim(), line, errors))),
        "select" => {
            let values = parse_values(rest, line, errors);
            if values.len() != 3 { return Err(ParseError::at(line, 1, "select requires three operands")); }
            Ok(Opcode::Select { condition: values[0], when_true: values[1], when_false: values[2] })
        }
        "alloc" => rest.parse::<u32>().map(|cells| Opcode::Alloc { cells }).map_err(|_| ParseError::at(line, 1, "alloc requires cell count")),
        "load" => {
            let volatile = rest.contains(" volatile");
            let value = rest.replace(" volatile", "");
            Ok(Opcode::Load { address: parse_value_id(value.trim(), line, errors), volatile })
        }
        "store" => {
            let volatile = rest.contains(" volatile");
            let values = parse_values(&rest.replace(" volatile", ""), line, errors);
            if values.len() != 2 { return Err(ParseError::at(line, 1, "store requires address and value")); }
            Ok(Opcode::Store { address: values[0], value: values[1], volatile })
        }
        "print" => Ok(Opcode::Print(parse_value_id(rest.trim(), line, errors))),
        "assert" => {
            let Some((condition, code)) = rest.split_once(" code=") else { return Err(ParseError::at(line, 1, "assert requires condition and code")); };
            let code = code.parse::<i64>().map_err(|_| ParseError::at(line, 1, "invalid assert code"))?;
            Ok(Opcode::Assert { condition: parse_value_id(condition.trim(), line, errors), code })
        }
        "call" => parse_call(rest, line, errors),
        _ => Err(ParseError::at(line, 1, format!("unknown opcode `{name}`"))),
    }
}

fn parse_call(text: &str, line: usize, errors: &mut Vec<ParseError>) -> Result<Opcode, ParseError> {
    let Some(open) = text.find('(') else { return Err(ParseError::at(line, 1, "call requires argument list")); };
    let Some(close) = text.rfind(')') else { return Err(ParseError::at(line, 1, "call argument list is not closed")); };
    let function = text[..open].trim().to_string();
    let arguments = parse_values(&text[open + 1..close], line, errors);
    let effect = match text[close + 1..].trim().strip_prefix("effect=").unwrap_or("pure") {
        "pure" => Effect::Pure,
        "read" => Effect::Read,
        "write" => Effect::Write,
        "io" => Effect::Io,
        "control" => Effect::Control,
        other => return Err(ParseError::at(line, 1, format!("unknown call effect `{other}`"))),
    };
    Ok(Opcode::Call { function, arguments, effect })
}

fn parse_terminator(line: &Line<'_>, text: &str, errors: &mut Vec<ParseError>) -> Result<(Terminator, Origin), ParseError> {
    let origin = Origin::new(line.span_at(0, text.len()));
    if let Some(target) = text.strip_prefix("jump ") {
        let target = target.trim();
        let position = line.find_token(target, 5).unwrap_or(5);
        let edge = Edge::new(parse_block_id(target, line.number, errors))
            .with_origin(Origin::new(line.span_at(position, target.len())));
        return Ok((Terminator::Jump(edge), origin));
    }
    if let Some(rest) = text.strip_prefix("branch ") {
        let parts = rest.split(',').map(str::trim).collect::<Vec<_>>();
        if parts.len() != 3 { return Err(ParseError::at(line.number, 1, "branch requires condition and two targets")); }
        let mut cursor = line.find_token(parts[0], 7).map(|index| index + parts[0].len()).unwrap_or(7);
        let mut edge = |index: usize, cursor: &mut usize| {
            let token = parts[index];
            let position = line.find_token(token, *cursor).unwrap_or(*cursor);
            *cursor = position + token.len();
            Edge::new(parse_block_id(token, line.number, errors))
                .with_origin(Origin::new(line.span_at(position, token.len())))
        };
        let then_edge = edge(1, &mut cursor);
        let else_edge = edge(2, &mut cursor);
        return Ok((
            Terminator::Branch {
                condition: parse_value_id(parts[0], line.number, errors),
                then_edge,
                else_edge,
            },
            origin,
        ));
    }
    if let Some(rest) = text.strip_prefix("return") {
        let rest = rest.trim();
        return Ok((Terminator::Return((!rest.is_empty()).then(|| parse_value_id(rest, line.number, errors))), origin));
    }
    if let Some(code) = text.strip_prefix("trap ") {
        return code.parse::<i64>().map(|code| (Terminator::Trap(code), origin)).map_err(|_| ParseError::at(line.number, 1, "trap code must be an integer"));
    }
    Err(ParseError::at(line.number, 1, "unknown terminator"))
}

fn parse_values(text: &str, line: usize, errors: &mut Vec<ParseError>) -> Vec<ValueId> {
    if text.trim().is_empty() { return Vec::new(); }
    text.split(',').map(|value| parse_value_id(value.trim(), line, errors)).collect()
}

fn parse_value_id(text: &str, line: usize, errors: &mut Vec<ParseError>) -> ValueId {
    match text.strip_prefix('%').and_then(|value| value.parse::<u32>().ok()) {
        Some(value) => ValueId(value),
        None => { errors.push(ParseError::at(line, 1, format!("invalid value id `{text}`"))); ValueId(u32::MAX) }
    }
}

fn parse_block_id(text: &str, line: usize, errors: &mut Vec<ParseError>) -> BlockId {
    match text.strip_prefix('b').and_then(|value| value.parse::<u32>().ok()) {
        Some(value) => BlockId(value),
        None => { errors.push(ParseError::at(line, 1, format!("invalid block id `{text}`"))); BlockId(u32::MAX) }
    }
}

fn parse_type(text: &str, line: usize, errors: &mut Vec<ParseError>) -> Type {
    match Type::parse(text) {
        Some(ty) => ty,
        None => { errors.push(ParseError::at(line, 1, format!("unknown type `{text}`"))); Type::Unit }
    }
}

fn unescape(text: &str) -> String {
    text.replace("\\\"", "\"").replace("\\\\", "\\")
}
