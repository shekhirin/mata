# Design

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
| `apple/` | `MataUI` Swift package, `MataIOS`, `MataMac` ([README](../apple/README.md)) |
| `e2e/` | Black-box end-to-end suite and its driver |
| `oracles/` | Pinned upstream versions the differential suites run against |
