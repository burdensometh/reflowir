//! Executable backward slicing for a single `return` or `print` criterion.
//!
//! Given a validated [`Function`] and a [`SliceTarget`], [`slice_function`] builds
//! a new SSA function that is a compact, independently executable slice:
//!
//! * every block on an entry→target path keeps its **original terminator**, so
//!   the branch conditions that guard the criterion are evaluated with exactly
//!   the same values as in the original (this includes loop branch conditions
//!   and the loop phis they depend on);
//! * the full SSA data dependency cone of the criterion, of every retained
//!   terminator operand and of every retained effect is kept;
//! * every effectful or trapping instruction that may execute before the
//!   criterion is retained (stores, loads, calls, asserts, prints and
//!   div/rem/shift traps), together with memory dependencies of retained
//!   loads, so a trap or a value-affecting store that precedes the target is
//!   not lost;
//! * edges leaving the entry→target core are redirected to a single sink
//!   block (`trap` by default, or a type-correct neutral return), and blocks
//!   outside the core are omitted, so an input on which the original never
//!   reaches the target cannot observe a fabricated criterion output;
//! * pure instructions and phis outside the dependency/effect sets are
//!   dropped, so unrelated side-effect-free computations no longer execute.
//!
//! The generated function is re-validated with the default verifier before it
//! is returned.  Value and block ids are never renumbered, which keeps the
//! correspondence with the source program obvious and makes phi edge rebuilds
//! local.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use crate::ir::{
    BinaryOp, Block, BlockId, Function, Instruction, Opcode, PhiIncoming, Program, SourceSpan,
    Terminator, Type, ValueId,
};
use crate::rewrite::{DeadCodeElimination, Pass, PassContext};
use crate::verify::{validate_function, Diagnostic, VerificationOptions};

use super::{reachable_blocks, AliasAnalysis, AliasClass, ControlFlowGraph};

/// Trap code emitted by sink blocks on paths that cannot reach the criterion.
/// The number echoes the task family (`A07`).
pub const SLICE_SINK_TRAP_CODE: i64 = 7207;
/// Trap code used when the criterion block is statically unreachable.
pub const SLICE_UNREACHABLE_TRAP_CODE: i64 = 7208;

/// The instruction site that anchors a slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SliceTarget {
    /// The `print` instruction at instruction index `index` of block `block`
    /// (the index is the position inside [`Block::instructions`]).
    Print { block: BlockId, index: usize },
    /// The `return` terminator of `block`.
    Return { block: BlockId },
}

/// Alternative vocabulary for the slice anchor, matching the
/// `SliceReason::Criterion` terminology in the diagnostic slice analysis.
pub use SliceTarget as SliceCriterion;

impl SliceTarget {
    /// The block containing the criterion site.
    pub fn block(self) -> BlockId {
        match self {
            SliceTarget::Print { block, .. } | SliceTarget::Return { block } => block,
        }
    }

    /// A stable textual description used in metadata and CLI output.
    pub fn description(self) -> String {
        match self {
            SliceTarget::Print { block, index } => format!("{block}:print:{index}"),
            SliceTarget::Return { block } => format!("{block}:return"),
        }
    }

