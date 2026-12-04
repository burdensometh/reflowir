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

## Durable multi-step resume

`service::resume` (`reflowir::ResumableJob`) runs the ordered five-step plan
(canonicalize → GVN → DCE → simplify-cfg → canonicalize) over one function
with a checksummed, append-only journal.  A step is a resume point only after
all three gates succeed and its `StepConfirmed` frame is fsynced: the pass
transforms the function, `verify` accepts the result, and the differential
oracle finds no observable behavior difference.  A transform that finished but
never completed behavior comparison is never persisted as a resumable state;
a failed gate rolls the function back to the step input and writes nothing.

The journal is a framed log (`RFRJ` magic, version/kind/sequence, length,
payload, CRC-32).  On open it is scanned from the manifest:

* an incomplete frame at EOF is a torn tail from a process killed mid-append;
  it is truncated to the end of the last fully valid frame and the run resumes
  from the last confirmed step (the report names the rolled-back step when the
  torn header already identifies it);
* a complete frame with a bad checksum/sequence or an undecodable confirmed
  payload is damage to committed history: opening returns
  `ResumeError::CorruptConfirmedStep` (or another corruption variant) and the
  journal is never modified;
* the manifest records the job id, function name, canonical original text, the
  exact ordered `StepSpec` plan, and the canonical verification/comparison
  contracts.  Reopening with a changed original function, step order/plan, or
  verification/comparison contract fails with `ResumeError::IdentityMismatch`
  before any recovery write.

`run_step(index)` is idempotent: an already-confirmed index returns the
journaled `PassReport`, comparison evidence and canonical text with
`replayed = true`; the pass is not executed and no frame is appended, so a
lost receipt retry retrieves the original report and the canonical text is
byte-for-byte unchanged.

Operations harness commands:

```text
cargo run -- resume <journal.rfrj> <source.rir> [function] [--plan=a,b,...]
cargo run -- resume <journal.rfrj>            # restart: adopt the recorded contract
cargo run -- journal-inspect <journal.rfrj>   # frames, manifest identity, tail classification
```

The `Session` protocol exposes the same facility as
`Request::ResumeRewrite { journal, source, loaded, function, steps, verification, comparison }`
with `Response::ResumeJob(ResumeRun)`.  The guarantee matrix is exercised by
`tests/resume.rs` (restart replay, mid-run continuation, lost-receipt
idempotency with invocation counting, tail truncation at several offsets,
confirmed-record corruption with byte-level untouched assertions, every
identity mismatch, service-session restart/recovery, and real CLI process
invocations).

The interpreter uses checked signed arithmetic, parallel phi assignment, a step budget, a bounded cell memory, and explicit host calls. Rewrite passes validate after each change and can differentially execute before/after functions. No network, native code generation, binary parsing, exploit surface, or host escape behavior is included.

