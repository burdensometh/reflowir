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

## Rewrite transactions

The rewrite layer is built on one unified `rewrite::RewriteTransaction`. A transaction bundles the candidate `Function`, the `PassContext` change records/counters, and any number of `rewrite::DerivedIndex` side indexes (CFG views, numbering tables, future auxiliary indexes); all three commit or roll back together at a savepoint boundary. IR edits go through journaled mutators (`replace_opcode`, `set_terminator`, `rewrite_operands`, `retain_instructions`, ...) that record inverse actions, so a failed nested unit is undone LIFO without cloning the whole function per pass; change records truncate to the savepoint offset and indexes restore from checkpoints (or are unregistered if introduced inside the rolled-back unit).

`Pipeline::run` opens one borrowed transaction and wraps every registered pass in its own savepoint: the pass's candidate is checked (post-pass validation and optional differential comparison) before the savepoint commits, so an incomplete candidate is never observable, and a failing pass rolls back only its own edits while earlier committed passes and the deterministic registration-order `PassReport` list survive. Nested composition is available directly via `RewriteTransaction::checkpoint`/`rollback_to` and `RewriteTransaction::run_nested`.

Migration is incremental: the original `Pass` trait (`run(&mut Function, &mut PassContext)`) and `Pipeline::push` keep working; legacy steps use a full IR checkpoint at their boundary. New passes implement `rewrite::TxPass` (`run_tx(&mut RewriteTransaction)`) and register with `Pipeline::push_tx`, getting clone-free journaled rollback and coordinated indexes. The built-in canonicalization, GVN, DCE, CFG simplification, and local folding passes implement both interfaces; the engine's default pipeline uses the transaction-native path.

