use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlockId(pub u32);

impl fmt::Display for BlockId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "b{}", self.0)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ValueId(pub u32);

impl fmt::Display for ValueId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "%{}", self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Type {
    I1,
    I64,
    Ptr,
    Unit,
}

impl Type {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "i1" => Some(Self::I1),
            "i64" => Some(Self::I64),
            "ptr" => Some(Self::Ptr),
            "unit" => Some(Self::Unit),
            _ => None,
        }
    }
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::I1 => "i1",
            Self::I64 => "i64",
            Self::Ptr => "ptr",
            Self::Unit => "unit",
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceSpan {
    pub line: u32,
    pub column: u32,
    pub length: u32,
}

impl SourceSpan {
    pub const UNKNOWN: Self = Self {
        line: 0,
        column: 0,
        length: 0,
    };

    pub fn new(line: usize, column: usize, length: usize) -> Self {
        Self {
            line: line as u32,
            column: column as u32,
            length: length as u32,
        }
    }

    pub fn is_unknown(&self) -> bool {
        *self == Self::UNKNOWN
    }
}

impl fmt::Display for SourceSpan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.line, self.column)
    }
}

/// The provenance of one IR node: where it came from in the author's source.
///
/// `primary` is the line/column of the node in the original input text.
/// `related` collects the origins of nodes that were merged into this one (or
/// deleted in its favor) by rewrite passes, so a diagnostic anchored here can
/// still name every original site the node speaks for.
///
/// Provenance is author-side metadata.  It is carried next to the IR but never
/// participates in program semantics: execution, value numbering, and the
/// behavioral equivalence oracle all ignore it, and it is printed as comments
/// rather than as program metadata.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Origin {
    pub primary: SourceSpan,
    pub related: Vec<SourceSpan>,
}

impl Origin {
    pub const UNKNOWN: Self = Self {
        primary: SourceSpan::UNKNOWN,
        related: Vec::new(),
    };

    pub fn new(primary: SourceSpan) -> Self {
        Self {
            primary,
            related: Vec::new(),
        }
    }

    pub fn is_unknown(&self) -> bool {
        self.primary.is_unknown() && self.related.is_empty()
    }