    /// Locate a target from the analyst-facing spec grammar:
    ///
    /// * `b3:return` — the return terminator of block `b3`;
    /// * `b3:print` — the unique print instruction in `b3`;
    /// * `b3:print:k` — the `k`-th print instruction in `b3` (0-based);
    /// * `%7` — the first print using value `%7`, otherwise the return of
    ///   `%7` (deterministic block/instruction order).
    ///
    /// Dot-separated spellings such as `b3.print.0` are accepted as well.
    pub fn parse_spec(function: &Function, spec: &str) -> Result<Self, SliceError> {
        let normalized = spec
            .trim()
            .replace(".print.", ":print:")
            .replace(".print", ":print")
            .replace(".return", ":return");
        let spec = normalized.as_str();
        if let Some(value) = parse_value_id(spec) {
            return Self::for_value(function, value).ok_or(SliceError::TargetValueNotFound(value));
        }
        let mut parts = spec.split(':');
        let block_token = parts.next().unwrap_or_default();
        let block = parse_block_id(block_token)
            .ok_or_else(|| SliceError::BadTargetSpec(spec.to_string()))?;
        let block_obj = function
            .block(block)
            .ok_or(SliceError::UnknownBlock(block))?;
        match parts.next().unwrap_or_default() {
            "return" => {
                if !matches!(block_obj.terminator, Terminator::Return(_)) {
                    return Err(SliceError::NotReturnSite(block));
                }
                if parts.next().is_some() {
                    return Err(SliceError::BadTargetSpec(spec.to_string()));
                }
                Ok(Self::Return { block })
            }
            "print" => {
                let prints: Vec<usize> = block_obj
                    .instructions
                    .iter()
                    .enumerate()
                    .filter_map(|(index, instruction)| {
                        matches!(instruction.opcode, Opcode::Print(_)).then_some(index)
                    })
                    .collect();
                match parts.next() {
                    None => match prints.as_slice() {
                        [index] => Ok(Self::Print {
                            block,
                            index: *index,
                        }),
                        [] => Err(SliceError::NoPrintInBlock(block)),
                        indices => Err(SliceError::AmbiguousPrint {
                            block,
                            ordinals: indices
                                .iter()
                                .enumerate()
                                .map(|(ordinal, index)| (ordinal, *index))
                                .collect(),
                        }),
                    },
                    Some(ordinal_token) => {
                        if parts.next().is_some() {
                            return Err(SliceError::BadTargetSpec(spec.to_string()));
                        }
                        let ordinal = ordinal_token
                            .trim()
                            .parse::<usize>()
                            .map_err(|_| SliceError::BadTargetSpec(spec.to_string()))?;
                        let index = prints.get(ordinal).copied().ok_or(
                            SliceError::PrintOrdinalOutOfRange {
                                block,
                                ordinal,
                                count: prints.len(),
                            },
                        )?;
                        Ok(Self::Print { block, index })
                    }
                }
            }
            _ => Err(SliceError::BadTargetSpec(spec.to_string())),
        }
    }

    /// Find a criterion site whose criterion value is `value`: first a print
    /// consuming it (in block/instruction order), otherwise a return of it.
    pub fn for_value(function: &Function, value: ValueId) -> Option<Self> {
        let mut print_match = None;
        let mut return_match = None;
        for block in &function.blocks {
            for (index, instruction) in block.instructions.iter().enumerate() {
                if let Opcode::Print(printed) = &instruction.opcode {
                    if *printed == value && print_match.is_none() {
                        print_match = Some(Self::Print {
                            block: block.id,
                            index,
                        });
                    }
                }
            }
            if let Terminator::Return(Some(returned)) = &block.terminator {
                if *returned == value && return_match.is_none() {
                    return_match = Some(Self::Return { block: block.id });
                }
            }
        }
        print_match.or(return_match)
    }

    /// Check that the target names a real return/print site.
    pub fn validate(self, function: &Function) -> Result<(), SliceError> {
        match self {
            Self::Print { block, index } => {
                let block_obj = function
                    .block(block)
                    .ok_or(SliceError::UnknownBlock(block))?;
                let instruction = block_obj.instructions.get(index).ok_or(
                    SliceError::InstructionIndexOutOfRange {
                        block,
                        index,
                        len: block_obj.instructions.len(),
                    },
                )?;
                if !matches!(instruction.opcode, Opcode::Print(_)) {
                    return Err(SliceError::NotPrintSite { block, index });
                }
                Ok(())
            }
            Self::Return { block } => {
                let block_obj = function
                    .block(block)
                    .ok_or(SliceError::UnknownBlock(block))?;
                if !matches!(block_obj.terminator, Terminator::Return(_)) {
                    return Err(SliceError::NotReturnSite(block));
                }
                Ok(())
            }
        }
    }
}

/// How paths that cannot reach the criterion terminate in the slice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SinkBehavior {
    /// Emit `trap <SLICE_SINK_TRAP_CODE>` (or the unreachable code).  This
    /// never produces a return or print value and is the default because it
    /// makes "target not reached" unambiguous.
    #[default]
    Trap,
    /// Emit a type-correct neutral `return` (`0` for `i64`/`i1`, a fresh
    /// allocation for `ptr`, bare `return` for `unit`).  Useful when the slice
    /// is driven through a harness that expects every execution to complete.
    NeutralReturn,
}

