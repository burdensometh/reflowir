# ReflowIR

ReflowIR is a small Rust compute engine for parsing, validating, rewriting, and interpreting an SSA intermediate representation. Its product contract is observable program behavior: return values, printed values, memory effects, traps, and host-call traces must survive a legal rewrite.

The production crate is split into seven responsibilities: `ir` owns stable block/value identities and formatting; `parse` reads v2 plus the label-based v1 format; `verify` enforces CFG, dominance, SSA, phi, type, and effect contracts; `analysis` computes control flow, dominance, loops, liveness, alias classes, value numbers, and load availability; `rewrite` provides checked pass transactions; `execute` interprets bounded integer programs with deterministic memory and traces; `compare` supplies an independent small-domain differential oracle. `service` joins those pieces for callers. The `reflowir` binary is a demonstration and operations harness, not the product boundary.

## Redundant load elimination

`rewrite::RedundantLoadElimination` merges duplicate non-volatile loads of the same memory cell. The legality rules live in `analysis::AvailableLoads`, a forward must-analysis keyed by `LoadLocation`:

- A load result stays reusable until a write or a call whose declared effect may write can touch the same cell. A call with a read-only effect leaves results intact; a write to an address proven disjoint does not clear a result, so one disjoint store cannot wipe out every reusable value.
- Volatile loads and volatile stores are ordering points. A volatile load is never merged and never seeds a reusable result, so its observational order is preserved. An uninitialized or out-of-bounds read keeps its position: a load that already trapped at the cell would have stopped execution before the redundant read was reached.
- At a merge, only results available on *every* reachable incoming edge with the same SSA value survive the intersection. The surviving value's definition dominates the merge, so the operand rewrite is unconditionally legal; edges that disagree produce no reuse rather than a fabricated value.
- Reuse is applied only to a dominating definition, and the pass runs inside the checked pipeline, so each rewrite is validated and differentially executed.

`examples/loads.rir` exercises each rule, and `tests/loads.rs` checks that a rewrite strictly reduces both static and executed plain loads while the differential oracle still agrees on return values, printed output, and memory.

Common operations:

```text
cargo test --all-targets
cargo run -- check examples/diamond.rir
cargo run -- run examples/diamond.rir main 4
cargo run -- rewrite examples/diamond.rir
cargo run -- rewrite examples/loads.rir
cargo run -- migrate examples/legacy-diamond.rir1
cargo run -- compare examples/diamond.rir examples/diamond.rir main
```

The interpreter uses checked signed arithmetic, parallel phi assignment, a step budget, a bounded cell memory, and explicit host calls. Traces separate plain loads from observable effects: `Trace::observable` covers stores, prints, calls, termination, and volatile loads, while `Trace::all_effects` also counts plain loads for diagnostics. Rewrite passes validate after each change and can differentially execute before/after functions. No network, native code generation, binary parsing, exploit surface, or host escape behavior is included.

