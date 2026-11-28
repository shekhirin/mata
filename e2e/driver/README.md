# `mata-e2e-driver` — Isolated Opaque-Box Rust Driver

Standalone Cargo package (`[workspace]` empty) compiled into `output/e2e/target`
so root `cargo check --workspace`, `mata-sim --tidy`, and `jj status` remain unaffected.

## Build Invocations

Always pass `CARGO_TARGET_DIR=<repo_root>/output/e2e/target` and `--offline`:

- Default (`default = []`, available in Phase 1A):
  ```bash
  CARGO_TARGET_DIR=output/e2e/target cargo build --manifest-path e2e/driver/Cargo.toml --offline
  ```
- M1 Core APIs (`core-api`):
  ```bash
  CARGO_TARGET_DIR=output/e2e/target cargo build --manifest-path e2e/driver/Cargo.toml --offline --features core-api
  ```
- M2 Scheduler APIs (`scheduler-api`):
  ```bash
  CARGO_TARGET_DIR=output/e2e/target cargo build --manifest-path e2e/driver/Cargo.toml --offline --features scheduler-api
  ```
- Combined (`full`):
  ```bash
  CARGO_TARGET_DIR=output/e2e/target cargo build --manifest-path e2e/driver/Cargo.toml --offline --features full
  ```

## Response Envelope (JSON Subcommands)

All `self-test`, `core-*`, and `sched-*` subcommands read a single JSON object from
`stdin` (except `self-test`, which ignores stdin) and write a single JSON object to
`stdout`, exiting `0`:

- Success: `{"ok": true, "result": <JSON>}`
- Typed API / driver error: `{"ok": false, "error_kind": "<Variant>", "error": "<Message>"}`
- Disabled feature: `{"ok": false, "error_kind": "FeatureNotEnabled", "error": "..."}`

Non-zero exit codes occur on invalid CLI arguments, malformed driver invocation, or
binary `zstd-compress`/`zstd-decompress` errors (e.g., decompression bomb exceeding `--max-bytes`).

## Default Subcommands (`default = []`)

1. `self-test`
   - Runs zstd + serde_json roundtrip checks.
   - Output `result`: `{"zstd_input_bytes": int, "zstd_compressed_bytes": int, "json_roundtrip": true, "core_api_enabled": bool, "scheduler_api_enabled": bool}`
2. `zstd-compress [--level N]`
   - Binary `stdin` -> zstd frame on `stdout`.
3. `zstd-decompress [--max-bytes N]`
   - Binary zstd frame on `stdin` -> raw bytes on `stdout`. Fails non-zero if decompressed length exceeds `--max-bytes` (default `67108864` / 64 MiB).

## Core Subcommands (`--features core-api`)

1. `core-import-apkg`
   - Input: `{"apkg_path": str, "anki_db_path": str, "sidecar_db_path": str, "media_dir": str, "clock_ms": int?}`
   - Output `result`: `{"report": <ImportReport>, "media_files": [str, ...]}`
2. `core-export-apkg`
   - Input: `{"anki_db_path": str, "sidecar_db_path": str, "media_dir": str, "out_apkg_path": str, "format": "anki2"|"anki21"|"anki21b"|"v3", "clock_ms": int?}`
   - Output `result`: `{"out_apkg_path": str, "byte_len": int}`
3. `core-codec-meta`
   - Input (`op`: `"decode"` | `"encode"` | `"roundtrip"`):
     - `{"op": "decode", "bytes_hex": str}` -> `{"version": int}`
     - `{"op": "encode", "version": 1|2|3}` -> `{"bytes_hex": str}`
     - `{"op": "roundtrip", "bytes_hex": str}` -> `{"version": int, "bytes_hex": str}`
4. `core-codec-media`
   - Input:
     - `{"op": "decode", "bytes_hex": str}` -> `{"entries": [{"name": str, "size": int, "sha1_hex": str, "legacy_zip_filename": str|null}, ...]}`
     - `{"op": "encode", "entries": [...]}` -> `{"bytes_hex": str}`
5. `core-init-open`
   - Input: `{"anki_db_path": str, "sidecar_db_path": str, "clock_ms": int?}`
   - Output `result`: `{"decks": [<DeckRecord>, ...]}`
