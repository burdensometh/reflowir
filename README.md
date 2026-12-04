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
```

The interpreter uses checked signed arithmetic, parallel phi assignment, a step budget, a bounded cell memory, and explicit host calls. Rewrite passes validate after each change and can differentially execute before/after functions. No network, native code generation, binary parsing, exploit surface, or host escape behavior is included.

## Provenance

Parsing records an `Origin` for every value definition (parameter, phi, instruction), every phi input, every terminator statement, and every terminator edge: the 1-based line and byte column of the token in the original input, including migrated v1 text. Formatting emits these origins as trailing `# prov ...` comments, and parsing prefers them over positions in the new text, so formatting, migrating, and rewriting never drift an existing provenance identity — a validation error always points back at the author's own input.

Rewrite passes keep the mapping honest when they change the graph: merging a value (canonicalize, GVN) absorbs the removed definition's origin into the survivor's `related` list, folding a branch absorbs the dead edge's origin into the surviving edge, bypassing an empty block absorbs its jump's origin into the retargeted edge, and deleting nodes (DCE, unreachable-block removal) names the removed sites in the pass's change record. Diagnostics render the primary source plus all related sources.

Provenance is author-side metadata, not program semantics: it travels as comments (never `meta` lines), and execution, value numbering, and the differential equivalence oracle ignore it entirely. A malformed `# prov` comment is ignored rather than treated as a parse error, so an annotation can never decide whether a program is valid.

