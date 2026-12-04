use std::collections::BTreeMap;
use std::fmt;

use crate::compare::{compare_functions, ComparisonOptions, Counterexample};
use crate::ir::Function;
use crate::verify::{validate_function, VerificationOptions};

use super::transaction::{RewriteTransaction, TxPass};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub function: String,
    pub pass: String,
    pub summary: String,
}

#[derive(Clone, Debug, Default)]
pub struct PassContext {
    pub changes: Vec<Change>,
    pub counters: BTreeMap<String, u64>,
}

impl PassContext {
    pub fn record(&mut self, function: &str, pass: &str, summary: impl Into<String>) {
        self.changes.push(Change {
            function: function.into(),
            pass: pass.into(),
            summary: summary.into(),
        });
    }

    pub fn increment(&mut self, name: &str, amount: u64) {
        *self.counters.entry(name.into()).or_default() += amount;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PassError {
    InvalidBefore {
        pass: String,
        diagnostics: Vec<String>,
    },
    InvalidAfter {
        pass: String,
        diagnostics: Vec<String>,
    },
    NotEquivalent {
        pass: String,
        counterexample: Counterexample,
    },
    Rejected {
        pass: String,
        reason: String,
    },
}

impl fmt::Display for PassError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for PassError {}

/// The legacy pass interface.  Implementations mutate `function` directly and
/// record into `context`; the pipeline wraps each invocation in a transaction
/// checkpoint so a failure (from the pass itself, validation, or the
/// differential check) undoes exactly that pass's edits, records, and any
/// transaction participants.
///
/// New passes should implement [`TxPass`] instead and mutate through
/// [`RewriteTransaction`]'s journaled API, which avoids the per-pass IR
/// checkpoint clone that raw mutation requires.
pub trait Pass: Send + Sync {
    fn name(&self) -> &'static str;
    fn run(&self, function: &mut Function, context: &mut PassContext) -> Result<bool, PassError>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PassReport {
    pub pass: String,
    pub changed: bool,
    pub changes: Vec<Change>,
}

/// One registered pipeline step.  Legacy steps keep the old raw-`&mut
/// Function` contract (their boundary uses a full IR checkpoint); transaction
/// native steps use the undo journal and never clone the IR for rollback.
enum PassEntry {
    Legacy(Box<dyn Pass>),
    Transactional(Box<dyn TxPass>),
}

impl PassEntry {
    fn name(&self) -> &'static str {
        match self {
            PassEntry::Legacy(pass) => pass.name(),
            PassEntry::Transactional(pass) => pass.name(),
        }
    }
}

pub struct Pipeline {
    passes: Vec<PassEntry>,
    pub verify_each: bool,
    pub compare_each: bool,
    pub verification: VerificationOptions,
    pub comparison: ComparisonOptions,
}

impl Pipeline {
    pub fn new() -> Self {
        Self {
            passes: Vec::new(),
            verify_each: true,
            compare_each: false,
            verification: VerificationOptions::default(),
            comparison: ComparisonOptions::default(),
        }
    }

    /// Register a legacy [`Pass`].  Existing callers keep working unchanged and
    /// can migrate individual passes to [`Pipeline::push_tx`] incrementally.
    pub fn push<P: Pass + 'static>(&mut self, pass: P) -> &mut Self {
        self.passes.push(PassEntry::Legacy(Box::new(pass)));
        self
    }

    /// Register a transaction-native [`TxPass`].  Its IR edits are journaled,
    /// so a failed or rejected step rolls back without cloning the function.
    pub fn push_tx<P: TxPass + 'static>(&mut self, pass: P) -> &mut Self {
        self.passes.push(PassEntry::Transactional(Box::new(pass)));
        self
    }

