use std::collections::{BTreeMap, BTreeSet};

use super::{BlockId, Function, Program, ValueId};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DifferenceKind {
    FunctionAdded,
    FunctionRemoved,
    Signature,
    IntegerRule,
    Entry,
    BlockAdded,
    BlockRemoved,
    BlockName,
    Phi,
    Instruction,
    Terminator,
    Metadata,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct IrDifference {
    pub kind: DifferenceKind,
    pub function: Option<String>,
    pub block: Option<BlockId>,
    pub value: Option<ValueId>,
    pub detail: String,
}

impl IrDifference {
    fn program(kind: DifferenceKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            function: None,
            block: None,
            value: None,
            detail: detail.into(),
        }
    }

    fn function(
        kind: DifferenceKind,
        function: &str,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            function: Some(function.to_string()),
            block: None,
            value: None,
            detail: detail.into(),
        }
    }

    fn block(
        kind: DifferenceKind,
        function: &str,
        block: BlockId,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            function: Some(function.to_string()),
            block: Some(block),
            value: None,
            detail: detail.into(),
        }
    }
}

pub fn diff_programs(left: &Program, right: &Program) -> Vec<IrDifference> {
    let mut result = Vec::new();
    let metadata_keys = left
        .metadata
        .keys()
        .chain(right.metadata.keys())
        .collect::<BTreeSet<_>>();
    for key in metadata_keys {
        if left.metadata.get(key) != right.metadata.get(key) {
            result.push(IrDifference::program(
                DifferenceKind::Metadata,
                format!(
                    "metadata {key:?}: {:?} -> {:?}",
                    left.metadata.get(key),
                    right.metadata.get(key)
                ),
            ));
        }
    }
    let left_functions = left
        .functions
        .iter()
        .map(|function| (function.name.as_str(), function))
        .collect::<BTreeMap<_, _>>();
    let right_functions = right
        .functions
        .iter()
        .map(|function| (function.name.as_str(), function))
        .collect::<BTreeMap<_, _>>();
    let names = left_functions
        .keys()
        .chain(right_functions.keys())
        .copied()
        .collect::<BTreeSet<_>>();
    for name in names {
        match (left_functions.get(name), right_functions.get(name)) {
            (Some(left), Some(right)) => result.extend(diff_functions(left, right)),
            (Some(_), None) => result.push(IrDifference::function(
                DifferenceKind::FunctionRemoved,
                name,
                "function is absent from the right program",
            )),
            (None, Some(_)) => result.push(IrDifference::function(
                DifferenceKind::FunctionAdded,
                name,
                "function is absent from the left program",
            )),
            (None, None) => unreachable!(),
        }
    }
    result.sort();
    result
}

pub fn diff_functions(left: &Function, right: &Function) -> Vec<IrDifference> {
    let mut result = Vec::new();
    let function_name = left.name.clone();
    if left.parameters != right.parameters || left.return_type != right.return_type {
        result.push(IrDifference::function(
            DifferenceKind::Signature,
            &left.name,
            format!(
                "signature {:?}->{:?} changed to {:?}->{:?}",
                left.parameters, left.return_type, right.parameters, right.return_type
            ),
        ));
    }
    if left.integer_rule != right.integer_rule {
        result.push(IrDifference::function(
            DifferenceKind::IntegerRule,
            &left.name,
            format!(
                "integer rule `{}` ({}) -> `{}` ({})",
                left.integer_rule,
                left.integer_rule.description(),
                right.integer_rule,
                right.integer_rule.description()
            ),
        ));
    }
    if left.entry != right.entry {
        result.push(IrDifference::function(
            DifferenceKind::Entry,
            &left.name,
            format!("entry {} changed to {}", left.entry, right.entry),
        ));
    }
    let left_blocks = left
        .blocks
        .iter()
        .map(|block| (block.id, block))
        .collect::<BTreeMap<_, _>>();
    let right_blocks = right
        .blocks
        .iter()
        .map(|block| (block.id, block))
        .collect::<BTreeMap<_, _>>();
    let block_ids = left_blocks
        .keys()
        .chain(right_blocks.keys())
        .copied()
        .collect::<BTreeSet<_>>();
    for block_id in block_ids {
        match (left_blocks.get(&block_id), right_blocks.get(&block_id)) {
            (Some(left), Some(right)) => {
                if left.name != right.name {
                    result.push(IrDifference::block(
                        DifferenceKind::BlockName,
                        &function_name,
                        block_id,
                        format!("block name {:?} -> {:?}", left.name, right.name),
                    ));
                }
                if left.phis != right.phis {
                    result.push(IrDifference::block(
                        DifferenceKind::Phi,
                        &function_name,
                        block_id,
                        format!("phi list {:?} -> {:?}", left.phis, right.phis),
                    ));
                }
                if left.instructions != right.instructions {
                    result.push(IrDifference::block(
                        DifferenceKind::Instruction,
                        &function_name,
                        block_id,
                        format!(
                            "instruction count {} -> {}",
                            left.instructions.len(),
                            right.instructions.len()
                        ),
                    ));
                }
                if left.terminator != right.terminator {
                    result.push(IrDifference::block(
                        DifferenceKind::Terminator,
                        &function_name,
                        block_id,
                        format!(
                            "terminator {:?} -> {:?}",
                            left.terminator, right.terminator
                        ),
                    ));
                }
            }
            (Some(_), None) => result.push(IrDifference::block(
                DifferenceKind::BlockRemoved,
                &function_name,
                block_id,
                "block removed",
            )),
            (None, Some(_)) => result.push(IrDifference::block(
                DifferenceKind::BlockAdded,
                &function_name,
                block_id,
                "block added",
            )),
            (None, None) => unreachable!(),
        }
    }
    result.sort();
    result
}