/// Options controlling slice generation.
#[derive(Clone, Debug)]
pub struct SliceOptions {
    /// Retain effectful/trapping instructions that may execute before the
    /// criterion.  Enabled by default; turning it off is only appropriate for
    /// pure data-cone experiments.
    pub preserve_preceding_effects: bool,
    /// Retain stores that may alias a retained load and may precede it.
    pub preserve_memory_dependencies: bool,
    /// Termination strategy for irrelevant regions.
    pub sink: SinkBehavior,
    /// Run the checked [`DeadCodeElimination`] pass after construction and
    /// re-validate.  The selector already removes dead pure computations;
    /// this is an extra safety net.
    pub run_dce: bool,
    /// Validate the source before slicing and the generated function after.
    pub validate: bool,
}

impl Default for SliceOptions {
    fn default() -> Self {
        Self {
            preserve_preceding_effects: true,
            preserve_memory_dependencies: true,
            sink: SinkBehavior::Trap,
            run_dce: false,
            validate: true,
        }
    }
}

/// Statistics about a generated slice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SliceReport {
    pub target: SliceTarget,
    /// False when the criterion block is unreachable from the entry in the
    /// source; the generated slice then consists solely of sink blocks.
    pub target_reachable: bool,
    pub source_blocks: usize,
    /// Blocks lying on at least one entry→target path and kept with their
    /// original terminators.
    pub core_blocks: usize,
    pub output_blocks: usize,
    pub source_instructions: usize,
    /// Original instruction sites retained in the core.
    pub kept_instructions: usize,
    pub source_phis: usize,
    pub kept_phis: usize,
    pub sink_behavior: SinkBehavior,
    pub sink_trap_code: i64,
    pub ran_dce: bool,
}

/// A validated sliced program together with its selection report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeneratedSlice {
    pub program: Program,
    pub report: SliceReport,
}

/// Errors that can occur while building an executable slice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SliceError {
    /// The source function failed validation before slicing.
    InvalidSource(Vec<Diagnostic>),
    MissingFunction(String),
    UnknownBlock(BlockId),
    InstructionIndexOutOfRange {
        block: BlockId,
        index: usize,
        len: usize,
    },
    NotPrintSite {
        block: BlockId,
        index: usize,
    },
    NotReturnSite(BlockId),
    NoPrintInBlock(BlockId),
    AmbiguousPrint {
        block: BlockId,
        ordinals: Vec<(usize, usize)>,
    },
    PrintOrdinalOutOfRange {
        block: BlockId,
        ordinal: usize,
        count: usize,
    },
    BadTargetSpec(String),
    TargetValueNotFound(ValueId),
    /// Phi incoming edges could not be rebuilt to match the sliced CFG.
    PhiRebuild {
        block: BlockId,
        phi: ValueId,
        predecessor: BlockId,
    },
    /// The generated slice failed SSA verification.
    InvalidGenerated(Vec<Diagnostic>),
    /// The optional DCE pass rejected the slice.
    Rewrite(String),
}

impl fmt::Display for SliceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SliceError::InvalidSource(diagnostics) => {
                write!(f, "source program is invalid:\n  ")?;
                for diagnostic in diagnostics {
                    write!(f, "{diagnostic}\n  ")?;
                }
                Ok(())
            }
            SliceError::MissingFunction(name) => write!(f, "function `{name}` not found"),
            SliceError::UnknownBlock(block) => write!(f, "unknown block {block}"),
            SliceError::InstructionIndexOutOfRange { block, index, len } => write!(
                f,
                "instruction index {index} is out of range for block {block} (len={len})"
            ),
            SliceError::NotPrintSite { block, index } => {
                write!(f, "{block} instruction #{index} is not a print")
            }
            SliceError::NotReturnSite(block) => {
                write!(f, "{block} terminator is not a return")
            }
            SliceError::NoPrintInBlock(block) => write!(f, "block {block} contains no print"),
            SliceError::AmbiguousPrint { block, ordinals } => write!(
                f,
                "block {block} contains multiple prints; use `{block}:print:<ordinal>` (ordinals={ordinals:?})"
            ),
            SliceError::PrintOrdinalOutOfRange {
                block,
                ordinal,
                count,
            } => write!(
                f,
                "print ordinal {ordinal} out of range for block {block} (prints={count})"
            ),
            SliceError::BadTargetSpec(spec) => write!(
                f,
                "invalid slice target `{spec}`; expected `b<id>:return`, `b<id>:print[:<ordinal>]` or `%<value>`"
            ),
            SliceError::TargetValueNotFound(value) => {
                write!(f, "no print or return site consumes {value}")
            }
            SliceError::PhiRebuild {
                block,
                phi,
                predecessor,
            } => write!(
                f,
                "phi {phi} in {block} has no incoming value for sliced predecessor {predecessor}"
            ),
            SliceError::InvalidGenerated(diagnostics) => {
                write!(f, "generated slice failed SSA validation:\n  ")?;
                for diagnostic in diagnostics {
                    write!(f, "{diagnostic}\n  ")?;
                }
                Ok(())
            }
            SliceError::Rewrite(message) => write!(f, "slice optimization failed: {message}"),
        }
    }
}

