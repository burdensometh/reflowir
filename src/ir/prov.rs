//! The textual provenance protocol shared by the printer and the parser.
//!
//! Provenance is author-side metadata, so it is emitted as trailing `#`
//! comments — never as `meta` lines — and therefore cannot become part of the
//! program's semantics (metadata map, value numbering, execution, or the
//! behavioral oracle).  Reparsing a printed program restores the original
//! coordinates verbatim instead of recomputing positions in the new text,
//! which keeps provenance identities stable across format/parse cycles.
//!
//! Grammar (comment body after `#`, sections in any order):
//!
//! ```text
//! comment := "prov" [ORIGIN] ["in" ORIGIN_LIST] ["edges" ORIGIN_LIST] ["params" ORIGIN_LIST]
//! ORIGIN  := "-" | SPAN ["+" SPAN ...]      # primary plus related sources
//! LIST    := ORIGIN ["," ORIGIN ...]
//! SPAN    := line ":" column ":" length     # 1-based byte columns
//! ```
//!
//! `in` lists phi inputs in incoming order, `edges` lists terminator edges as
//! written (one for a jump, then/else for a branch), and `params` lists
//! function parameters in order.  Parsing is best-effort: a malformed comment
//! is ignored rather than rejected, because an annotation must never decide
//! whether the program itself is valid.

use super::{Origin, SourceSpan};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProvAnnotation {
    pub statement: Option<Origin>,
    pub inputs: Option<Vec<Origin>>,
    pub edges: Option<Vec<Origin>>,
    pub params: Option<Vec<Origin>>,
}

impl ProvAnnotation {
    pub fn is_empty(&self) -> bool {
        self.statement.is_none()
            && self.inputs.is_none()
            && self.edges.is_none()
            && self.params.is_none()
    }
}

pub fn format_span(span: &SourceSpan) -> String {
    format!("{}:{}:{}", span.line, span.column, span.length)
}

pub fn format_origin(origin: &Origin) -> String {
    if origin.primary.is_unknown() {
        return "-".to_string();
    }
    let mut out = format_span(&origin.primary);
    for related in &origin.related {
        out.push('+');
        out.push_str(&format_span(related));
    }
    out
}

/// Renders a provenance comment body (without the leading `#`), or `None`
/// when there is nothing worth recording.
pub fn format_prov_comment(
    statement: Option<&Origin>,
    inputs: Option<&[Origin]>,
    edges: Option<&[Origin]>,
    params: Option<&[Origin]>,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(origin) = statement {
        if !origin.is_unknown() {
            parts.push(format_origin(origin));
        }
    }
    for (keyword, list) in [("in", inputs), ("edges", edges), ("params", params)] {
        if let Some(list) = list {
            if list.iter().any(|origin| !origin.is_unknown()) {
                let rendered = list
                    .iter()
                    .map(format_origin)
                    .collect::<Vec<_>>()
                    .join(",");
                parts.push(format!("{keyword} {rendered}"));
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(format!("prov {}", parts.join(" ")))
    }
}

fn parse_span(text: &str) -> Option<SourceSpan> {
    let mut parts = text.split(':');
    let line = parts.next()?.parse::<u32>().ok()?;
    let column = parts.next()?.parse::<u32>().ok()?;
    let length = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(SourceSpan {
        line,
        column,
        length,
    })
}

fn parse_origin(text: &str) -> Option<Origin> {
    if text == "-" {
        return Some(Origin::UNKNOWN);
    }
    let mut spans = text.split('+');
    let primary = parse_span(spans.next()?)?;
    let mut origin = Origin::new(primary);
    for related in spans {
        origin.related.push(parse_span(related)?);
    }
    Some(origin)
}

fn parse_origin_list(text: &str) -> Option<Vec<Origin>> {
    text.split(',').map(parse_origin).collect()
}

/// Parses a comment body (the text after `#`).  Returns `None` when the
/// comment is not a provenance comment or fails to parse; callers treat both
/// the same way and fall back to positions computed from the new text.
pub fn parse_prov_comment(comment: &str) -> Option<ProvAnnotation> {
    let mut tokens = comment.trim().split_whitespace();
    if tokens.next()? != "prov" {
        return None;
    }
    let mut annotation = ProvAnnotation::default();
    let mut pending_keyword: Option<&str> = None;
    for token in tokens {
        match token {
            "in" | "edges" | "params" => {
                if pending_keyword.is_some() {
                    return None;
                }
                pending_keyword = Some(token);
            }
            _ => {
                if let Some(keyword) = pending_keyword.take() {
                    let list = parse_origin_list(token)?;
                    match keyword {
                        "in" => annotation.inputs = Some(list),
                        "edges" => annotation.edges = Some(list),
                        _ => annotation.params = Some(list),
                    }
                } else if annotation.statement.is_none() {
                    annotation.statement = Some(parse_origin(token)?);
                } else {
                    return None;
                }
            }
        }
    }
    if pending_keyword.is_some() {
        return None;
    }
    Some(annotation)
}
