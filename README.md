# ReflowIR

ReflowIR is a small Rust compute engine for parsing, validating, rewriting, and interpreting an SSA intermediate representation. Its product contract is observable program behavior: return values, printed values, memory effects, traps, and host-call traces must survive a legal rewrite.

The production crate is split into seven responsibilities: `ir` owns stable block/value identities and formatting; `parse` reads v2 plus the label-based v1 format; `verify` enforces CFG, dominance, SSA, phi, type, and effect contracts; `analysis` computes control flow, dominance, loops, liveness, alias classes, and value numbers; `rewrite` provides checked pass transactions; `execute` interprets bounded integer programs with deterministic memory and traces; `compare` supplies an independent small-domain differential oracle. `service` joins those pieces for callers. The `reflowir` binary is a demonstration and operations harness, not the product boundary.

Common operations:

```text
cargo test --all-targets
cargo run -- check examples/diamond.rir
cargo run -- run examples/diamond.rir main 4
cargo run -- rewrite examples/diamond.rir
cargo run -- split-edge examples/critical-diamond.rir b0 b3 main
cargo run -- migrate examples/legacy-diamond.rir1
cargo run -- compare examples/diamond.rir examples/diamond.rir main
```

`rewrite` runs the checked pipeline (`canonicalize`, GVN, DCE, critical-edge splitting, `simplify-cfg`, `canonicalize`); every pass validates its result and, when proof mode is on, differentially executes before/after functions.

When a branch's two sides converge on one merge block, `reflowir::rewrite::split_critical_edge(function, from, to)` isolates exactly one CFG edge in a fresh relay block: the relay has only that edge in and out, every merge phi keeps the value of the original predecessor (only its predecessor label moves to the relay), existing block ids and diagnostic spans are untouched, and relay blocks carry a stable marker that `simplify-cfg` never collapses. The targeted `CriticalEdgeSplit`/`CriticalEdgeSplitter` passes expose the same operation inside a `Pipeline`; `CriticalEdgeSplitter` in all-critical mode is the pipeline stage used by `rewrite`.

The interpreter uses checked signed arithmetic, parallel phi assignment, a step budget, a bounded cell memory, and explicit host calls. Rewrite passes validate after each change and can differentially execute before/after functions. No network, native code generation, binary parsing, exploit surface, or host escape behavior is included.