    /// Run every registered pass as a nested unit inside one unified
    /// transaction over `function`.
    ///
    /// Each pass gets its own savepoint: the pass's IR mutations, change
    /// records/counters, and registered derived-index state commit together
    /// only after post-pass validation (and differential comparison when
    /// enabled) succeeds.  A failure rolls back exactly the failing pass;
    /// passes already committed earlier in the run remain in `function`.
    /// Reports are emitted in registration order with each pass's own change
    /// slice, so successful output ordering is deterministic.
    pub fn run(&self, function: &mut Function) -> Result<Vec<PassReport>, PassError> {
        let initial = validate_function(function, &self.verification);
        if !initial.is_valid() {
            return Err(PassError::InvalidBefore {
                pass: "pipeline".into(),
                diagnostics: initial.errors().map(ToString::to_string).collect(),
            });
        }

        // One transaction for the whole pipeline, borrowing the caller's
        // function.  Journaled steps apply in place with LIFO undo; legacy
        // steps use an explicit IR snapshot at their boundary.
        let mut tx = RewriteTransaction::borrow(function);
        let mut reports = Vec::with_capacity(self.passes.len());

        for entry in &self.passes {
            let name = entry.name().to_owned();
            let checkpoint = match entry {
                PassEntry::Transactional(_) => tx.checkpoint(name.clone()),
                PassEntry::Legacy(_) => tx.checkpoint_full(name.clone()),
            };
            let changes_offset = checkpoint.changes_len();

            // The differential oracle needs the pre-pass function as a value;
            // this clone is an input to comparison only, never the rollback
            // mechanism.  It is taken solely when comparison is enabled.
            let compare_before = if self.compare_each {
                Some(tx.function().clone())
            } else {
                None
            };

            let outcome = match entry {
                PassEntry::Transactional(pass) => pass.run_tx(&mut tx),
                PassEntry::Legacy(pass) => {
                    let (function, context) = tx.inputs();
                    pass.run(function, context)
                }
            };

            let changed = match outcome {
                Ok(changed) => changed,
                Err(error) => {
                    checkpoint.rollback(&mut tx);
                    return Err(error);
                }
            };

            if self.verify_each {
                let validation = validate_function(tx.function(), &self.verification);
                if !validation.is_valid() {
                    let diagnostics = validation
                        .errors()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>();
                    checkpoint.rollback(&mut tx);
                    return Err(PassError::InvalidAfter {
                        pass: name,
                        diagnostics,
                    });
                }
            }

            if changed && self.compare_each {
                let before = compare_before.expect("compare baseline captured");
                let comparison = compare_functions(&before, tx.function(), &self.comparison);
                if let Some(counterexample) = comparison.counterexample {
                    checkpoint.rollback(&mut tx);
                    return Err(PassError::NotEquivalent {
                        pass: name,
                        counterexample,
                    });
                }
            }

            // The nested unit passed all gates: release its savepoint.  Its
            // journal entries remain available to any enclosing savepoint.
            let changes = tx.context().changes[changes_offset..].to_vec();
            reports.push(PassReport {
                pass: name,
                changed,
                changes,
            });
            checkpoint.commit(&mut tx);
        }

        Ok(reports)
    }
}

impl Default for Pipeline {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{BlockId, Opcode, ValueId};
    use crate::parse::parse_program;
    use crate::rewrite::transaction::DerivedIndex;
    use std::any::Any;

    const DIAMOND: &str = include_str!("../../examples/diamond.rir");

    fn diamond() -> Function {
        parse_program(DIAMOND)
            .unwrap()
            .function("main")
            .unwrap()
            .clone()
    }