impl std::error::Error for SliceError {}

fn parse_block_id(text: &str) -> Option<BlockId> {
    text.strip_prefix('b')
        .and_then(|value| value.parse::<u32>().ok())
        .map(BlockId)
}

fn parse_value_id(text: &str) -> Option<ValueId> {
    text.strip_prefix('%')
        .and_then(|value| value.parse::<u32>().ok())
        .map(ValueId)
}

/// Slice `function` at `target` with default options and return the resulting
/// standalone function.
pub fn slice_function(function: &Function, target: SliceTarget) -> Result<Function, SliceError> {
    Ok(build_slice(function, target, &SliceOptions::default())?.0)
}

/// Slice `function` at `target` with explicit options.
pub fn slice_function_with_options(
    function: &Function,
    target: SliceTarget,
    options: &SliceOptions,
) -> Result<Function, SliceError> {
    Ok(build_slice(function, target, options)?.0)
}

/// Slice the named function of `program` and wrap the result in a new
/// single-function program (the original program and its other functions are
/// not modified).
pub fn slice_program(
    program: &Program,
    function_name: &str,
    target: SliceTarget,
) -> Result<Program, SliceError> {
    Ok(
        generate_slice_with_options(program, function_name, target, &SliceOptions::default())?
            .program,
    )
}

/// Full slice generation with report and default options.
pub fn generate_slice(
    program: &Program,
    function_name: &str,
    target: SliceTarget,
) -> Result<GeneratedSlice, SliceError> {
    generate_slice_with_options(program, function_name, target, &SliceOptions::default())
}

/// Full slice generation with explicit options.
pub fn generate_slice_with_options(
    program: &Program,
    function_name: &str,
    target: SliceTarget,
    options: &SliceOptions,
) -> Result<GeneratedSlice, SliceError> {
    let function = program
        .function(function_name)
        .ok_or_else(|| SliceError::MissingFunction(function_name.to_string()))?;
    let (sliced, report) = build_slice(function, target, options)?;
    let mut output = Program {
        format_version: program.format_version,
        functions: vec![sliced],
        metadata: program.metadata.clone(),
    };
    output
        .metadata
        .insert("reflowir.slice".to_string(), "executable".to_string());
    output.metadata.insert(
        "reflowir.slice.function".to_string(),
        function_name.to_string(),
    );
    output
        .metadata
        .insert("reflowir.slice.target".to_string(), target.description());
    Ok(GeneratedSlice {
        program: output,
        report,
    })
}

/// Alias for callers that think of the operation as "building an executable
/// slice program".
pub fn generate_executable_slice(
    program: &Program,
    function_name: &str,
    target: SliceTarget,
) -> Result<Program, SliceError> {
    slice_program(program, function_name, target)
}

/// Alternative name for [`slice_program`].
pub fn slice_to_program(
    program: &Program,
    function_name: &str,
    target: SliceTarget,
) -> Result<Program, SliceError> {
    slice_program(program, function_name, target)
}

/// Alternative name for [`generate_slice`].
pub fn generate_sliced_program(
    program: &Program,
    function_name: &str,
    target: SliceTarget,
) -> Result<GeneratedSlice, SliceError> {
    generate_slice(program, function_name, target)
}

/// Alternative name for [`slice_function`].
pub fn slice_to_function(function: &Function, target: SliceTarget) -> Result<Function, SliceError> {
    slice_function(function, target)
}

/// Alias for callers that think of the operation as "building a slice
/// function".
pub fn build_executable_slice(
    function: &Function,
    target: SliceTarget,
) -> Result<Function, SliceError> {
    slice_function(function, target)
}

