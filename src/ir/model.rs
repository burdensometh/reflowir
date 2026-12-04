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

/// The integer arithmetic contract a single function obeys.
///
/// The rule is part of the [`Function`] itself (and therefore of every saved
/// program text and every independently extracted function), never a global
/// execution setting: one IR file may mix wrapping and strict functions.
///
/// * [`IntegerRule::Strict`] is checked signed i64 arithmetic.  Overflow of
///   `add`/`sub`/`mul` and of the `i64::MIN / -1` division edge raises
///   [`crate::execute::ExecutionError::ArithmeticOverflow`].  This is the
///   historical ReflowIR behavior and the default for files whose function
///   header omits the rule (including migrated v1 files).
/// * [`IntegerRule::Wrap`] uses wrapping two's-complement i64 arithmetic:
///   overflow wraps modulo 2^64 (for example `i64::MAX + 1 == i64::MIN` and
///   `i64::MIN / -1 == i64::MIN`).
///
/// Division/remainder by zero and shift amounts outside `0..=63` are *not*
/// governed by the rule: they remain distinct `DivisionByZero` /
/// `InvalidShift` traps in both contracts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IntegerRule {
    /// Checked signed arithmetic; overflow is a trap.  Default and the
    /// behavior used by old files that omit the rule.
    #[default]
    Strict,
    /// Wrapping two's-complement arithmetic; overflow wraps modulo 2^64.
    Wrap,
}

impl IntegerRule {
    /// Canonical textual token used by the printer and accepted by the parser.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Wrap => "wrap",
        }
    }

    /// Human-readable description of the contract, used by differential
    /// reports and diagnostics.
    pub fn description(self) -> &'static str {
        match self {
            Self::Strict => "checked signed i64 arithmetic (overflow traps)",
            Self::Wrap => "wrapping two's-complement i64 arithmetic (overflow wraps modulo 2^64)",
        }
    }

    /// Parses the header attribute value.  A small set of historical/alias
    /// spellings is accepted so extracted or hand-written files stay usable;
    /// the printer always emits the canonical [`Self::as_str`] form.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "strict" | "checked" | "checked-signed" | "checked_signed" | "checked-arithmetic"
            | "checked_arithmetic" | "safe" | "trapping" | "trap" => Some(Self::Strict),
            "wrap" | "wrapping" | "wrap-around" | "wrap_around" | "wraparound"
            | "overflow-wrap" | "overflow_wrap" | "wrapping-signed" | "wrapping_signed"
            | "twos-complement" | "two's-complement" | "mod-2^64" => Some(Self::Wrap),
            _ => None,
        }
    }

    /// `true` when the function wraps on overflow.
    pub fn is_wrapping(self) -> bool {
        matches!(self, Self::Wrap)
    }
}

impl fmt::Display for IntegerRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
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
    pub span: SourceSpan,
}

impl Instruction {
    pub fn new(result: Option<ValueId>, opcode: Opcode) -> Self {
        let ty = opcode.result_type();
        Self {
            result,
            ty,
            opcode,
            span: SourceSpan::UNKNOWN,
        }
    }

    pub fn with_span(mut self, span: SourceSpan) -> Self {
        self.span = span;
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhiIncoming {
    pub predecessor: BlockId,
    pub value: ValueId,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Phi {
    pub result: ValueId,
    pub ty: Type,
    pub incoming: Vec<PhiIncoming>,
    pub span: SourceSpan,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Terminator {
    Jump(BlockId),
    Branch {
        condition: ValueId,
        then_block: BlockId,
        else_block: BlockId,
    },
    Return(Option<ValueId>),
    Trap(i64),
}

impl Terminator {
    pub fn successors(&self) -> Vec<BlockId> {
        match self {
            Self::Jump(target) => vec![*target],
            Self::Branch {
                then_block,
                else_block,
                ..
            } => {
                if then_block == else_block {
                    vec![*then_block]
                } else {
                    vec![*then_block, *else_block]
                }
            }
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
    pub span: SourceSpan,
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
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Function {
    pub name: String,
    pub parameters: Vec<Parameter>,
    pub return_type: Type,
    /// The integer arithmetic contract this function executes and optimizes
    /// under.  Persisted in the function header so save/reopen and standalone
    /// extraction preserve it.  Old files omit the attribute and default to
    /// [`IntegerRule::Strict`], preserving the historical checked behavior.
    pub integer_rule: IntegerRule,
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

