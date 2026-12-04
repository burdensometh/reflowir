# ReflowIR

ReflowIR is a small Rust compute engine for parsing, validating, rewriting, and interpreting an SSA intermediate representation. Its product contract is observable program behavior: return values, printed values, memory effects, traps, and host-call traces must survive a legal rewrite.

The production crate is split into seven responsibilities: `ir` owns stable block/value identities and formatting; `parse` reads v2 plus the label-based v1 format; `verify` enforces CFG, dominance, SSA, phi, type, and effect contracts; `analysis` computes control flow, dominance, loops, liveness, alias classes, and value numbers; `rewrite` provides checked pass transactions; `execute` interprets bounded integer programs with deterministic memory and traces; `compare` supplies an independent small-domain differential oracle. `service` joins those pieces for callers. The `reflowir` binary is a demonstration and operations harness, not the product boundary.

Common operations:

```text
cargo test --all-targets
cargo run -- check examples/diamond.rir
cargo run -- run examples/diamond.rir main 4
cargo run -- rewrite examples/diamond.rir
cargo run -- migrate examples/legacy-diamond.rir1
cargo run -- compare examples/diamond.rir examples/diamond.rir main
cargo run -- run examples/integer-contracts.rir wrap_add 9223372036854775807
cargo run -- compare examples/contract-strict.rir examples/contract-wrap.rir
cargo run -- extract examples/integer-contracts.rir wrap_add > wrap-add.rir
```

## Per-function integer contracts

Every function carries its own integer arithmetic rule in its header:

```text
func wrap_add(%0:i64) -> i64 integer=wrap entry b0 { ... }
func strict_add(%0:i64) -> i64 integer=strict entry b0 { ... }
func legacy_add(%0:i64) -> i64 entry b0 { ... }   # attribute omitted
```

* `integer=strict` (the default, and the behavior of every older file and
  migrated v1 program) uses checked signed i64 arithmetic: overflow of
  `add`/`sub`/`mul` and of the `i64::MIN / -1` edge raises
  `ArithmeticOverflow`.
* `integer=wrap` uses wrapping two's-complement i64 arithmetic:
  `i64::MAX + 1 == i64::MIN`, `i64::MIN - 1 == i64::MAX`, and
  `i64::MIN / -1 == i64::MIN`.
* Division/remainder by zero (`DivisionByZero`) and shift amounts outside
  `0..=63` (`InvalidShift`) are independent of the rule and remain dedicated
  traps in both modes.

The rule is part of the `Function` model, is printed in the header, and is
recovered by parsing — so save/reopen and independent extraction
(`format_function`, the `extract` command, or cloning the Rust `Function`)
preserve it. A bare `func ...` document produced by `format_function` is also
accepted without the `reflow 2` header. Header spellings such as
`arith=wrapping`, `overflow=checked`, or `contract=wrap` are accepted as
aliases; the printer emits the canonical `integer=strict|wrap`.

All arithmetic evaluation and constant folding go through one shared
contract-aware core (`ir::arith`). The constant-folding pass folds with the
containing function's rule only and never shares folded constants across
functions, so a value folded under `wrap` cannot be reused by a `strict`
function in the same file (strict overflow expressions are left unfolded and
still trap). The rewrite pipeline's per-pass differential proof compares a
function with its own rule before and after each pass.

Differential reports carry both sides' contracts: `Comparison.contracts`
(`baseline`/`candidate` `IntegerRule`), `Comparison::contract_report`, and the
CLI `compare` output prints `contracts: baseline=... candidate=...` plus a
`contract-note` when the rules differ. The structural IR diff
(`diff_functions`/`diff_programs`) reports a `DifferenceKind::IntegerRule`
change with both descriptions. The legacy v1 emitter refuses programs that
contain a wrapping function because v1 cannot represent the rule.

The interpreter uses checked signed arithmetic by default (per function rule,
as above), parallel phi assignment, a step budget, a bounded cell memory, and
explicit host calls. Rewrite passes validate after each change and can
differentially execute before/after functions. No network, native code
generation, binary parsing, exploit surface, or host escape behavior is
included.