6. `core-verify-schema`
   - Input: `{"anki_db_path": str, "sidecar_db_path": str?, "clock_ms": int?}`
   - Output `result`: `{"valid": true}` (or `error_kind: "SchemaViolation"`)
7. `core-crud-note`
   - Input (`op`):
     - `"create_deck"`: `{anki_db_path, sidecar_db_path, name, clock_ms?}`
     - `"create_notetype"`: `{anki_db_path, sidecar_db_path, name, fields, templates: [{name, qfmt, afmt}], clock_ms?}`
     - `"can_add_note"`: `{anki_db_path, sidecar_db_path, deck_id, notetype_id, fields, tags, allow_duplicate, scope_kind: "collection"|"deck", scope_deck_name?, check_children?, check_all_models?, clock_ms?}`
     - `"add_note"`: `{anki_db_path, sidecar_db_path, deck_id, notetype_id, fields, tags, allow_duplicate, clock_ms?, rng_seed?}`
     - `"get_note"`: `{anki_db_path, sidecar_db_path, note_id, clock_ms?}`
     - `"get_card"`: `{anki_db_path, sidecar_db_path, card_id, clock_ms?}`
     - `"update_note_fields"`: `{anki_db_path, sidecar_db_path, note_id, fields, clock_ms?}`
     - `"delete_notes"`: `{anki_db_path, sidecar_db_path, note_ids, clock_ms?}`
     - `"add_tags"` / `"remove_tags"`: `{anki_db_path, sidecar_db_path, note_ids, tags, clock_ms?}`
     - `"list_tags"`: `{anki_db_path, sidecar_db_path, clock_ms?}`
     - `"render_template"`: `{template, fields: {k: v}, tags?, cloze_ord?, front_side?, reveal_cloze?}`
8. `core-review-undo`
   - Input (`op`):
     - `"commit_review"`: `{anki_db_path, sidecar_db_path, review: <ReviewCommit>, rwkv_state?: {scope_kind, scope_id, model_hash, last_revlog_id, state_blob_hex}, clock_ms?}`
     - `"undo_last_review"`: `{anki_db_path, sidecar_db_path, clock_ms?}`
     - `"clear_undo_checkpoints"`: `{anki_db_path, sidecar_db_path, clock_ms?}`
9. `core-search`
   - Input: `{"anki_db_path": str, "sidecar_db_path": str, "query": str, "clock_ms": int?}`
   - Output `result`: `{"note_ids": [int, ...], "card_ids": [int, ...]}`
10. `core-media-store`
    - Input (`op`): `"fs_put"`, `"fs_get"`, `"fs_list"`, `"fs_delete"`, `"in_memory_roundtrip"`.
11. `core-sidecar`
    - Input (`op`): `"put_rwkv_state"`, `"get_rwkv_state"`.
12. `core-sync-delta`
    - Input (`op`): `"compute_sanity"`, `"extract_changes"`, `"extract_chunk"`, `"apply_graves"`, `"apply_changes"`, `"apply_chunk"`, `"mark_synced"`, `"export_sqlite"`, `"replace_sqlite"`.

## Scheduler Subcommands (`--features scheduler-api`)

1. `sched-load-weights`: `{"weights_path": str?, "weights_hex": str?}`
2. `sched-cpu-score`: `{"weights_path": str?, "weights_hex": str?, "card_ids": [int], "elapsed_days": [float]}`
3. `sched-instant-rank`: `{"anki_db_path": str, "sidecar_db_path": str, "weights_path"?: str, "weights_hex"?: str, "candidate_card_ids": [int], "now_epoch_ms": int, "daily_cap"?: int}`
4. `sched-review`: `{"anki_db_path": str, "sidecar_db_path": str, "bundle_dir": str, "precision"?: str, "card_id": int, "rating": 1..4, "target_retention"?: float, "now_epoch_ms": int, "max_ivl"?: int}` — answers under RWKV-Instant, writing FSRS-5 shadow `due`/`ivl`
5. `sched-fsrs-schedule`: `{"weights"?: [float; 19], "steps": [{"rating": 1..4, "elapsed_days": float}], "desired_retention"?: float}`
6. `sched-metal-score` / `sched-metal-parity`: Metal GPU scoring & CPU parity (available once `metal-api` / `crates/mata-metal` lands in M2).