/// Parse `spec` against `function` and slice it in one call.
pub fn slice_function_spec(function: &Function, spec: &str) -> Result<Function, SliceError> {
    let target = SliceTarget::parse_spec(function, spec)?;
    slice_function(function, target)
}

/// Slice the site that consumes `value` (a print operand or a returned
/// value).  This is the value-criterion entry point mirroring
/// [`backward_slice`](crate::analysis::backward_slice).
pub fn slice_for_value(function: &Function, value: ValueId) -> Result<Function, SliceError> {
    let target =
        SliceTarget::for_value(function, value).ok_or(SliceError::TargetValueNotFound(value))?;
    slice_function(function, target)
}

/// Parse `spec` against the named function of `program` and slice the program.
pub fn slice_program_spec(
    program: &Program,
    function_name: &str,
    spec: &str,
) -> Result<Program, SliceError> {
    let function = program
        .function(function_name)
        .ok_or_else(|| SliceError::MissingFunction(function_name.to_string()))?;
    let target = SliceTarget::parse_spec(function, spec)?;
    slice_program(program, function_name, target)
}

#[derive(Clone, Copy, Debug)]
enum DefSite {
    Param,
    Phi(BlockId, usize),
    Inst(BlockId, usize),
}

#[derive(Clone, Copy, Debug)]
struct StoreSite {
    block: BlockId,
    index: usize,
    address: ValueId,
}

#[derive(Clone, Debug, Default)]
struct Selection {
    live_insts: BTreeSet<(BlockId, usize)>,
    live_phis: BTreeSet<(BlockId, usize)>,
}

struct Selector<'a> {
    func: &'a Function,
    reach: &'a BTreeMap<BlockId, BTreeSet<BlockId>>,
    aliases: &'a AliasAnalysis,
    defs: &'a BTreeMap<ValueId, DefSite>,
    stores: &'a [StoreSite],
    core: &'a BTreeSet<BlockId>,
    options: &'a SliceOptions,
    target_block: BlockId,
    /// Instruction index of a print criterion, or `usize::MAX` for a return
    /// criterion (every instruction in the target block precedes it).
    target_pos: usize,
    live_values: BTreeSet<ValueId>,
    live_insts: BTreeSet<(BlockId, usize)>,
    live_phis: BTreeSet<(BlockId, usize)>,
    work: VecDeque<ValueId>,
}

impl<'a> Selector<'a> {
    /// May instruction `(xb, xi)` execute before the criterion point
    /// `(tb, tp)`?  This is a conservative may-analysis: same-block order is
    /// exact for one straight-line execution, and a later instruction in the
    /// target block counts as preceding when the block belongs to a cycle
    /// (so loop-carried effects are retained).
    fn may_precede(&self, xb: BlockId, xi: usize, tb: BlockId, tp: usize) -> bool {
        if xb == tb {
            return xi <= tp || self.reach.get(&tb).is_some_and(|set| set.contains(&tb));
        }
        self.reach.get(&xb).is_some_and(|set| set.contains(&tb))
    }

    fn select_inst(&mut self, block: BlockId, index: usize) {
        if self.live_insts.insert((block, index)) {
            if let Some(instruction) = self
                .func
                .block(block)
                .and_then(|block| block.instructions.get(index))
            {
                self.work.extend(instruction.opcode.operands());
            }
        }
    }

    fn select_phi(&mut self, block: BlockId, index: usize) {
        if self.live_phis.insert((block, index)) {
            if let Some(phi) = self
                .func
                .block(block)
                .and_then(|block| block.phis.get(index))
            {
                self.work
                    .extend(phi.incoming.iter().map(|incoming| incoming.value));
            }
        }
    }