    /// Absorbs the provenance of a node that was merged into (or deleted in
    /// favor of) this one.  The absorbed primary and its own related spans
    /// become related spans here, preserving first-seen order without
    /// duplicates so repeated passes reach a fixed point.
    pub fn absorb(&mut self, absorbed: &Origin) {
        let mut candidates = Vec::with_capacity(absorbed.related.len() + 1);
        if !absorbed.primary.is_unknown() {
            candidates.push(absorbed.primary);
        }
        candidates.extend(absorbed.related.iter().copied());
        for span in candidates {
            if span != self.primary && !self.related.contains(&span) {
                self.related.push(span);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Effect {
    Pure,
    Read,
    Write,
    Io,
    Control,
}

impl Effect {
    pub fn may_observe(self) -> bool {
        !matches!(self, Self::Pure)
    }

    pub fn may_write(self) -> bool {
        matches!(self, Self::Write | Self::Io | Self::Control)
    }

    pub fn join(self, other: Self) -> Self {
        use Effect::*;
        match (self, other) {
            (Control, _) | (_, Control) => Control,
            (Io, _) | (_, Io) => Io,
            (Write, _) | (_, Write) => Write,
            (Read, _) | (_, Read) => Read,
            _ => Pure,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    Xor,
    Shl,
    Shr,
}

impl BinaryOp {
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "add" => Self::Add,
            "sub" => Self::Sub,
            "mul" => Self::Mul,
            "div" => Self::Div,
            "rem" => Self::Rem,
            "eq" => Self::Eq,
            "ne" => Self::Ne,
            "lt" => Self::Lt,
            "le" => Self::Le,
            "gt" => Self::Gt,
            "ge" => Self::Ge,
            "and" => Self::And,
            "or" => Self::Or,
            "xor" => Self::Xor,
            "shl" => Self::Shl,
            "shr" => Self::Shr,
            _ => return None,
        })
    }

    pub fn is_commutative(&self) -> bool {
        matches!(
            self,
            Self::Add | Self::Mul | Self::Eq | Self::Ne | Self::And | Self::Or | Self::Xor
        )
    }

    pub fn result_type(&self) -> Type {
        match self {
            Self::Eq | Self::Ne | Self::Lt | Self::Le | Self::Gt | Self::Ge => Type::I1,
            _ => Type::I64,
        }
    }
}

impl fmt::Display for BinaryOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Add => "add",
            Self::Sub => "sub",
            Self::Mul => "mul",
            Self::Div => "div",
            Self::Rem => "rem",
            Self::Eq => "eq",
            Self::Ne => "ne",
            Self::Lt => "lt",
            Self::Le => "le",
            Self::Gt => "gt",
            Self::Ge => "ge",
            Self::And => "and",
            Self::Or => "or",
            Self::Xor => "xor",
            Self::Shl => "shl",
            Self::Shr => "shr",
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Opcode {
    Const(i64),
    Binary {
        op: BinaryOp,
        lhs: ValueId,
        rhs: ValueId,
    },
    Copy(ValueId),
    Select {
        condition: ValueId,
        when_true: ValueId,
        when_false: ValueId,
    },
    Alloc {
        cells: u32,
    },
    Load {
        address: ValueId,
        volatile: bool,
    },
    Store {
        address: ValueId,
        value: ValueId,
        volatile: bool,
    },
    Call {
        function: String,
        arguments: Vec<ValueId>,
        effect: Effect,
    },
    Print(ValueId),
    Assert {
        condition: ValueId,
        code: i64,
    },
}

impl Opcode {
    pub fn operands(&self) -> Vec<ValueId> {
        match self {
            Self::Const(_) | Self::Alloc { .. } => Vec::new(),
            Self::Binary { lhs, rhs, .. } => vec![*lhs, *rhs],
            Self::Copy(value) | Self::Print(value) => vec![*value],
            Self::Select {
                condition,
                when_true,
                when_false,
            } => vec![*condition, *when_true, *when_false],
            Self::Load { address, .. } => vec![*address],
            Self::Store { address, value, .. } => vec![*address, *value],
            Self::Call { arguments, .. } => arguments.clone(),
            Self::Assert { condition, .. } => vec![*condition],
        }
    }

    pub fn effect(&self) -> Effect {
        match self {
            Self::Const(_)
            | Self::Binary { .. }
            | Self::Copy(_)
            | Self::Select { .. }
            | Self::Alloc { .. } => Effect::Pure,
            Self::Load { volatile, .. } => {
                if *volatile { Effect::Io } else { Effect::Read }
            }
            Self::Store { volatile, .. } => {
                if *volatile { Effect::Io } else { Effect::Write }
            }
            Self::Call { effect, .. } => *effect,
            Self::Print(_) => Effect::Io,
            Self::Assert { .. } => Effect::Control,
        }
    }

    pub fn can_trap(&self) -> bool {
        matches!(
            self,
            Self::Binary {
                op: BinaryOp::Div | BinaryOp::Rem | BinaryOp::Shl | BinaryOp::Shr,
                ..
            } | Self::Load { .. }
                | Self::Store { .. }
                | Self::Call { .. }
                | Self::Assert { .. }
        )
    }

    pub fn result_type(&self) -> Type {
        match self {
            Self::Binary { op, .. } => op.result_type(),
            Self::Store { .. } | Self::Print(_) | Self::Assert { .. } => Type::Unit,
            Self::Alloc { .. } => Type::Ptr,
            _ => Type::I64,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instruction {
    pub result: Option<ValueId>,
    pub ty: Type,
    pub opcode: Opcode,
    pub origin: Origin,
}

impl Instruction {
    pub fn new(result: Option<ValueId>, opcode: Opcode) -> Self {
        let ty = opcode.result_type();
        Self {
            result,
            ty,
            opcode,
            origin: Origin::UNKNOWN,
        }
    }

    pub fn with_origin(mut self, origin: Origin) -> Self {
        self.origin = origin;
        self
    }

    pub fn with_span(self, span: SourceSpan) -> Self {
        self.with_origin(Origin::new(span))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhiIncoming {
    pub predecessor: BlockId,
    pub value: ValueId,
    pub origin: Origin,
}

impl PhiIncoming {
    pub fn new(predecessor: BlockId, value: ValueId) -> Self {
        Self {
            predecessor,
            value,
            origin: Origin::UNKNOWN,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Phi {
    pub result: ValueId,
    pub ty: Type,
    pub incoming: Vec<PhiIncoming>,
    pub origin: Origin,
}

/// One outgoing control-flow edge of a terminator.  The edge carries its own
/// provenance so a diagnostic can point at the exact target token in the
/// author's source, and so retargeting rewrites can record where the edge
/// used to lead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edge {
    pub target: BlockId,
    pub origin: Origin,
}

impl Edge {
    pub fn new(target: BlockId) -> Self {
        Self {
            target,
            origin: Origin::UNKNOWN,
        }
    }

    pub fn with_origin(mut self, origin: Origin) -> Self {
        self.origin = origin;
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Terminator {
    Jump(Edge),
    Branch {
        condition: ValueId,
        then_edge: Edge,
        else_edge: Edge,
    },
    Return(Option<ValueId>),
    Trap(i64),
}

impl Terminator {
    pub fn jump(target: BlockId) -> Self {
        Self::Jump(Edge::new(target))
    }

    pub fn branch(condition: ValueId, then_block: BlockId, else_block: BlockId) -> Self {
        Self::Branch {
            condition,
            then_edge: Edge::new(then_block),
            else_edge: Edge::new(else_block),
        }
    }

    pub fn successors(&self) -> Vec<BlockId> {
        match self {
            Self::Jump(edge) => vec![edge.target],
            Self::Branch {
                then_edge,
                else_edge,
                ..
            } => {
                if then_edge.target == else_edge.target {
                    vec![then_edge.target]
                } else {
                    vec![then_edge.target, else_edge.target]
                }
            }
            Self::Return(_) | Self::Trap(_) => Vec::new(),
        }
    }

    /// The outgoing edges as written: one for a jump, two (then, else) for a
    /// branch, none for return/trap.  Parallel to the `edges` section of the
    /// printed provenance comment.
    pub fn edges(&self) -> Vec<&Edge> {
        match self {
            Self::Jump(edge) => vec![edge],
            Self::Branch {
                then_edge,
                else_edge,
                ..
            } => vec![then_edge, else_edge],
            Self::Return(_) | Self::Trap(_) => Vec::new(),
        }
    }

    pub fn edges_mut(&mut self) -> Vec<&mut Edge> {
        match self {
            Self::Jump(edge) => vec![edge],
            Self::Branch {
                then_edge,
                else_edge,
                ..
            } => vec![then_edge, else_edge],
            Self::Return(_) | Self::Trap(_) => Vec::new(),
        }
    }

    pub fn operands(&self) -> Vec<ValueId> {
        match self {
            Self::Branch { condition, .. } => vec![*condition],
            Self::Return(Some(value)) => vec![*value],
            _ => Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub id: BlockId,
    pub name: String,
    pub phis: Vec<Phi>,
    pub instructions: Vec<Instruction>,
    pub terminator: Terminator,
    pub origin: Origin,
    pub terminator_origin: Origin,
}

impl Block {
    pub fn successors(&self) -> Vec<BlockId> {
        self.terminator.successors()
    }

    pub fn defined_values(&self) -> impl Iterator<Item = ValueId> + '_ {
        self.phis
            .iter()
            .map(|phi| phi.result)
            .chain(self.instructions.iter().filter_map(|inst| inst.result))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parameter {
    pub value: ValueId,
    pub ty: Type,
    pub name: Option<String>,
    pub origin: Origin,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Function {
    pub name: String,
    pub parameters: Vec<Parameter>,
    pub return_type: Type,
    pub entry: BlockId,
    pub blocks: Vec<Block>,
}

impl Function {
    pub fn block(&self, id: BlockId) -> Option<&Block> {
        self.blocks.iter().find(|block| block.id == id)
    }

    pub fn block_mut(&mut self, id: BlockId) -> Option<&mut Block> {
        self.blocks.iter_mut().find(|block| block.id == id)
    }

    pub fn block_index(&self) -> BTreeMap<BlockId, usize> {
        self.blocks
            .iter()
            .enumerate()
            .map(|(index, block)| (block.id, index))
            .collect()
    }

    pub fn predecessors(&self) -> BTreeMap<BlockId, BTreeSet<BlockId>> {
        let mut result = self
            .blocks
            .iter()
            .map(|block| (block.id, BTreeSet::new()))
            .collect::<BTreeMap<_, _>>();
        for block in &self.blocks {
            for successor in block.successors() {
                result.entry(successor).or_default().insert(block.id);
            }
        }
        result
    }

    pub fn max_value_id(&self) -> u32 {
        self.parameters
            .iter()
            .map(|parameter| parameter.value.0)
            .chain(self.blocks.iter().flat_map(|block| block.defined_values().map(|v| v.0)))
            .max()
            .unwrap_or(0)
    }

    pub fn max_block_id(&self) -> u32 {
        self.blocks.iter().map(|block| block.id.0).max().unwrap_or(0)
    }

    /// The provenance of the site that defines `value` (parameter, phi, or
    /// instruction), if the value is defined in this function.
    pub fn definition_origin(&self, value: ValueId) -> Option<&Origin> {
        if let Some(parameter) = self.parameters.iter().find(|parameter| parameter.value == value) {
            return Some(&parameter.origin);
        }
        for block in &self.blocks {
            if let Some(phi) = block.phis.iter().find(|phi| phi.result == value) {
                return Some(&phi.origin);
            }
            if let Some(instruction) = block
                .instructions
                .iter()
                .find(|instruction| instruction.result == Some(value))
            {
                return Some(&instruction.origin);
            }
        }
        None
    }

    pub fn definition_origin_mut(&mut self, value: ValueId) -> Option<&mut Origin> {
        if let Some(parameter) = self
            .parameters
            .iter_mut()
            .find(|parameter| parameter.value == value)
        {
            return Some(&mut parameter.origin);
        }
        for block in &mut self.blocks {
            if let Some(phi) = block.phis.iter_mut().find(|phi| phi.result == value) {
                return Some(&mut phi.origin);
            }
            if let Some(instruction) = block
                .instructions
                .iter_mut()
                .find(|instruction| instruction.result == Some(value))
            {
                return Some(&mut instruction.origin);
            }
        }
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    pub format_version: u32,
    pub functions: Vec<Function>,
    pub metadata: BTreeMap<String, String>,
}

impl Default for Program {
    fn default() -> Self {
        Self {
            format_version: 2,
            functions: Vec::new(),
            metadata: BTreeMap::new(),
        }
    }
}

impl Program {
    pub fn function(&self, name: &str) -> Option<&Function> {
        self.functions.iter().find(|function| function.name == name)
    }

    pub fn function_mut(&mut self, name: &str) -> Option<&mut Function> {
        self.functions.iter_mut().find(|function| function.name == name)
    }
}

