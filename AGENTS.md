# Mata

An Anki replacement built on a shared Rust core, a standalone Rust sync server, and native minimalistic SwiftUI apps for macOS and iOS. Full bidirectional Anki Sync v11 compatibility, AnkiConnect (Yomitan) API compatibility, and an `anki-rwkv` `RWKV-Instant` scheduler accelerated by native Apple Metal GPU compute shaders.

## Agent Environment

Read this before running anything; each item cost earlier sessions real time.

- The repo lives at `~/projects/oss/mata` (the `default` jj workspace). Start sessions there so this file loads.
- **The `default` checkout is not `main`.** Sessions start in `default`, but nobody updates its working copy (agents must not edit it), so it is often dozens of commits behind `main`. Before saying how the code works or whether something exists, check the gap with `jj log -r '@..main'` and read `main` rather than the files on disk: `jj file show -r main <path>`, or `scripts/new-workspace <topic>` for anything beyond a few files. Before saying a feature is missing, search what has landed: `jj log -r '::main & description(substring-i:"<keyword>")'`. Tell the user which revision your answer is based on.
- Earlier threads may be in nanocode (`nc sessions`) or Antigravity CLI (`~/.gemini/antigravity-cli/conversations/*.db`); search both.
- Run `nix develop -c …` from a workspace root only (from `apple/MataIOS` use `nix develop ../.. -c …`). Nix prints `warning: unknown setting 'eval-cores'` on every call: it is harmless, so ignore it.
- Inside the dev shell `sed` is GNU: use `sed -i 's/…/…/' file`, never `sed -i ''`. A failed `sed` in a `&&` chain once uploaded a TestFlight build with a stale number. Prefer the Edit tool, or `perl -pi`, which behaves the same everywhere.
- `python3` in the dev shell is Nix's. Outside it `/usr/bin/python3` works too, but under a Nix `DEVELOPER_DIR` it fails with `tool 'python3' not found`.
- Xcode tools (`xcodebuild`, `swift`, `xcrun simctl`, `xcresulttool`) must run against the host Xcode, not the Nix SDK. In the dev shell, `xcodebuild` and `swift` already wrap this; for everything else use `xcode-run <tool> …` (e.g. `xcode-run xcrun simctl list`). Outside the shell, use `env -i HOME=$HOME PATH=/usr/bin:/bin:/usr/sbin:/sbin DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer <tool> …`. A bare `xcrun` in the dev shell is Nix's and fails with `tool 'simctl' not found`.
- The tree is rustfmt-clean, and `scripts/check` fails on unformatted code (step `fmt`). Run `cargo fmt --all` before checking. If it touches files outside your change, someone landed unformatted code: put that reformat in its own `style:` commit.
- Pass change ids to jj, not commit ids, and quote `-T` templates. Write multi-line descriptions with `jj describe -m "$(cat <<'EOF' … EOF)"`.
- Long steps: `scripts/check --full` and archive/export each take longer than a 10-minute foreground tool call. Run them in the background with a timeout of at least 30 minutes and read `output/check/*.log`.

## Architecture & Crate Boundaries