    fn seed(&mut self, target: SliceTarget) {
        match target {
            SliceTarget::Print { block, index } => self.select_inst(block, index),
            SliceTarget::Return { block } => {
                if let Some(Terminator::Return(Some(value))) =
                    self.func.block(block).map(|block| &block.terminator)
                {
                    self.work.push_back(*value);
                }
            }
        }
        // Every terminator of a core block stays in the slice verbatim, so
        // all of its operands (branch conditions, return values) are roots.
        for block in self.core {
            if let Some(block) = self.func.block(*block) {
                self.work.extend(block.terminator.operands());
            }
        }
        // Order/effect preservation: every effectful or trapping instruction
        // that may run before the criterion is a root.
        if self.options.preserve_preceding_effects {
            for block_id in self.core {
                let Some(block_obj) = self.func.block(*block_id) else {
                    continue;
                };
                for (index, instruction) in block_obj.instructions.iter().enumerate() {
                    let is_effect_or_trap =
                        instruction.opcode.effect().may_observe() || instruction.opcode.can_trap();
                    if is_effect_or_trap
                        && self.may_precede(*block_id, index, self.target_block, self.target_pos)
                    {
                        self.select_inst(*block_id, index);
                    }
                }
            }
        }
    }

    fn run(mut self) -> Selection {
        while let Some(value) = self.work.pop_front() {
            if !self.live_values.insert(value) {
                continue;
            }
            match self.defs.get(&value) {
                None | Some(DefSite::Param) => {}
                Some(DefSite::Phi(block, index)) => self.select_phi(*block, *index),
                Some(DefSite::Inst(block, index)) => {
                    self.select_inst(*block, *index);
                    if self.options.preserve_memory_dependencies {
                        self.add_memory_dependencies(*block, *index);
                    }
                }
            }
        }
        Selection {
            live_insts: self.live_insts,
            live_phis: self.live_phis,
        }
    }

    /// When a retained load's result is live, retain every store that may
    /// alias its address and may execute before the load.
    fn add_memory_dependencies(&mut self, load_block: BlockId, load_index: usize) {
        let Some(instruction) = self
            .func
            .block(load_block)
            .and_then(|block| block.instructions.get(load_index))
        else {
            return;
        };
        let Opcode::Load { address, .. } = &instruction.opcode else {
            return;
        };
        for store in self.stores {
            let may_alias = self.aliases.classify(store.address, *address) != AliasClass::NoAlias;
            let may_order = self.may_precede(store.block, store.index, load_block, load_index);
            if may_alias && may_order {
                self.select_inst(store.block, store.index);
            }
        }
    }
}