    /// A legacy pass that applies one safe commutative swap to the `mul` in
    /// b1 (`mul %0, %3` -> `mul %3, %0`), which stays valid and is observable
    /// in the IR.
    struct SafeSwap;
    impl Pass for SafeSwap {
        fn name(&self) -> &'static str {
            "safe-swap"
        }
        fn run(
            &self,
            function: &mut Function,
            context: &mut PassContext,
        ) -> Result<bool, PassError> {
            let block = function.block_mut(BlockId(1)).unwrap();
            let instruction = block
                .instructions
                .iter_mut()
                .find(|instruction| matches!(instruction.opcode, Opcode::Binary { .. }))
                .unwrap();
            if let Opcode::Binary { op, lhs, rhs } = &mut instruction.opcode {
                debug_assert!(matches!(op, crate::ir::BinaryOp::Mul));
                std::mem::swap(lhs, rhs);
            }
            context.record(&function.name, self.name(), "swapped mul operands");
            Ok(true)
        }
    }

    /// Find the binary instruction in block `id` and return its operands.
    fn binary_operands(function: &Function, id: BlockId) -> (ValueId, ValueId) {
        let block = function.block(id).unwrap();
        let instruction = block
            .instructions
            .iter()
            .find(|instruction| matches!(instruction.opcode, Opcode::Binary { .. }))
            .unwrap();
        match &instruction.opcode {
            Opcode::Binary { lhs, rhs, .. } => (*lhs, *rhs),
            _ => unreachable!(),
        }
    }

    /// A legacy pass that mutates then fails; its partial edits must vanish.
    struct MutateAndFail {
        reason: &'static str,
    }
    impl Pass for MutateAndFail {
        fn name(&self) -> &'static str {
            "mutate-and-fail"
        }
        fn run(
            &self,
            function: &mut Function,
            context: &mut PassContext,
        ) -> Result<bool, PassError> {
            function.blocks[0].instructions[0].opcode = Opcode::Const(777);
            context.record(&function.name, self.name(), "partial record");
            Err(PassError::Rejected {
                pass: self.name().into(),
                reason: self.reason.into(),
            })
        }
    }

    /// A pass that corrupts the IR (undefined operand) so post-validation fails.
    struct Corrupt;
    impl Pass for Corrupt {
        fn name(&self) -> &'static str {
            "corrupt"
        }
        fn run(
            &self,
            function: &mut Function,
            _context: &mut PassContext,
        ) -> Result<bool, PassError> {
            function.blocks[0].terminator = crate::ir::Terminator::Branch {
                condition: ValueId(9999),
                then_block: BlockId(1),
                else_block: BlockId(2),
            };
            Ok(true)
        }
    }

    #[test]
    fn legacy_pipeline_reports_in_registration_order_with_change_slices() {
        let mut function = diamond();
        let mut pipeline = Pipeline::new();
        pipeline.push(SafeSwap);
        pipeline.push(RecordingPass {
            label: "second",
            summary: "second change",
        });
        pipeline.push(RecordingPass {
            label: "third",
            summary: "third change",
        });
        let reports = pipeline.run(&mut function).unwrap();
        assert_eq!(
            reports.iter().map(|r| r.pass.as_str()).collect::<Vec<_>>(),
            vec!["safe-swap", "second", "third"]
        );
        assert_eq!(reports[0].changes.len(), 1);
        assert_eq!(reports[0].changes[0].summary, "swapped mul operands");
        assert_eq!(reports[1].changes[0].summary, "second change");
        assert_eq!(reports[2].changes[0].summary, "third change");
        // The safe swap survived commit: original mul is %0, %3 -> swapped %3, %0.
        assert_eq!(
            binary_operands(&function, BlockId(1)),
            (ValueId(3), ValueId(0))
        );
    }

    struct RecordingPass {
        label: &'static str,
        summary: &'static str,
    }
    impl Pass for RecordingPass {
        fn name(&self) -> &'static str {
            self.label
        }
        fn run(
            &self,
            function: &mut Function,
            context: &mut PassContext,
        ) -> Result<bool, PassError> {
            context.record(&function.name, self.name(), self.summary);
            Ok(false)
        }
    }

    #[test]
    fn failing_pass_rolls_back_only_its_own_edits() {
        let mut function = diamond();
        let original = function.clone();
        let mut pipeline = Pipeline::new();
        pipeline.push(SafeSwap);
        pipeline.push(MutateAndFail { reason: "boom" });
        let error = pipeline.run(&mut function).unwrap_err();
        assert!(matches!(error, PassError::Rejected { reason, .. } if reason == "boom"));
        // The failing pass's Const(777) is gone...
        assert_ne!(
            function.blocks[0].instructions[0].opcode,
            Opcode::Const(777)
        );
        assert_eq!(function.blocks[0].instructions[0].opcode, Opcode::Const(0));
        // ...while the earlier committed SafeSwap remains.
        assert_eq!(
            binary_operands(&function, BlockId(1)),
            (ValueId(3), ValueId(0))
        );
        // And the rest of the function is otherwise intact relative to original
        // apart from the committed swap.
        let mut expected = original;
        let block = expected.block_mut(BlockId(1)).unwrap();
        let instruction = block
            .instructions
            .iter_mut()
            .find(|instruction| matches!(instruction.opcode, Opcode::Binary { .. }))
            .unwrap();
        if let Opcode::Binary { lhs, rhs, .. } = &mut instruction.opcode {
            std::mem::swap(lhs, rhs);
        }
        assert_eq!(function, expected);
    }

    #[test]
    fn invalid_after_check_rolls_back_failing_pass() {
        let mut function = diamond();
        let original = function.clone();
        let mut pipeline = Pipeline::new();
        pipeline.push(RecordingPass {
            label: "before",
            summary: "ok",
        });
        pipeline.push(Corrupt);
        let error = pipeline.run(&mut function).unwrap_err();
        assert!(matches!(error, PassError::InvalidAfter { pass, .. } if pass == "corrupt"));
        // Corruption undone; the recording pass made no IR change.
        assert_eq!(function, original);
    }

    #[test]
    fn compare_failure_rolls_back_semantic_change() {
        // A pass that changes the entry constant 0 -> 42 changes observable
        // behavior for the diamond inputs.
        struct ChangeConstant;
        impl Pass for ChangeConstant {
            fn name(&self) -> &'static str {
                "change-constant"
            }
            fn run(
                &self,
                function: &mut Function,
                _context: &mut PassContext,
            ) -> Result<bool, PassError> {
                function.blocks[0].instructions[0].opcode = Opcode::Const(42);
                Ok(true)
            }
        }
        let mut function = diamond();
        let original = function.clone();
        let mut pipeline = Pipeline::new();
        pipeline.compare_each = true;
        pipeline.push(ChangeConstant);
        let error = pipeline.run(&mut function).unwrap_err();
        assert!(
            matches!(error, PassError::NotEquivalent { pass, .. } if pass == "change-constant")
        );
        assert_eq!(function, original);
    }

    #[test]
    fn transactional_pass_path_runs_full_builtin_chain_and_reports() {
        use crate::rewrite::{
            Canonicalize, DeadCodeElimination, GlobalValueNumbering, SimplifyCfg,
        };
        let mut function = diamond();
        let original = function.clone();
        let mut pipeline = Pipeline::new();
        pipeline.compare_each = true;
        pipeline
            .push_tx(Canonicalize)
            .push_tx(GlobalValueNumbering)
            .push_tx(DeadCodeElimination::default())
            .push_tx(SimplifyCfg)
            .push_tx(Canonicalize);
        let reports = pipeline.run(&mut function).unwrap();
        let names: Vec<_> = reports.iter().map(|r| r.pass.clone()).collect();
        assert_eq!(
            names,
            vec![
                "canonicalize",
                "global-value-numbering",
                "dead-code-elimination",
                "simplify-cfg",
                "canonicalize"
            ]
        );
        let comparison =
            crate::compare::compare_functions(&original, &function, &ComparisonOptions::default());
        assert!(comparison.equivalent, "{:#?}", comparison.counterexample);
    }

    #[test]
    fn pipeline_transaction_registry_covers_index_participant_via_tx_pass() {
        // A TxPass registers a derived index and updates it together with IR;
        // a later validation failure rolls IR + index + records back together
        // through the pipeline checkpoint.
        #[derive(Clone, Debug, PartialEq, Eq)]
        struct CountIndex {
            instruction_count: usize,
        }
        impl DerivedIndex for CountIndex {
            fn name(&self) -> &str {
                "count-index"
            }
            fn checkpoint(&self) -> Box<dyn Any> {
                Box::new(self.clone())
            }
            fn restore(&mut self, checkpoint: &dyn Any) {
                *self = checkpoint.downcast_ref::<CountIndex>().unwrap().clone();
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
            fn as_any_mut(&mut self) -> &mut dyn Any {
                self
            }
        }

        struct IndexedCorrupt;
        impl TxPass for IndexedCorrupt {
            fn name(&self) -> &'static str {
                "indexed-corrupt"
            }
            fn run_tx(&self, tx: &mut RewriteTransaction<'_>) -> Result<bool, PassError> {
                let count = tx
                    .function()
                    .blocks
                    .iter()
                    .map(|b| b.instructions.len())
                    .sum();
                tx.register_index(CountIndex {
                    instruction_count: count,
                });
                tx.index_mut::<CountIndex>().unwrap().instruction_count = 12345;
                tx.record_here(self.name(), "indexed edit");
                // Corrupt the terminator to fail verification.
                tx.set_terminator(
                    BlockId(0),
                    crate::ir::Terminator::Branch {
                        condition: ValueId(9999),
                        then_block: BlockId(1),
                        else_block: BlockId(2),
                    },
                );
                Ok(true)
            }
        }

        let mut function = diamond();
        let original = function.clone();
        let mut pipeline = Pipeline::new();
        pipeline.push_tx(IndexedCorrupt);
        let error = pipeline.run(&mut function).unwrap_err();
        assert!(matches!(error, PassError::InvalidAfter { .. }));
        // IR rolled back to the pre-pass state.
        assert_eq!(function, original);
    }

    const BYPASS_IR: &str = r#"reflow 2
