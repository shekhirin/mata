# Design

## Scheduling

Anki puts a card in front of you when its due date arrives. RWKV-Instant asks a different
question: which cards are you most likely to have forgotten right now? Mata replays each
card's review history through `anki-rwkv`'s small Instant-Only model (SM113) and puts the cards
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
  tables or columns. Mata's additions live in two files next to it: the Mata layer
  `collection.mata` (synced between Mata devices, see below) and the device-local sidecar
  `mata_state.db` (RWKV states, undo checkpoints, sync cursors). Anki's `sanityCheck2` and
  AnkiWeb see nothing unusual.
- **The wire protocol is Anki's.** `/sync/*` and `/msync/*` speak Anki's Sync v11 and media sync.
  Mata's own server extensions (such as study days shared across devices) live under
  `/mata/v1/*`. Anki's servers answer those with 404, and the apps read that 404 as "this
  server doesn't have the feature".
- **AnkiConnect answers like the add-on.** Yomitan and other tools parse the response shapes,
  duplicate-detection rules and error strings, so those have to match too.

## The Mata collection format

A Mata collection is `collection.anki2` plus `collection.mata`. The second file is attached to
the same SQLite connection as schema `mata`, so a write to both files commits atomically. It is
made of components (`crates/mata-core/src/format/`), each migrated on its own and listed in
`format::COMPONENTS`:

| Component | What it holds | Synced between Mata devices |
| --- | --- | --- |
| `identity` | a stable id for every field and template (Schema v18's optional ids, filled in) | via Anki rows |
| `history` | every replaced or deleted note version, and the synced base of each pending card | yes, append-only |
| `conflicts` | the losing side of every three-way merge that collided | no |
| `schema` | field add/remove/move as replayable ops, chained by `col.scm` | in the layer exchange |
| `search` | FTS5 trigram indexes over folded field text (folded search, duplicates) and over raw field text (narrows Anki-syntax text terms to candidate notes) | no, derived |
| `media` | Anki media filenames mapped to sha1 (refusing names that differ only by case/NFC), and what this device's folder held when last scanned | the name→sha1 map, last writer wins; the folder record no |
| `upstream` | the last imported version of shared-deck notes, the base for three-way re-import | yes, last writer wins |
| `field_types` | structured field kinds (audio, image, furigana, groups) | yes, last writer wins |
| `links` | links between notes (reference, sibling, prerequisite) | yes, last writer wins |

**Converting.** Every component has an `adopt` step that picks up rows which reached
`collection.anki2` without going through Mata. It runs on open, after `.apkg`/`.colpkg` import
and after a full download, so an Anki collection becomes a Mata collection when it is opened or
imported.

**Syncing with an Anki server** (AnkiWeb, `anki-sync-server`) uses Anki's format only: Sync v11
moves `collection.anki2` rows. The client is still smarter about those rows than Anki is. A row
it changed locally is merged three-way against the recorded base instead of being overwritten
by the newer row, so edits to different fields, tag changes, a review on one device and a flag on
another all survive. A real collision keeps the newer value, as Anki does, and records the
loser in `conflicts`.

**Syncing with `mata-server`** runs the same Anki sync, plus `POST /mata/v1/layer`:

- When Anki would demand a full sync because of a schema change, the apps exchange the layer
  first. The server replays the device's field ops and returns the ops the device lacks. If
  both schemas then agree, the apps retry the ordinary sync. Schema changes made on two devices
  at once still need a full sync.
- After every sync the layer exchange runs again and carries the synced component tables
  (`format::replicate`), paged to fit the transport's message limit.
- That exchange also checks the Anki rows (`format::entropy`). Anki Sync v11 cannot tell a
  repeated `/sync/chunk` from the next one, so a transport that delivers one twice makes the
  client skip rows, and nothing ever sends them again. The device sends bucketed hashes of its
  synced rows (key, `mod`, content; never usn), the server lists the rows of buckets that
  differ, and the device settles each as Anki would: the newer `mod` wins, the server a tie.
  It marks its own winners pending and has the server re-stamp the server's, deletions
  included, then syncs once more. Rows changed on either side since the sync are left to the
  next ordinary sync.

**`mata-server` syncing with Anki clients** uses Anki's format. Revisions that Anki clients'
uploads replace are recorded on the server like on any other replica, and they reach Mata
devices in the next layer exchange. The server's AnkiWeb backup uploads `collection.anki2`
only.

## Layout

| Path | What it is |
| --- | --- |
| `crates/mata-core` | Schema v18 engine, Mata layer (`format/`), `mata_state.db` sidecar, templates, search, `.apkg`/`.colpkg` |
| `crates/mata-scheduler` | RWKV-Instant (SM113), FSRS-5 shadow intervals, `ComputeBackend` trait, CPU backend |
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
