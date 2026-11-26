# TigerStyle

How Mata applies [TigerBeetle's TigerStyle](https://github.com/tigerbeetle/tigerbeetle/blob/main/docs/TIGER_STYLE.md) across Rust core crates, Metal GPU compute kernels, and Swift clients so bugs surface early in simulation and performance follows from the design. [AGENTS.md](AGENTS.md) wins where the two differ. Any departure from a rule must be justified in the `jj` commit description with why and what bounds it.

Priority order: **Safety > Performance > Developer Experience**.

## Safety

- **Assert invariants aggressively**: Check preconditions, postconditions, and state-machine invariants at every lifecycle transition. A broken internal invariant is a `panic!`, never corrupted state that flows onward.
- **Pair assertions across boundaries**: Verify a property when written and again when read back—e.g. SQLite Schema v18 rows encoded/decoded, Sync v11 chunks serialized/deserialized, RWKV recurrent states checkpointed/restored, and Metal buffers uploaded/read back.
- **Assert positive and negative space**: Check both what must hold and what must never happen (e.g. stale sync `usn`, out-of-range retrievability `!(0.0..=1.0).contains(&r)`, NaN/Inf in RWKV logits).
- **Split compound assertions**: Prefer separate `assert!` statements so a failure immediately names the exact condition that broke.
- **Three failure classes, never mixed**:
  1. *Internal invariant violation* -> `panic!` (`assert!`).
  2. *Invalid external input* (corrupt `.apkg`, malformed AnkiConnect JSON, bad sync peer payload, invalid weight header) -> typed error naming what failed. Never `assert!` on external input.
  3. *Local resource exhaustion* (queue full, memory/batch bound reached) -> typed error or explicit backpressure. Never hide any of the three behind silent truncation, clamping, or fallbacks.
- Use `assert!` by default; use `debug_assert!` only when a measurement proves the check is measurable on a hot path.

## Limits

- Every queue, buffer, batch, retry count, sync chunk size, template recursion depth, and loop has an explicit upper bound.
- Name bound constants for what they limit with the unit last (e.g. `SYNC_CHUNK_BYTES_MAX`, `TEMPLATE_DEPTH_MAX`, `TIMEOUT_MS_MAX`). Values come from the Anki protocol, hardware limits, or caller policy—never arbitrary magic numbers.
- Reaching a bound returns an error or applies backpressure; never silently drop data.
- Walk input-shaped trees (Anki templates, search ASTs, nested JSON) iteratively or with an explicit depth bound that returns a typed error.

## Memory & GPU Hot Paths

- Pre-size and reuse buffers on hot paths: zero per-review or per-card heap allocations inside the RWKV inference loop and Metal dispatch paths.
- On Apple platforms, allocate RWKV weights and recurrent state tensors in unified-memory shared Metal buffers (`MTLStorageModeShared`) to avoid redundant CPU/GPU copies.
- Separate control-plane setup (weight loading, shader pipeline compilation, SQLite schema migration) from data-plane hot paths (card scoring, review commits).
- Back every memory or allocation optimization with before/after measurements in the `jj` commit description.

## Control Flow

- Model every lifecycle as a single enum whose variants carry only the fields valid in that phase.
- Push `if`s up and `for`s down: branch once at the top level (e.g. `RWKV-Instant` vs. `RWKV-Curve`, Metal vs. CPU), then execute straight-line loops over batches.
- Handle every `Result`. Explicitly ignoring a `Result` requires a reason in the commit description.
- One owner per mutable state; mutate via dedicated owning workers/channels or explicit transactions. Keep `Drop` strictly to releasing owned resources—no hidden I/O or network work in `Drop`.
- Keep functions short enough to read in one screen (~70 lines); split longer functions when touching them.

## Determinism

The DST simulator (`mata-sim`) can only replay a seed identically if all code under test is strictly deterministic:

- Read wall-clock time, monotonic time, randomness, and IDs only through injected platform traits (`Clock`, `Rng`, `IdGenerator`)—never call `std::time::SystemTime::now()`, `std::time::Instant::now()`, `tokio::time`, `getrandom`, or `std::env` directly in core/sync/scheduler crates.
- Access SQLite, media blobs, and network I/O through traits so simulated stores and fault-injecting transports can stand in.
- Never let `HashMap`/`HashSet` iteration order reach persisted bytes, wire payloads, template output, or scheduling decisions: use `BTreeMap`, `BTreeSet`, or explicitly sorted `Vec`s.
- Keep errors deterministic: no pointer addresses, raw timestamps, or nondeterministic host details in error strings compared by tests.

## Dependencies

- Prefer `std`, then a workspace crate, then a small focused crate.
- Always set `default-features = false` and enable only the features actually used.
- Every newly added dependency must be justified in its `jj` commit description (why `std` or an existing crate is insufficient, transitive dependency count via `cargo tree`, and binary/build impact).
- Maintain a single version of each crate across the workspace; any duplicate in `cargo tree --duplicates` must be explained.

## Naming

- Use whole words; avoid abbreviations except established ones (`id`, `url`, `http`, `usn`, `ivl`, `revlog`, `rwkv`, `fsrs`, `gpu`).
- Put units and qualifiers last so related identifiers align: `interval_days`, `latency_ms_max`, `chunk_bytes_max`, `retrievability_target`.
- Name every protocol or bound constant; a bare numeric literal in logic is a constant waiting for a name.
