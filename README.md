# Mata

Mata is a spaced-repetition app that reads and writes Anki collections. It has native SwiftUI
apps for iPhone and Mac, a self-hostable sync server, and an AnkiConnect endpoint for
Yomitan. Cards are ordered by a neural memory model ([`anki-rwkv`](https://github.com/JSchoreels/anki)'s
RWKV-Instant), which runs on the Mac's or iPhone's GPU.

Mata does not have its own format. A Mata collection is an Anki collection, and the two stay
interchangeable: it syncs with AnkiWeb, `anki-sync-server` or `mata-server`, and Anki desktop,
AnkiDroid and AnkiMobile can share it the whole time.

<p align="center">
  <img src="docs/screenshots/ios-today.png" width="24%" alt="Today: due counts across decks">
  <img src="docs/screenshots/ios-answer.png" width="24%" alt="A vocabulary card answered, with furigana and the example sentence">
  <img src="docs/screenshots/ios-answer-dark.png" width="24%" alt="The same card in dark mode">
  <img src="docs/screenshots/ios-browse.png" width="24%" alt="Browse, searching with Anki's search syntax">
</p>
<p align="center">
  <img src="docs/screenshots/macos-decks.png" width="60%" alt="The Mac app: deck sidebar and overview, scheduler running on Metal">
</p>

## What is here

- **iOS and macOS apps** (`apple/`). Native renderers for the note types people actually
  study (Kaishi 1.5k, Lapis, Basic, Cloze) draw furigana, pitch and frequency with SwiftUI
  instead of a web view. Any other note type renders its own Anki template in a sandboxed
  `WKWebView`. Undo, browse with Anki's search syntax, deck options and a home-screen
  heatmap widget are also included. The Mac app serves AnkiConnect on `127.0.0.1:8765`, so
  Yomitan can add cards straight into the collection.
- **`mata-server`**, a multi-user sync server. Anki desktop, AnkiDroid and AnkiMobile use
  it like any self-hosted sync server. It can also run a headless AnkiConnect, so a browser
  can mine into the collection while no app is open, and back each collection up to
  AnkiWeb on a schedule.
- **A shared Rust core** (`crates/`) behind all of the above: Schema v18 storage, the
  template renderer, the search parser, `.apkg`/`.colpkg`, Sync v11 + media sync, AnkiConnect
  v5/v6 and the scheduler. The apps reach it through one UniFFI bridge.

## Scheduling

Anki puts a card in front of you when its due date arrives. RWKV-Instant asks a different
question: which cards are you most likely to have forgotten right now? Mata replays each
card's review history through `anki-rwkv`'s small Instant-Only model (SM98) and puts the cards
with the lowest predicted recall first. Same-day repeats wait for other answers and wall
time first, as they do in the upstream fork.

Inference runs in Rust with the model's `f32` weights compiled in. A Metal compute kernel
scores the whole collection in one batch on Apple hardware, and a pure-Rust CPU backend does
the same work on the server and in CI. The GPU only computes the read-out. Recurrent state
always advances on the CPU path, so every device persists identical bytes.

Other Anki clients don't know about RWKV, so every answer also writes an FSRS-5 `due`/`ivl`
into the card. A collection synced to Anki desktop still shows a sensible calendar there.

## Staying an Anki collection

Compatibility is what all other decisions are measured against:

- **The Anki database stays untouched.** `collection.anki2` is plain Schema v18, with no extra
  tables or columns. RWKV states, undo checkpoints and sync cursors live in a sidecar,
  `mata_state.db`, next to it. Anki's `sanityCheck2` and AnkiWeb see nothing unusual.
- **The wire protocol is Anki's.** `/sync/*` and `/msync/*` speak Anki's Sync v11 and media sync.
  Mata's own server extensions (such as study days shared across devices) live under
  `/mata/v1/*`. Anki's servers answer those with 404, and the apps read that 404 as "this
  server doesn't have the feature".
- **AnkiConnect answers like the add-on.** Yomitan and other tools parse the response shapes,
  duplicate-detection rules and error strings, so those have to match too.

## How we build it

Mata promises compatibility, and a promise like that is cheap to make and hard to keep.
Most of the engineering here is about checking it continuously against the real thing,
rather than against our reading of the spec.

### Determinism first

The core crates never read the clock, the OS RNG or iteration order on their own: time,
randomness, storage and network transport are all injected. A static check
(`mata-sim --tidy`) bans `SystemTime::now`, `Instant::now`, `getrandom` and similar calls in
those crates. It also bans Apple or FFI types leaking into platform-neutral crates and any
write to the Anki schema that Anki wouldn't make.

That discipline is what makes the next part possible.

### Deterministic simulation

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

Every hour, `scripts/fuzz` runs each scenario on random 62-bit seeds. Each new failure
signature becomes a GitHub issue with its replay command.

### Differential testing against upstream

Where a reference implementation exists, Mata runs against it rather than against a
fixture. `scripts/fetch-oracles` installs the versions pinned in `oracles/pins.json`: Anki,
the AnkiConnect add-on, and the `anki-rwkv` model and test vectors. It is the only step that
touches the network. `mata-fuzz --differential` then feeds identical inputs to both sides
and compares results:

- collection operations, `.apkg` export and import in both directions, template rendering
  (cloze, furigana, conditionals), and search
- Sync v11 and media sync through upstream's own server and through `mata-server`
- AnkiConnect over HTTP against the real add-on, running inside offscreen Anki
- RWKV predictions: Metal against CPU, and both against upstream's SM98 vectors, within
  fixed floating-point tolerances

Differences we keep on purpose are written down in
[`crates/mata-fuzz/corpus/divergences.json`](crates/mata-fuzz/corpus/divergences.json), each
with a `why` (mostly Python `repr`s in upstream error strings that no client parses). An
entry that stops matching anything fails the run, so the list can't rot.

### One gate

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

### Style

We follow [TigerStyle](TIGER_STYLE.md), with safety ranked above performance and
performance above convenience. In practice:

- Lifecycles (sync sessions, card queues, undo checkpoints, GPU batches) are enums whose
  variants carry only what that phase owns, so a state that shouldn't exist can't be
  constructed.
- Every limit comes from the protocol, the hardware or the caller. Invalid input becomes a
  typed error rather than something silently clamped or truncated.
- SQLite, media files and Metal submissions run on dedicated worker threads behind bounded
  channels, never on async runtime threads.
- Comments explain *why*: a protocol quirk, an invariant, a safety argument.

### Who writes the code

Much of Mata is written by AI coding agents (Claude) working from
[`AGENTS.md`](AGENTS.md), which holds the crate boundaries, the rules above and the release
procedure. A human sets direction, reviews, and uses the apps every day. The gate is the
same for everyone: a change lands only when `scripts/check` is green, a new invariant comes
with its simulation and canary, and a performance claim comes with interleaved
before/after numbers in the change description.

Version control is [Jujutsu](https://jj-vcs.github.io/jj/). Changes are small and
described with the *why*, the commands run and the seeds tried. Work counts as done only
once it is on `main`. Verified app changes go straight to internal TestFlight, archived
from `main`'s tip.

## Layout

| Path | What it is |
| --- | --- |
| `crates/mata-core` | Schema v18 engine, `mata_state.db` sidecar, templates, search, `.apkg`/`.colpkg` |
| `crates/mata-scheduler` | RWKV-Instant (SM98), FSRS-5 shadow intervals, `ComputeBackend` trait, CPU backend |
| `crates/mata-metal` | Metal `ComputeBackend` (stub elsewhere) |
| `crates/mata-sync` | Sync v11 + media sync client and server, `/mata/v1` extensions |
| `crates/mata-ankiconnect` | AnkiConnect v5/v6 JSON-RPC server |
| `crates/mata-server` | The sync server binary |
| `crates/mata-ffi` | UniFFI bridge, built into `MataCoreFFI.xcframework` |
| `crates/mata-sim` | Deterministic simulation, canaries, `--tidy` |
| `crates/mata-fuzz` | Differential suites, corpus replay, recorded AnkiConnect answers |
| `apple/` | `MataUI` Swift package, `MataIOS`, `MataMac` ([README](apple/README.md)) |
| `e2e/` | Black-box end-to-end suite and its driver |
| `oracles/` | Pinned upstream versions the differential suites run against |

## Building

Tooling is pinned in `flake.nix`. Run commands inside `nix develop` (or let `direnv` load it).

```sh
nix develop
scripts/fetch-oracles      # once: upstream Anki, AnkiConnect and the anki-rwkv model (needs network)
scripts/check              # build and test what you touched
```

The RWKV model is compiled in from the oracle checkout, so `fetch-oracles` has to run before
anything that builds the scheduler. Building the apps uses Xcode outside the Nix shell; see
[`apple/README.md`](apple/README.md).

### Running the server

```sh
nix build .#mata-server    # or: cargo build --release -p mata-server
echo 'a password' | mata-server user add alice --data-dir /var/lib/mata
mata-server --bind 0.0.0.0:8080 --data-dir /var/lib/mata
```

Point Anki at it under *Preferences → Syncing → Self-hosted sync server*, and the Mata apps
in their sync settings. Accounts exist only once created with `user add`. Add
`--ankiconnect` (with `--ankiconnect-user` and optionally `--ankiconnect-api-key`) to serve a
headless AnkiConnect next to it. `nix build .#mata-server-image` builds the same binary as a
reproducible OCI image.

To back a user up to AnkiWeb, give the server that AnkiWeb account once (only its login
token is kept, never the password):

```sh
printf '%s\n%s\n' you@example.com 'ankiweb password' | mata-server backup set alice --data-dir /var/lib/mata
```

The running server then uploads the collection and mirrors media one way, daily by default
(`--backup-interval SECS`), and keeps dated local snapshots under `users/alice/backups`.
AnkiWeb only ever receives: media is never deleted there, and a snapshot that empties the
collection, loses reviews, or drops more than `--backup-max-shrink` percent (default 10) of
its notes or cards waits until someone approves it with `mata-server backup resolve`.
`mata-server --help` lists the rest.

## License

MIT or Apache-2.0, at your option.