- Keep domain, storage, protocol, and scheduling crates platform-agnostic:
  - `crates/mata-core` — Anki Schema v18 SQLite engine, Mata layer (`collection.mata`, `format/`: history, three-way merges, schema ops, search index, …; see [docs/design.md](docs/design.md#the-mata-collection-format)), `mata_state.db` sidecar, template renderer, search parser, `.apkg`/`.colpkg` codec.
  - `crates/mata-scheduler` — `anki-rwkv` `RWKV-Instant` on upstream's Small Instant-Only model (SM113, `f32` weights; `mata-ffi` compiles it in from the pinned oracle checkout) with pluggable `ComputeBackend` (Metal GPU on Apple targets, pure-Rust CPU fallback on server/CI). It is the only scheduler; FSRS-5 survives only to write the shadow `due`/`ivl` that Anki clients read after sync.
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
  - Every new invariant must ship with a seedable simulation check and a mutation/canary proving the simulator catches a violation. A change that adds an invariant without both is not landable. Unit and differential tests alone don't count.
- **Differential Fuzzing (`crates/mata-fuzz`)**:
  - **Anki Core & Sync**: Fuzz SQLite Schema v18 mutations, `sanityCheck2`, `.apkg`/`.colpkg` import/export, template rendering (`{{cloze:...}}`, `{{furigana:...}}`, conditionals), and Sync v11 + Media Sync chunks directly against upstream Anki (`ankitects/anki` / `anki-sync-server`).
  - **AnkiConnect**: Fuzz HTTP JSON-RPC requests (`version`, `deckNames`, `modelNames`, `modelFieldNames`, `canAddNotes`, `addNote`, `notesInfo`, `storeMediaFile`, `multi`, etc.) and Yomitan payloads against reference AnkiConnect behavior, asserting identical JSON shapes, duplicate-detection semantics, and error responses.
  - **RWKV Inference**: Differential-test Metal GPU compute shaders against the pure-Rust CPU backend and reference `JSchoreels/anki-rwkv` SM113 outputs for `RWKV-Instant` within strict floating-point tolerances.

## Environment, Nix & Checks

- **Nix (`flake.nix` + `flake.lock`)**: Pin all reproducible dev/build tooling in `flake.nix` (Rust toolchain + Apple cross targets, `jj`, `sccache`, `protobuf`, `sqlite`, `zstd`, `cargo-fuzz`, `cargo-bloat`, etc.). Run workspace commands inside `nix develop` (or via `direnv` + `use flake`). Apple Xcode / Metal / SwiftUI builds use the host macOS Xcode SDK alongside the Nix dev shell. Never rely on unpinned global system binaries.
- **Single check entrypoint (`scripts/check`)**:
  - Prints one `PASS`/`FAIL` line per check with elapsed time, ending in `GREEN` or `RED`; full logs go to `output/check/<name>.log`.
  - `scripts/check` — Incremental gate for touched crates and dependents: builds with Cargo `[profile.fast]`, runs `--tidy` static invariant checks (banning nondeterministic APIs, crate boundary leaks, and Schema v18 pollution), runs `mata-sim` pass jobs (`--seeds 8`) + mutation canaries, and runs Swift/Metal checks when Apple or shader files change. Supports `--plan`, `--seeds N`, and `--no-sim`.
  - `scripts/check --full` — Release gate: full workspace build (native + Apple targets), `nix flake check`, extended DST seed sweep (`--seeds 64`), all canaries, differential fuzz corpus replay, and Metal vs. CPU parity tests.
  - **Nightly CI (`.github/workflows/nightly.yml`)**: runs `scripts/check --full` (including the differential suites) and `e2e/run --all` on Linux every night (and on manual dispatch) on the self-hosted `mata-box` runner set (defined in box-infra; its `/cache` volume keeps sccache and the oracles installed for the current pins). Full E2E re-runs the release gate inside its own cases, so locally run targeted tiers or filters (`e2e/run --tier N`, `--filter`) and leave `--all` to the nightly.
  - **Continuous fuzzing (`.github/workflows/fuzz.yml`)**: every hour on `mata-box`, `scripts/fuzz --budget SECS --differential` runs every `mata-sim` scenario and the seeded differential suites (`diff/sync`: Mata's and upstream's clients through a tee that sends each request to both `mata-server` and upstream's sync server and compares the answers; `diff/answers`: answering cards in Mata and upstream from the same collection at the same instants) on random 62-bit seeds (`[profile.fuzz]`: release with overflow checks and debug assertions) and `scripts/fuzz-issues` files each new failure signature as a `fuzz` issue with its replay commands. Failing seeds keep the run green (they live in the issues); it goes red only when fuzzing or filing breaks (`scripts/fuzz` exits 1 for failing seeds, 3 when it could not fuzz). Run `scripts/fuzz` locally the same way; reproduce one seed with `mata-sim --scenario NAME --seeds S..S+1` (`mata-sim --list` names the scenarios and canaries) or `mata-fuzz --differential --suite diff/sync --seeds S..S+1`.
  - All checks and differential fuzz replays must run **100% offline**; acquiring upstream reference binaries or RWKV weight files is a separate setup step cached in `output/` or Nix.
  - **Upstream oracles**: `scripts/fetch-oracles` (the one networked step) installs the Anki and AnkiConnect versions and the `anki-rwkv` reference models + vectors pinned in `oracles/` into `output/oracles/` (`--full` requires that `anki-rwkv` commit; `MATA_RWKV_REFERENCE_DIR` may point at another checkout of it). `mata-fuzz --differential` (part of `--full`) drives them and Mata with identical inputs: collection ops, `.apkg` both ways, templates, search, Sync v11 + media through upstream's server and `mata-server`, and AnkiConnect over HTTP against the real add-on in offscreen Anki. A missing or stale install fails. Deliberate differences go in `crates/mata-fuzz/corpus/divergences.json` with a `why`; `mata-fuzz --record` refreshes the captured AnkiConnect answers that `--replay` checks offline.
- **Parallel `jj` workspaces & caching**: Use `sccache` (pinned in `flake.nix`) and per-workspace `target/` directories so parallel `jj workspace` checkouts never contend on Cargo locks. Never point `CARGO_TARGET_DIR` at another workspace's `target/`. A new workspace has an empty `output/`: `scripts/new-workspace` and `scripts/check` link the default workspace's `output/oracles`, and the `mata-ffi` build falls back to it on its own. Rebuild `output/ffi` in each workspace with `scripts/build-xcframework.sh` rather than copying another workspace's, which may be stale.
- **Reproducible benchmarks & budgets**: Track core budgets (Metal GPU vs. CPU 10k-card `RWKV-Instant` scoring latency, `revlog` replay throughput, `MataCoreFFI.xcframework` binary size, and build time) in `.agents/bench-baseline.yaml`. Back every performance change with interleaved before/after measurements recorded in the `jj` commit description.
- **Scratch harnesses & test data**: Put local test harnesses (e.g. standalone `output/hand-wiring` Cargo workspace), personal `.apkg` decks (e.g. Kaishi 1.5k, Lapis), RWKV weight files, and benchmark outputs in ignored `output/`. Never commit personal collections, credentials, or large binary weights.
- **Documentation**: Docs describe what exists right now and how to use it. Do not commit sprawl of status logs or stale planning docs; design history lives in `jj` commit descriptions.
- **README screenshots**: `README.md` shows the screens in `docs/screenshots/` (iOS Today, deck page, deck statistics, answered card in light and dark; macOS deck view and study). A change that visibly alters one of those screens retakes its screenshots in the same change, so the README never shows UI that no longer exists. Shoot them the same way as before: the synthetic demo `.apkg` (never a personal collection), iOS on the iPhone 18 Pro simulator at 09:41 scaled to 1282px tall, macOS from a UI-test launch. Keep the capture harness in the default workspace's `~/projects/oss/mata/output/readme-shots/` (other workspaces have an empty `output/`, so look there first rather than searching old sessions) and say in the commit description which shots were retaken and which were unchanged.

## Apple App Tests

`scripts/check` runs only the `MataUI`, `MataCoreFFI` and `MataCoreFFIClient` Swift package tests. It neither builds nor tests the apps. When `apple/**` or `crates/mata-ffi` changes, also run the touched app's tests (inside `nix develop`, after `scripts/build-xcframework.sh` if any Rust changed since the last build):

- iOS: `cd apple/MataIOS && xcodegen generate && xcodebuild -project MataIOS.xcodeproj -scheme Mata -destination 'platform=iOS Simulator,name=mata-<topic>' -derivedDataPath ../../output/ios-dd test`. Add `-only-testing:MataTests` or `-only-testing:MataUITests/<Class>/<test>` to narrow it.
- macOS: `cd apple/MataMac && xcodegen generate && xcodebuild -project Mata.xcodeproj -scheme Mata -destination 'platform=macOS' -derivedDataPath ../../output/mac-dd test`.
- Rust FFI: `cargo test -p mata-ffi`. `scripts/check` lints test code only under `--full`, so also run `cargo clippy -p <crate> --all-targets --profile fast -- -D warnings` on the crates you touched.

Rules:

- **Simulators are shared by concurrent agents.** Use your own: `xcode-run xcrun simctl clone 'iPhone 18 Pro' mata-<topic>`, then `xcode-run xcrun simctl delete mata-<topic>` at the end. Never `simctl shutdown all`, erase, or reboot a simulator you did not create.
- **macOS UI tests** take over the app and need an unlocked Mac the user is not using. If they fail with `Failed to activate application … Running Background` or the screen is locked, report them as *not run*. Do not debug them, and run `-only-testing:MataTests` instead.
- **UI-test flakes under load**: other agents often push the load average far past the core count. Before blaming your change for a timeout or `kAXErrorServerNotFound`, check `uptime` and rerun only the failing test.
- Build tests with signing on: `CODE_SIGNING_ALLOWED=NO` breaks the keychain tests.
- A user-visible feature needs a test through the real FFI client, not just `FakeMataCoreClient`. That test asserts what the screen shows afterwards, not only the stored data. Deck deletion once passed its tests while the deleted Default deck still showed in the list.
- Scratch Swift packages in `output/` copy `platforms:` from `apple/MataUI/Package.swift`. SwiftPM schemes are named `<Name>-Package`.

## Version Control (`jj` — Jujutsu)

- Use **Jujutsu (`jj`)** exclusively for version control. Never run mutating `git` commands (`git commit`, `git checkout`, `git rebase`, `git push`).
- **Never edit files in the `default` workspace.** Several agents run at once. Start every coding task with `scripts/new-workspace <topic>`, which creates `../mata-<topic>` on `main` with oracles linked, and work only there. Uncommitted changes you find in `default` or another workspace belong to another agent, so leave them alone. A `The working copy is stale` error after another workspace's operation is expected: run `jj workspace update-stale`.
- Keep changes small, atomic, and green on `scripts/check`:
  - Inspect state with `jj status`, `jj diff`, and `jj log`.
  - Describe every change clearly with `jj describe -m "type(scope): summary"` followed by *why*, commands run, and benchmark/seed results.
  - Start new work with `jj new`; combine fixups with `jj squash`.
  - Land with `jj git fetch`, `jj rebase -d main` (local `main`, which may be ahead of `main@origin` with other agents' landed work; never rebase onto `main@origin` then), re-run `scripts/check`, `jj bookmark set main -r @-`, then `jj git push -b main`. Other agents move `main` often, so fetch and rebase immediately before landing, not at the start. If `jj bookmark set` refuses to move `main` backwards or sideways, another agent landed first: rebase and retry, and never pass `--allow-backwards`.
- **Pushing is part of landing: never ask "should I push?".** Push `main` right after moving it, including finished commits that other agents already landed on local `main` below yours. Work counts as done only once `main@origin` contains it. Hold the push only when the user says so. A "don't push" from the user also pauses TestFlight uploads for that change.
- **SSH failures**: fetch and push use SSH through the 1Password agent. `agent refused operation`, `communication with agent failed`, or `Permission denied (publickey)` mean 1Password is locked or waiting for approval. Do not retry in a loop, and never work around it with extra remotes, HTTPS, or `git update-ref`. Finish everything else, ask the user once to unlock or approve, then retry. Until the push succeeds, report `jj log -r 'main@origin..main'` as unpushed. A failed push does not hold TestFlight uploads (see Releases).
- Never rewrite or force-push commits authored by another contributor/agent. On a conflict with another change, preserve theirs and replay yours cleanly on top.
- End every session with a clean working copy (`jj status` clean, no stray untracked artifacts outside `output/`).
- Work is done only once it is an ancestor of `main`. A described, green change left on a side branch is lost work: the next release built from `main` silently reverts it.
- Sweep for strays at the start and end of every session. `jj log -r 'mutable() ~ ::main ~ empty()'` lists non-empty changes outside `main`, and `jj workspace list` lists workspaces. For each stray, check with `jj diff --from <rev> --to main` whether `main` already has it, then land it (rebase onto `main`), or abandon it if it is superseded. Run `jj workspace forget <name>` on workspaces whose working copy is empty or superseded, and delete their directories. Never abandon or forget another agent's in-progress work: if a stray's owner or status is unclear, ask.

## Releases (TestFlight)

- **Ship app changes to TestFlight without asking.** Whenever a change affects the iOS or macOS app (Rust core, FFI, `apple/**`) and is verified (`scripts/check` green, that app's tests passing), do the following:
  1. Land the change on `main`.
  2. Run `scripts/bump-build ios|macos`. It takes one past the higher of `project.yml` and App Store Connect, because other agents may have uploaded numbers `main` lacks. Never hand-edit the number.
  3. Commit the bump as `build(ios|macos): bump build number to N for TestFlight`, land it, and **push it**.
  4. Archive, export, and upload with `asc publish testflight … --group Internal --wait`. The exact commands are in [apple/README.md](apple/README.md#testflight); macOS also needs `--version <MARKETING_VERSION> --build-number N`.
  5. Report the build numbers.

  Archive only from local `main`'s tip after landing, so every build contains every earlier one. Push first, but if the push fails on SSH (see SSH failures above: 1Password locked, or its approval prompt goes unanswered), still archive and upload from local `main`'s tip, then report the build numbers together with the unpushed `jj log -r 'main@origin..main'` and retry the push once the user unlocks. Only an explicit "don't push" from the user holds the upload.
- **Which app ships:** `apple/MataIOS/**` (widgets included) ships iOS, and `apple/MataMac/**` ships macOS. `apple/MataUI/**`, `apple/MataCoreFFI*/**`, `mata-ffi`, `mata-core`, and `mata-scheduler` ship both, unless the changed path is reached from only one app. Server-only changes (`mata-server`, the server half of `mata-sync`, `mata-sim`, `mata-fuzz`) ship no app. Run the two uploads in parallel.
- **Upload hygiene:** a visible UI change retakes its README screenshots *before* the upload (see README screenshots). If `asc publish --wait` doesn't exit after processing, check `asc builds list --app 6839800448 --platform IOS|MAC_OS --build-number N` instead of re-uploading, because a build number can never be uploaded twice.
- Uploads go to the internal group only. Adding external testers, submitting for beta or App Store review, or changing app metadata still needs explicit approval.