meta purpose=cfg-bypass

func main(%0:i64) -> i64 entry b0 {
  block b0 "entry":
    %1:i64 = const 1
    %2:i1 = eq %0, %1
    branch %2, b1, b2
  block b1 "then":
    jump b4
  block b2 "else":
    %3:i64 = const 2
    jump b3
  block b4 "bypass":
    jump b3
  block b3 "join":
    %4:i64 = phi [b4:%0, b2:%3]
    return %4
}
"#;

    const RICH_IR: &str = r#"reflow 2
meta purpose=rich-chain

func main(%0:i64) -> i64 entry b0 {
  block b0 "entry":
    %1:i64 = const 0
    %2:i64 = const 1
    %3:i64 = add %0, %1
    %4:i64 = mul %3, %2
    %5:i64 = add %4, %1
    %6:i1 = eq %5, %5
    branch %6, b1, b2
  block b1 "left":
    %7:i64 = const 10
    %8:i64 = const 20
    %9:i64 = add %7, %8
    %10:i64 = add %7, %8
    %11:i64 = div %9, %10
    print %11
    jump b3
  block b2 "right":
    %12:i64 = const 3
    %13:i64 = mul %0, %12
    jump b3
  block b3 "join":
    %14:i64 = phi [b1:%11, b2:%13]
    return %14
  block b4 "dead":
    %15:i64 = const 999
    %16:i64 = add %15, %15
    trap 7
}
"#;

    fn execute_returned(function: &Function, argument: i64) -> (Option<i64>, Vec<i64>) {
        let result = crate::execute::execute(
            function,
            &[argument],
            &crate::execute::ExecutionOptions::default(),
            &mut crate::execute::StandardHost::default(),
        )
        .unwrap();
        (result.returned, result.printed)
    }

    #[test]
    fn simplify_cfg_bypass_chain_journaled_repairs_phi_and_preserves_paths() {
        let mut function = parse_program(BYPASS_IR)
            .unwrap()
            .function("main")
            .unwrap()
            .clone();
        let original = function.clone();
        let mut pipeline = Pipeline::new();
        pipeline.push_tx(crate::rewrite::SimplifyCfg);
        let reports = pipeline.run(&mut function).unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].pass, "simplify-cfg");
        assert!(reports[0].changed);

        // Both empty bypass blocks (b1 and b4) are gone; only b0, b2, b3 remain.
        let ids: Vec<u32> = function.blocks.iter().map(|block| block.id.0).collect();
        assert_eq!(ids, vec![0, 2, 3]);
        assert!(function.block(BlockId(1)).is_none());
        assert!(function.block(BlockId(4)).is_none());

        // Entry branch is redirected straight to the join.
        let b0 = function.block(BlockId(0)).unwrap();
        match &b0.terminator {
            crate::ir::Terminator::Branch {
                then_block,
                else_block,
                ..
            } => {
                assert_eq!(*then_block, BlockId(3));
                assert_eq!(*else_block, BlockId(2));
            }
            other => panic!("expected branch, got {other:?}"),
        }

        // The join phi's predecessor edge is repaired from removed b4 to b0.
        let phi = &function.block(BlockId(3)).unwrap().phis[0];
        let predecessors: Vec<BlockId> = phi
            .incoming
            .iter()
            .map(|incoming| incoming.predecessor)
            .collect();
        assert_eq!(predecessors, vec![BlockId(0), BlockId(2)]);

        let validation = validate_function(&function, &VerificationOptions::default());
        assert!(validation.is_valid(), "{:#?}", validation.diagnostics);

        // Both runtime paths return the same values before and after.
        assert_eq!(
            execute_returned(&original, 1),
            execute_returned(&function, 1)
        );
        assert_eq!(
            execute_returned(&original, 5),
            execute_returned(&function, 5)
        );
        assert_eq!(execute_returned(&function, 1).0, Some(1));
        assert_eq!(execute_returned(&function, 5).0, Some(2));
    }

    #[test]
    fn full_transactional_chain_optimizes_rich_function_and_preserves_observables() {
        let program = parse_program(RICH_IR).unwrap();
        let original = program.function("main").unwrap().clone();
        let mut function = original.clone();

        let mut pipeline = Pipeline::new();
        pipeline.compare_each = true;
        pipeline
            .push_tx(crate::rewrite::Canonicalize)
            .push_tx(crate::rewrite::GlobalValueNumbering)
            .push_tx(crate::rewrite::DeadCodeElimination::default())
            .push_tx(crate::rewrite::SimplifyCfg)
            .push_tx(crate::rewrite::Canonicalize);
        let reports = pipeline.run(&mut function).unwrap();
        assert_eq!(
            reports
                .iter()
                .map(|report| report.pass.as_str())
                .collect::<Vec<_>>(),
            vec![
                "canonicalize",
                "global-value-numbering",
                "dead-code-elimination",
                "simplify-cfg",
                "canonicalize",
            ]
        );

        let before_instructions: usize = original
            .blocks
            .iter()
            .map(|block| block.instructions.len())
            .sum();
        let after_instructions: usize = function
            .blocks
            .iter()
            .map(|block| block.instructions.len())
            .sum();
        assert!(after_instructions < before_instructions);
        // Unreachable dead block removed; identity result %3 and GVN duplicate %10 gone.
        assert!(function.block(BlockId(4)).is_none());
        assert!(!function
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .any(|instruction| instruction.result == Some(ValueId(3))));
        assert!(!function
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .any(|instruction| instruction.result == Some(ValueId(10))));
        // The trapping division is retained and now reuses the GVN leader.
        assert!(function
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .any(|instruction| matches!(
                instruction.opcode,
                Opcode::Binary {
                    op: crate::ir::BinaryOp::Div,
                    ..
                }
            )));

        let comparison = compare_functions(&original, &function, &ComparisonOptions::default());
        assert!(comparison.equivalent, "{:#?}", comparison.counterexample);
        for argument in [1i64, 5, -3] {
            assert_eq!(
                execute_returned(&original, argument),
                execute_returned(&function, argument)
            );
        }
        assert_eq!(execute_returned(&function, 5), (Some(1), vec![1]));
    }

    #[test]
    fn engine_rewrite_drives_transactional_chain_end_to_end() {
        let program = parse_program(RICH_IR).unwrap();
        let report = crate::Engine::default().rewrite(&program).unwrap();
        assert_eq!(report.passes.len(), 1);
        assert_eq!(report.passes[0].0, "main");
        assert_eq!(report.passes[0].1.len(), 5);
        let rewritten = report.program.function("main").unwrap();
        assert!(rewritten.block(BlockId(4)).is_none());
        // GVN rewrote the duplicate division operand to its leader.
        assert!(report.text.contains("div %9, %9"));
        // The produced text round-trips and validates.
        let reparsed = parse_program(&report.text).unwrap();
        let validation = crate::verify::validate_program(&reparsed, &Default::default());
        assert!(validation.is_valid(), "{:#?}", validation.diagnostics);
    }
}
