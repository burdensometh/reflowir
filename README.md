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
cargo run -- slice examples/slice-loop.rir b2:print:0 --check
cargo run -- slice examples/slice-branches.rir b1:print:0 --sink return > slice.rir
```

`slice` generates a compact, independently executable SSA program anchored at one
`return` terminator or `print` instruction. The target is given as `b<id>:return`,
`b<id>:print[:<ordinal>]`, or `%<value>` (space-separated forms and dot spellings
also work). The slicer keeps the entry→target CFG core with every original branch
condition (including loop branches and their phi nodes), the full data dependency
cone, and every effectful/trapping instruction that may precede the target —
including value-affecting stores (with alias and loop-carried ordering) and traps
such as division by zero. Edges leaving the core are redirected to a single sink
block (`trap 7207` by default; `--sink return` emits a type-correct neutral
return), so inputs on which the original never reaches the target cannot produce a
fabricated target output. Unrelated pure computations and phis are dropped; the
artifact is re-validated with the SSA verifier before it is printed. The same
capability is available as `reflowir::analysis::slice_function` /
`slice_program` / `generate_slice` (and `reflowir::slice::*`), through
`Engine::slice`, and via the `Request::Slice` service protocol message.

The interpreter uses checked signed arithmetic, parallel phi assignment, a step budget, a bounded cell memory, and explicit host calls. Rewrite passes validate after each change and can differentially execute before/after functions. No network, native code generation, binary parsing, exploit surface, or host escape behavior is included.

