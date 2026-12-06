# How Mata is built

Mata promises compatibility, and a promise like that is cheap to make and hard to keep.
Most of the engineering here is about checking it continuously against the real thing,
rather than against our reading of the spec.

## Determinism first

The core crates never read the clock, the OS RNG or iteration order on their own: time,
randomness, storage and network transport are all injected. A static check
(`mata-sim --tidy`) bans `SystemTime::now`, `Instant::now`, `getrandom` and similar calls in
those crates. It also bans Apple or FFI types leaking into platform-neutral crates and any
write to the Anki schema that Anki wouldn't make.

That discipline is what makes the next part possible.

## Deterministic simulation

`crates/mata-sim` runs whole scenarios from a seed. For example, several devices review,
undo and sync against one server through a transport that drops, duplicates and replays
requests and restarts the server mid-session. Another backs a server up to AnkiWeb over a
flaky link while its collection keeps changing. Every seed has to converge to
identical state, and any failure replays exactly:

```sh
mata-sim --list                                  # scenarios and canaries
mata-sim --scenario multi_device_sync --seeds 1234..1235
```

A test that can't fail proves nothing, so every invariant ships with a **canary**: a
deliberately broken variant of the code (a swallowed sync chunk, a USN that goes
backwards, an off-by-one in repeat spacing, a backup that skips its guard) that the
simulator has to catch. If a refactor quietly blinds a check, its canary goes red.

The Mata layer (`/mata/v1/layer`) has three scenarios. `layer_sync` runs devices that
edit, rename and move fields and type them against the in-memory server;
`layer_sync_http` runs the same against the real `mata-server` HTTP stack in-process
(router, account file, user workers, restarts as process restarts; no sockets).
`layer_hostile_http` adds an attacker that replays a device's next layer request mutated
(malformed or oversized bodies, unknown tables, rows of the wrong width, a stranger's host
key, duplicated or reordered ops, stale or future cursors, ops on a stale schema or that do
not advance it) and asserts the typed 4xx, or the declined ops, each one calls for, with
the server's schema untouched and every device still converging. Their lossy link also
delivers requests twice, which skips Anki sync chunks; the check after each sync must repair
that, and the `layer_unrepaired_chunks_detected` canary, duplicating every chunk with the
check off, proves the convergence check sees it.

`study_session` drives the apps' study session through `mata-ffi`'s exported API (the
calls MataMac and MataIOS make) over a real collection with the CPU model: random deck
trees and limits, answers, undo, burying, suspending, pausing decks, time-zone changes and
clock jumps of seconds to weeks. After every step the queue, the counts the session, the
overview and the deck list show, and the session's "done" must all agree with the raw
collection; undo must restore the card, and the queue to the last recall score; and the
whole run must replay bit-identically. The `simulation` feature of `mata-ffi` (never
compiled into the apps) adds only the seeded constructor and read-only views it needs.

Every hour, `scripts/fuzz --differential` runs each scenario, and the seeded differential
suites below, on random 62-bit seeds. Each new failure signature becomes a GitHub issue
with its replay command.

## Differential testing against upstream

Where a reference implementation exists, Mata runs against it rather than against a
fixture. `scripts/fetch-oracles` installs the versions pinned in `oracles/pins.json`: Anki,
the AnkiConnect add-on, and the `anki-rwkv` model and test vectors. It is the only step that
touches the network. `mata-fuzz --differential` then feeds identical inputs to both sides
and compares results:

- collection operations, `.apkg` export and import in both directions, template rendering
  (cloze, furigana, conditionals), and search
- Sync v11 and media sync against upstream's own server and `mata-server` in lockstep: a
  tee sends every request from Mata's client and upstream's client to both servers and
  compares the answers, some seeds inject mutated or replayed requests that only the
  servers see, and the clients must converge. Mata's devices also run the layer exchange
  as the apps do (on `FullSyncRequired`, then after every sync); those requests go to
  `mata-server` only, which must answer them (and no mutation of them with a 5xx), and the
  layer must end alike on every Mata device and `mata-server`. In *schema seeds* two Mata
  devices also add, move, rename and remove fields, which `mata-server` replays and
  upstream's server never sees: from the first such change the servers' answers are
  expected to differ (a `divergences.json` entry), and what is checked is convergence of
  every Mata device, a fresh download from `mata-server` and upstream's client after its
  full sync. It takes arbitrary seeds
  (`mata-fuzz --differential --suite diff/sync --seeds A..B`)
- answering cards: Mata's review path against upstream's v3 `answer_card` from the same
  collection file at the same instants (upstream's clock frozen by libfaketime, its
  interval fuzz off), in FSRS and SM-2 modes with random learning and relearning steps.
  Card state, learning steps, lapses, ease and the revlog row must match. Only the review
  interval itself and what FSRS derives from it differ by design (`divergences.json`).
  It takes arbitrary seeds (`mata-fuzz --differential --suite diff/answers --seeds A..B`)
- AnkiConnect over HTTP against the real add-on, running inside offscreen Anki
- RWKV predictions: Metal against CPU, and both against upstream's SM113 vectors, within
  fixed floating-point tolerances

Differences we keep on purpose are written down in
[`crates/mata-fuzz/corpus/divergences.json`](../crates/mata-fuzz/corpus/divergences.json), each
with a `why` (mostly Python `repr`s in upstream error strings that no client parses). An
entry that stops matching anything fails the run, so the list can't rot.

## One gate

`scripts/check` is the single entrypoint. It prints one `PASS`/`FAIL` line per step and ends
in `GREEN` or `RED`. Full logs go to `output/check/`.

```sh
scripts/check          # touched crates and dependents, tidy, 8 seeds per scenario, canaries,
                       # Metal parity and Swift tests when shaders or Apple code changed
scripts/check --full   # release gate: whole workspace, clippy, 64 seeds, fuzz corpus replay,
                       # differential suites, Metal parity, nix flake check
scripts/check --plan   # show what would run
```

All checks run offline. The end-to-end suite (`e2e/run`) drives the real binaries over HTTP
and the CLI, as a client would. It covers single features, boundary and negative cases,
pairs of features, and multi-feature workloads. The nightly CI job runs `--full` plus every
E2E tier on a self-hosted Linux runner.

## Style

We follow [TigerStyle](../TIGER_STYLE.md), with safety ranked above performance and
performance above convenience. In practice:

- Lifecycles (sync sessions, card queues, undo checkpoints, GPU batches) are enums whose
  variants carry only what that phase owns, so a state that shouldn't exist can't be
  constructed.
- Every limit comes from the protocol, the hardware or the caller. Invalid input becomes a
  typed error rather than something silently clamped or truncated.
- SQLite, media files and Metal submissions run on dedicated worker threads behind bounded
  channels, never on async runtime threads.
- Comments explain *why*: a protocol quirk, an invariant, a safety argument.

## Who writes the code

Much of Mata is written by AI coding agents (Claude) working from
[`AGENTS.md`](../AGENTS.md), which holds the crate boundaries, the rules above and the release
procedure. A human sets direction, reviews, and uses the apps every day. The gate is the
same for everyone: a change lands only when `scripts/check` is green, a new invariant comes
with its simulation and canary, and a performance claim comes with interleaved
before/after numbers in the change description.

Version control is [Jujutsu](https://jj-vcs.github.io/jj/). Changes are small and
described with the *why*, the commands run and the seeds tried. Work counts as done only
once it is on `main`. Verified app changes go straight to internal TestFlight, archived
from `main`'s tip.
