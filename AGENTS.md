# Mata

An Anki replacement built on a shared Rust core, a standalone Rust sync server, and native minimalistic SwiftUI apps for macOS and iOS. Full bidirectional Anki Sync v11 compatibility, AnkiConnect (Yomitan) API compatibility, and an `anki-rwkv` `RWKV-Instant` scheduler accelerated by native Apple Metal GPU compute shaders.

## Architecture & Crate Boundaries

- Keep domain, storage, protocol, and scheduling crates platform-agnostic:
  - `crates/mata-core` — Anki Schema v18 SQLite engine, Mata layer (`collection.mata`, `format/`: history, three-way merges, schema ops, search index, …; see [docs/design.md](docs/design.md#the-mata-collection-format)), `mata_state.db` sidecar, template renderer, search parser, `.apkg`/`.colpkg` codec.
  - `crates/mata-scheduler` — `anki-rwkv` `RWKV-Instant` on upstream's Small Instant-Only model (SM98, `f32` weights; `mata-ffi` compiles it in from the pinned oracle checkout) with pluggable `ComputeBackend` (Metal GPU on Apple targets, pure-Rust CPU fallback on server/CI). It is the only scheduler; FSRS-5 survives only to write the shadow `due`/`ivl` that Anki clients read after sync.
  - `crates/mata-sync` — Anki Sync v11 (`/sync/*`) and Media Sync (`/msync/*`) client and server protocol codecs and state machines, plus Mata-server-only extensions under `/mata/v1/*` (study days, backup status/decisions) that Anki servers answer 404, and one-way backup (`backup`: guarded snapshot upload, upload-only media mirror).
  - `crates/mata-ankiconnect` — AnkiConnect v5/v6 HTTP JSON-RPC server (`127.0.0.1:8765`, CORS-ready for Yomitan and browser extensions).
  - `crates/mata-server` — Standalone multi-user Rust sync server (+ optional headless AnkiConnect daemon, scheduled AnkiWeb backups with local snapshots; `mata-server --help`).
  - `crates/mata-ffi` — UniFFI bridge producing `MataCoreFFI.xcframework` for macOS and iOS.
  - `crates/mata-sim` — Deterministic Simulation Testing (DST) harness.
  - `crates/mata-fuzz` — Differential fuzzing harnesses against upstream Anki, AnkiConnect, and `anki-rwkv`.
  - `apple/` — Shared `MataUI` Swift Package (native SwiftUI renderers for Kaishi 1.5k, Lapis, Basic, Cloze + sandboxed `WKWebView` Anki fallback), `MataMac`, and `MataIOS`.
- Never leak `mata-ffi`, Metal, or Apple UI types into core/protocol crates.
- Never pollute Anki's SQLite schema (Schema v18) with Mata-only tables or columns. Synced Mata data lives in the Mata layer (`collection.mata`, tables created as `mata.<name>`, one `format::Component` each); RWKV recurrent states and device-local metadata live in `mata_state.db`. That keeps `sanityCheck2` and AnkiWeb sync bit-compatible.

## Code & TigerStyle

- [TIGER_STYLE.md](TIGER_STYLE.md) defines how we apply TigerStyle (Safety > Performance > Developer Experience); this file wins where they differ.
- Keep code simple and changes small. Preserve unrelated work and public APIs.
- Make invalid states unrepresentable: model lifecycles (sync sessions, card queues, review undo checkpoints, GPU command batches) as enums whose variants carry only what that phase owns.
- No magic constants or arbitrary caps: every bound comes from the Anki protocol, hardware limits, or caller policy. Surface invalid states as typed errors; never hide them with silent truncation, clamping, or fallbacks.
- Keep blocking I/O (SQLite, filesystem media, Metal command submission) on dedicated owning workers behind bounded channels—never block async runtime worker threads, and avoid shared `Mutex`/`RwLock` contention across hot paths.
- Keep comments focused strictly on *why* (protocol quirks, invariants, safety proofs), never narrating *what* the code does.

## Deterministic Simulation Testing (DST) & Differential Fuzzing

Correctness is verified primarily through seeded simulation and differential testing against upstream reference implementations:

- **DST (`crates/mata-sim`)**:
  - All core crates (`mata-core`, `mata-scheduler`, `mata-sync`, `mata-ankiconnect`) must be deterministic under injected `Clock`, `Rng`, storage, and network transport traits—no direct `SystemTime::now()`, `Instant::now()`, `getrandom`, or nondeterministic hash iteration (`HashMap` iteration order must never affect persisted bytes, wire payloads, or scheduling decisions).
  - Simulate multi-device topologies (MataMac + MataIOS + official Anki client + `mata-server`) with fault injection: packet drops, reordering, mid-sync disconnects, clock skew, partial writes, crash/restart, and LIFO undo interleaved with sync.
  - Every new invariant must ship with a seedable simulation check and a mutation/canary proving the simulator catches a violation.
- **Differential Fuzzing (`crates/mata-fuzz`)**:
  - **Anki Core & Sync**: Fuzz SQLite Schema v18 mutations, `sanityCheck2`, `.apkg`/`.colpkg` import/export, template rendering (`{{cloze:...}}`, `{{furigana:...}}`, conditionals), and Sync v11 + Media Sync chunks directly against upstream Anki (`ankitects/anki` / `anki-sync-server`).
  - **AnkiConnect**: Fuzz HTTP JSON-RPC requests (`version`, `deckNames`, `modelNames`, `modelFieldNames`, `canAddNotes`, `addNote`, `notesInfo`, `storeMediaFile`, `multi`, etc.) and Yomitan payloads against reference AnkiConnect behavior, asserting identical JSON shapes, duplicate-detection semantics, and error responses.
  - **RWKV Inference**: Differential-test Metal GPU compute shaders against the pure-Rust CPU backend and reference `JSchoreels/anki-rwkv` SM98 outputs for `RWKV-Instant` within strict floating-point tolerances.

## Environment, Nix & Checks

- **Nix (`flake.nix` + `flake.lock`)**: Pin all reproducible dev/build tooling in `flake.nix` (Rust toolchain + Apple cross targets, `jj`, `sccache`, `protobuf`, `sqlite`, `zstd`, `cargo-fuzz`, `cargo-bloat`, etc.). Run workspace commands inside `nix develop` (or via `direnv` + `use flake`). Apple Xcode / Metal / SwiftUI builds use the host macOS Xcode SDK alongside the Nix dev shell. Never rely on unpinned global system binaries.
- **Single check entrypoint (`scripts/check`)**:
  - Prints one `PASS`/`FAIL` line per check with elapsed time, ending in `GREEN` or `RED`; full logs go to `output/check/<name>.log`.
  - `scripts/check` — Incremental gate for touched crates and dependents: builds with Cargo `[profile.fast]`, runs `--tidy` static invariant checks (banning nondeterministic APIs, crate boundary leaks, and Schema v18 pollution), runs `mata-sim` pass jobs (`--seeds 8`) + mutation canaries, and runs Swift/Metal checks when Apple or shader files change. Supports `--plan`, `--seeds N`, and `--no-sim`.
  - `scripts/check --full` — Release gate: full workspace build (native + Apple targets), `nix flake check`, extended DST seed sweep (`--seeds 64`), all canaries, differential fuzz corpus replay, and Metal vs. CPU parity tests.
  - **Nightly CI (`.github/workflows/nightly.yml`)**: runs `scripts/check --full` (including the differential suites) and `e2e/run --all` on Linux every night (and on manual dispatch) on the self-hosted `mata-box` runner set (defined in box-infra; its `/cache` volume keeps sccache and the oracles installed for the current pins). Full E2E re-runs the release gate inside its own cases, so locally run targeted tiers or filters (`e2e/run --tier N`, `--filter`) and leave `--all` to the nightly.
  - **Continuous fuzzing (`.github/workflows/fuzz.yml`)**: every hour on `mata-box`, `scripts/fuzz --budget SECS --differential` runs every `mata-sim` scenario and the seeded differential suites (`diff/sync`: Mata's and upstream's clients through a tee that sends each request to both `mata-server` and upstream's sync server and compares the answers) on random 62-bit seeds (`[profile.fuzz]`: release with overflow checks and debug assertions) and `scripts/fuzz-issues` files each new failure signature as a `fuzz` issue with its replay commands. Failing seeds keep the run green (they live in the issues); it goes red only when fuzzing or filing breaks (`scripts/fuzz` exits 1 for failing seeds, 3 when it could not fuzz). Run `scripts/fuzz` locally the same way; reproduce one seed with `mata-sim --scenario NAME --seeds S..S+1` (`mata-sim --list` names the scenarios and canaries) or `mata-fuzz --differential --suite diff/sync --seeds S..S+1`.
  - All checks and differential fuzz replays must run **100% offline**; acquiring upstream reference binaries or RWKV weight files is a separate setup step cached in `output/` or Nix.
  - **Upstream oracles**: `scripts/fetch-oracles` (the one networked step) installs the Anki and AnkiConnect versions and the `anki-rwkv` reference models + vectors pinned in `oracles/` into `output/oracles/` (`--full` requires that `anki-rwkv` commit; `MATA_RWKV_REFERENCE_DIR` may point at another checkout of it). `mata-fuzz --differential` (part of `--full`) drives them and Mata with identical inputs: collection ops, `.apkg` both ways, templates, search, Sync v11 + media through upstream's server and `mata-server`, and AnkiConnect over HTTP against the real add-on in offscreen Anki. A missing or stale install fails. Deliberate differences go in `crates/mata-fuzz/corpus/divergences.json` with a `why`; `mata-fuzz --record` refreshes the captured AnkiConnect answers that `--replay` checks offline.
- **Parallel `jj` workspaces & caching**: Use `sccache` (pinned in `flake.nix`) and per-workspace `target/` directories so parallel `jj workspace` checkouts never contend on Cargo locks.
- **Reproducible benchmarks & budgets**: Track core budgets (Metal GPU vs. CPU 10k-card `RWKV-Instant` scoring latency, `revlog` replay throughput, `MataCoreFFI.xcframework` binary size, and build time) in `.agents/bench-baseline.yaml`. Back every performance change with interleaved before/after measurements recorded in the `jj` commit description.
- **Scratch harnesses & test data**: Put local test harnesses (e.g. standalone `output/hand-wiring` Cargo workspace), personal `.apkg` decks (e.g. Kaishi 1.5k, Lapis), RWKV weight files, and benchmark outputs in ignored `output/`. Never commit personal collections, credentials, or large binary weights.
- **Documentation**: Docs describe what exists right now and how to use it. Do not commit sprawl of status logs or stale planning docs; design history lives in `jj` commit descriptions.
- **README screenshots**: `README.md` shows the screens in `docs/screenshots/` (iOS Today, deck page, answered card in light and dark; macOS deck view and study). A change that visibly alters one of those screens retakes its screenshots in the same change, so the README never shows UI that no longer exists. Shoot them the same way as before: the synthetic demo `.apkg` (never a personal collection), iOS on the iPhone 18 Pro simulator at 09:41 scaled to 1282px tall, macOS from a UI-test launch. Keep the capture harness in `output/readme-shots/` and say in the commit description which shots were retaken and which were unchanged.

## Version Control (`jj` — Jujutsu)

- Use **Jujutsu (`jj`)** exclusively for version control. Never run mutating `git` commands (`git commit`, `git checkout`, `git rebase`, `git push`).
- Keep changes small, atomic, and green on `scripts/check`:
  - Inspect state with `jj status`, `jj diff`, and `jj log`.
  - Describe every change clearly with `jj describe -m "type(scope): summary"` followed by *why*, commands run, and benchmark/seed results.
  - Start new work with `jj new`; combine fixups with `jj squash`.
  - Sync with upstream using `jj git fetch`, `jj rebase -d main@origin`, re-run `scripts/check`, advance bookmark `jj bookmark set main -r @-`, and push with `jj git push`.
- Never rewrite or force-push commits authored by another contributor/agent. On a conflict with another change, preserve theirs and replay yours cleanly on top.
- End every session with a clean working copy (`jj status` clean, no stray untracked artifacts outside `output/`).
- Work is done only once it is an ancestor of `main`. A described, green change left on a side branch is lost work: the next release built from `main` silently reverts it.
- Sweep for strays at the start and end of every session. `jj log -r 'mutable() ~ ::main ~ empty()'` lists non-empty changes outside `main`, and `jj workspace list` lists workspaces. For each stray, check with `jj diff --from <rev> --to main` whether `main` already has it, then land it (rebase onto `main`), or abandon it if it is superseded. Run `jj workspace forget <name>` on workspaces whose working copy is empty or superseded, and delete their directories. Never abandon or forget another agent's in-progress work: if a stray's owner or status is unclear, ask.

## Releases (TestFlight)

- **Ship app changes to TestFlight without asking.** Whenever a change affects the iOS or macOS app (Rust core, FFI, `apple/**`) and is verified (`scripts/check` green, that app's tests passing), land the change on `main`, bump `CURRENT_PROJECT_VERSION` in `apple/MataIOS/project.yml` and/or `apple/MataMac/project.yml`, archive, export, and upload with `asc publish testflight … --group Internal --wait` — see [apple/README.md](apple/README.md#testflight) for the exact commands. Commit the bump as `build(ios|macos): bump build number to N for TestFlight` and report the build numbers when done. Archive only from `main`'s tip, so every build contains every earlier one.
- Uploads go to the internal group only. Adding external testers, submitting for beta or App Store review, or changing app metadata still needs explicit approval.
