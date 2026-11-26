# Offline E2E Fixtures

All files under `e2e/fixtures/` are 100% synthetic, deterministic, and offline.
No personal Anki collections, credentials, external network fetches, or large binary weights are committed here.

## Contents

1. **`ankiconnect/yomitan_corpus.json`**
   - Deterministic AnkiConnect v5/v6 JSON-RPC request and oracle expectation corpus modeling browser mining flows from Yomitan (`OPTIONS` CORS/PNA, `version`, `requestPermission`, `deckNames`, `modelNames`, `modelFieldNames`, `canAddNotes`, `canAddNotesWithErrorDetail`, `storeMediaFile` with `skipHash`, `multi` batching, `addNote`, `notesInfo`, `guiBrowse`, and duplicate rejection).
2. **`ankiconnect/hoshi_reader_corpus.json`**
   - Deterministic AnkiConnect JSON-RPC corpus modeling Hoshi Reader EPUB mining flows (`Lapis` model fields, `duplicateScope: "deck"` with `checkChildren: true`, sentence audio + picture attachments, `notesInfo`, and second-pass duplicate detection).
3. **`rwkv/fsrs5_vectors.json`**
   - Exact 19-parameter FSRS-5 reference vectors (`w0..w18`, initial stability/difficulty for ratings 1..4, power-law forgetting curve `R(t, S) = (1 + (19/81)*(t/S))^-0.5`, multi-step recall + lapse + same-day `t=0` transitions).
4. **`rwkv/rwkv_spec_vectors.json`**
   - Synthetic `JSchoreels/anki-rwkv` specification test parameters for `F32`, `Int8`, and `T24` weight configurations, `IL`/`FIL`/`G`/`SR`/`AT` feature sequences, and strict Metal-vs-CPU parity tolerances (`1e-4` for `F32`, `1e-3` for `Int8`/`T24`).

Dynamic `.apkg` / `.colpkg` (`anki2`, `anki21`, `anki21b` v3 proto3+zstd) and Schema v18 SQLite fixtures are generated deterministically at runtime by `e2e/lib/fixtures.py` using fixed PRNG seeds.