fn build_slice(
    function: &Function,
    target: SliceTarget,
    options: &SliceOptions,
) -> Result<(Function, SliceReport), SliceError> {
    if options.validate {
        let report = validate_function(function, &VerificationOptions::default());
        if !report.is_valid() {
            return Err(SliceError::InvalidSource(
                report.errors().cloned().collect(),
            ));
        }
    }
    target.validate(function)?;

    let cfg = ControlFlowGraph::new(function);
    let entry_reachable = reachable_blocks(&cfg);
    let target_block = target.block();
    let target_reachable = entry_reachable.contains(&target_block);
    let target_pos = match target {
        SliceTarget::Print { index, .. } => index,
        SliceTarget::Return { .. } => usize::MAX,
    };

    // Blocks that can reach the criterion block (reverse CFG reachability).
    let mut to_target = BTreeSet::new();
    let mut queue = VecDeque::from([target_block]);
    while let Some(block) = queue.pop_front() {
        if to_target.insert(block) {
            for predecessor in cfg.predecessors(block) {
                queue.push_back(*predecessor);
            }
        }
    }
    // The core is the intersection with entry-reachable blocks: exactly the
    // blocks lying on at least one entry→target path.
    let core: BTreeSet<BlockId> = entry_reachable.intersection(&to_target).copied().collect();

    // Transitive successor closure over paths of at least one edge.
    let mut reach: BTreeMap<BlockId, BTreeSet<BlockId>> = function
        .blocks
        .iter()
        .map(|block| {
            (
                block.id,
                cfg.successors(block.id)
                    .iter()
                    .copied()
                    .collect::<BTreeSet<_>>(),
            )
        })
        .collect();
    loop {
        let mut changed = false;
        let blocks: Vec<BlockId> = reach.keys().copied().collect();
        for block in blocks {
            let extra: BTreeSet<BlockId> = reach[&block]
                .iter()
                .flat_map(|successor| reach.get(successor).into_iter().flatten().copied())
                .collect();
            let before = reach[&block].len();
            reach.get_mut(&block).expect("reach entry").extend(extra);
            if reach[&block].len() != before {
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let aliases = AliasAnalysis::compute(function);
    let mut defs = BTreeMap::<ValueId, DefSite>::new();
    for parameter in &function.parameters {
        defs.insert(parameter.value, DefSite::Param);
    }
    for block in &function.blocks {
        for (phi_index, phi) in block.phis.iter().enumerate() {
            defs.insert(phi.result, DefSite::Phi(block.id, phi_index));
        }
        for (instruction_index, instruction) in block.instructions.iter().enumerate() {
            if let Some(result) = instruction.result {
                defs.insert(result, DefSite::Inst(block.id, instruction_index));
            }
        }
    }
    let stores: Vec<StoreSite> = function
        .blocks
        .iter()
        .flat_map(|block| {
            block
                .instructions
                .iter()
                .enumerate()
                .filter_map(move |(index, instruction)| match &instruction.opcode {
                    Opcode::Store { address, .. } => Some(StoreSite {
                        block: block.id,
                        index,
                        address: *address,
                    }),
                    _ => None,
                })
        })
        .collect();

    let selection = if target_reachable {
        let selector = Selector {
            func: function,
            reach: &reach,
            aliases: &aliases,
            defs: &defs,
            stores: &stores,
            core: &core,
            options,
            target_block,
            target_pos,
            live_values: BTreeSet::new(),
            live_insts: BTreeSet::new(),
            live_phis: BTreeSet::new(),
            work: VecDeque::new(),
        };
        let mut selector = selector;
        selector.seed(target);
        selector.run()
    } else {
        Selection::default()
    };

    let source_instructions: usize = function.blocks.iter().map(|b| b.instructions.len()).sum();
    let source_phis: usize = function.blocks.iter().map(|b| b.phis.len()).sum();
    let mut kept_instructions = 0usize;
    let mut kept_phis = 0usize;
    let mut next_value = function.max_value_id() + 1;
    let sink_code = if target_reachable {
        SLICE_SINK_TRAP_CODE
    } else {
        SLICE_UNREACHABLE_TRAP_CODE
    };

    // A single fresh sink block absorbs every edge that leaves the core.
    // It is only emitted when such an edge exists (or when the target is
    // statically unreachable, in which case the sink is the whole function).
    let sink_id = BlockId(function.max_block_id().saturating_add(1));
    let mut needs_sink = !target_reachable;
    if target_reachable {
        for block_id in &core {
            if let Some(block) = function.block(*block_id) {
                if block
                    .terminator
                    .successors()
                    .iter()
                    .any(|successor| !core.contains(successor))
                {
                    needs_sink = true;
                    break;
                }
            }
        }
    }

    let mut output = Function {
        name: function.name.clone(),
        parameters: function.parameters.clone(),
        return_type: function.return_type,
        entry: function.entry,
        blocks: Vec::with_capacity(core.len() + 1),
    };
    if !target_reachable {
        output.entry = sink_id;
    }

    for block in &function.blocks {
        if target_reachable && core.contains(&block.id) {
            let mut phis = Vec::new();
            for (phi_index, phi) in block.phis.iter().enumerate() {
                if selection.live_phis.contains(&(block.id, phi_index)) {
                    phis.push(phi.clone());
                    kept_phis += 1;
                }
            }
            let mut instructions = Vec::new();
            for (instruction_index, instruction) in block.instructions.iter().enumerate() {
                if selection
                    .live_insts
                    .contains(&(block.id, instruction_index))
                {
                    instructions.push(instruction.clone());
                    kept_instructions += 1;
                }
            }
            let terminator = remap_terminator(&block.terminator, &core, sink_id);
            output.blocks.push(Block {
                id: block.id,
                name: block.name.clone(),
                phis,
                instructions,
                terminator,
                span: block.span,
            });
        }
    }

    if needs_sink {
        let (instructions, terminator) = build_sink_shell(
            function.return_type,
            options.sink,
            sink_code,
            &mut next_value,
        );
        output.blocks.push(Block {
            id: sink_id,
            name: "slice-sink".to_string(),
            phis: Vec::new(),
            instructions,
            terminator,
            span: SourceSpan::UNKNOWN,
        });
    }

    rebuild_phi_edges(&mut output)?;

    if options.run_dce {
        let mut context = PassContext::default();
        DeadCodeElimination::default()
            .run(&mut output, &mut context)
            .map_err(|error| SliceError::Rewrite(error.to_string()))?;
    }

    if options.validate {
        let report = validate_function(&output, &VerificationOptions::default());
        if !report.is_valid() {
            return Err(SliceError::InvalidGenerated(
                report.errors().cloned().collect(),
            ));
        }
    }

    let report = SliceReport {
        target,
        target_reachable,
        source_blocks: function.blocks.len(),
        core_blocks: core.len(),
        output_blocks: output.blocks.len(),
        source_instructions,
        kept_instructions,
        source_phis,
        kept_phis,
        sink_behavior: options.sink,
        sink_trap_code: sink_code,
        ran_dce: options.run_dce,
    };
    Ok((output, report))
}

/// Rewrite terminator successors that leave the core to the shared sink.
/// Terminator operands (branch conditions, return values) are untouched.
fn remap_terminator(
    terminator: &Terminator,
    core: &BTreeSet<BlockId>,
    sink: BlockId,
) -> Terminator {
    let map = |block: BlockId| if core.contains(&block) { block } else { sink };
    match terminator {
        Terminator::Jump(target) => Terminator::Jump(map(*target)),
        Terminator::Branch {
            condition,
            then_block,
            else_block,
        } => Terminator::Branch {
            condition: *condition,
            then_block: map(*then_block),
            else_block: map(*else_block),
        },
        other => other.clone(),
    }
}

/// Build the body/terminator for the shared sink block reached by edges that
/// leave the core.  Trap shells carry no values; neutral-return shells emit a
/// type-correct constant/alloc and return it with a fresh unique value id.
fn build_sink_shell(
    return_type: Type,
    behavior: SinkBehavior,
    trap_code: i64,
    next_value: &mut u32,
) -> (Vec<Instruction>, Terminator) {
    match behavior {
        SinkBehavior::Trap => (Vec::new(), Terminator::Trap(trap_code)),
        SinkBehavior::NeutralReturn => match return_type {
            Type::Unit => (Vec::new(), Terminator::Return(None)),
            Type::I64 => {
                let value = ValueId(*next_value);
                *next_value = next_value.saturating_add(1);
                let instruction = Instruction::new(Some(value), Opcode::Const(0));
                (vec![instruction], Terminator::Return(Some(value)))
            }
            Type::I1 => {
                let constant = ValueId(*next_value);
                *next_value = next_value.saturating_add(1);
                let result = ValueId(*next_value);
                *next_value = next_value.saturating_add(1);
                let constant_instruction = Instruction::new(Some(constant), Opcode::Const(0));
                let compare = Instruction::new(
                    Some(result),
                    Opcode::Binary {
                        op: BinaryOp::Eq,
                        lhs: constant,
                        rhs: constant,
                    },
                );
                (
                    vec![constant_instruction, compare],
                    Terminator::Return(Some(result)),
                )
            }
            Type::Ptr => {
                let pointer = ValueId(*next_value);
                *next_value = next_value.saturating_add(1);
                let allocation = Instruction::new(Some(pointer), Opcode::Alloc { cells: 1 });
                (vec![allocation], Terminator::Return(Some(pointer)))
            }
        },
    }
}

/// Rewrite retained phi incoming lists so they exactly match the predecessor
/// set of the sliced CFG.  Core terminators are unchanged and every block id
/// is retained, so every surviving predecessor still has its original incoming
/// value; shelled blocks only lose outgoing edges.
fn rebuild_phi_edges(function: &mut Function) -> Result<(), SliceError> {
    let cfg = ControlFlowGraph::new(function);
    for block in function.blocks.iter_mut() {
        let expected: BTreeSet<BlockId> = cfg.predecessors(block.id).iter().copied().collect();
        for phi in &mut block.phis {
            let original: BTreeMap<BlockId, ValueId> = phi
                .incoming
                .iter()
                .map(|incoming| (incoming.predecessor, incoming.value))
                .collect();
            let mut rebuilt = Vec::with_capacity(expected.len());
            for predecessor in &expected {
                let Some(value) = original.get(predecessor).copied() else {
                    return Err(SliceError::PhiRebuild {
                        block: block.id,
                        phi: phi.result,
                        predecessor: *predecessor,
                    });
                };
                rebuilt.push(PhiIncoming {
                    predecessor: *predecessor,
                    value,
                });
            }
            phi.incoming = rebuilt;
        }
    }
    Ok(())
}
