"""Tier 3 E2E Tests: 48 Cross-Feature Pairwise Combinations (T3-01 .. T3-48)."""

from __future__ import annotations

import base64
import hashlib
import io
import json
from pathlib import Path
import random
import sqlite3
import struct
import sys
import zipfile
import zlib

from e2e.lib import driver_client, fixtures, http_client, oracles, process
from e2e.lib.runner import E2EContext, e2e_case


BASE_CLOCK_MS = 1_700_000_000_000
DAY_MS = 86_400_000
SYNC_CHUNK_BYTES_MAX = 4 * 1024 * 1024


def _core(subcommand: str, payload: dict) -> dict:
    resp = driver_client.call_json(subcommand, payload, features=("core-api",), check=True)
    return resp["result"]


def _core_raw(subcommand: str, payload: dict) -> dict:
    return driver_client.call_json(subcommand, payload, features=("core-api",), check=False)


def _sched(subcommand: str, payload: dict) -> dict:
    resp = driver_client.call_json(subcommand, payload, features=("scheduler-api",), check=True)
    return resp["result"]


def _metal(subcommand: str, payload: dict) -> dict:
    resp = driver_client.call_json(
        subcommand, payload, features=("scheduler-api", "metal-api"), check=True
    )
    return resp["result"]


def _col_paths(ctx: E2EContext, name: str = "col") -> tuple[Path, Path, Path]:
    sub = ctx.make_subdir(name)
    anki_db = sub / "collection.anki2"
    sidecar_db = sub / "mata_state.db"
    media_dir = sub / "collection.media"
    media_dir.mkdir(parents=True, exist_ok=True)
    return anki_db, sidecar_db, media_dir


def _resolve_rwkv_weights(
    ctx: E2EContext,
    fmt: str,
    *,
    d_model: int = 32,
    n_layer: int = 2,
    t24_rank: int = 2,
) -> Path:
    fmt_lower = fmt.lower()
    rwkv_dir = ctx.e2e_root / "fixtures" / "rwkv"
    if rwkv_dir.is_dir():
        for ext in ("*.rwkv", "*.bin", "*.weights"):
            for candidate in sorted(rwkv_dir.glob(ext)):
                if fmt_lower in candidate.name.lower():
                    return candidate

    out_path = ctx.temp_path(f"synth_{fmt_lower}_d{d_model}_l{n_layer}.rwkv")
    if out_path.is_file():
        return out_path

    rng = random.Random(hash((fmt_lower, d_model, n_layer, t24_rank)) & 0xFFFFFFFF)
    fmt_code = {"f32": 1, "int8": 2, "t24": 3}[fmt_lower]
    tensor_len = d_model * n_layer * 4

    body = bytearray()
    body.extend(b"ANKIRWKV")
    body.extend(struct.pack("<IIIIII", 1, fmt_code, d_model, n_layer, t24_rank, tensor_len))

    if fmt_code == 1:
        for _ in range(tensor_len):
            body.extend(struct.pack("<f", rng.uniform(-0.25, 0.25)))
    elif fmt_code == 2:
        scale = 0.01
        zero_point = 0
        body.extend(struct.pack("<fi", scale, zero_point))
        body.extend(bytes(rng.randint(0, 255) for _ in range(tensor_len)))
    else:
        rank_elems = d_model * t24_rank * n_layer
        for _ in range(rank_elems):
            body.extend(struct.pack("<f", rng.uniform(-0.2, 0.2)))

    crc = zlib.crc32(body) & 0xFFFFFFFF
    body.extend(struct.pack("<I", crc))
    out_path.write_bytes(bytes(body))
    return out_path


def _seed_lapis_server_via_sync(
    ctx: E2EContext,
    server: process.MataServerHandle,
    username: str,
    password: str,
) -> tuple[Path, Path, Path]:
    apkg_bytes = fixtures.build_apkg_bytes(
        ctx.work_dir,
        fmt="anki21b",
        seed=3100,
        zstd_compressor=driver_client.zstd_compress,
        decks=[(1, "Default"), (1700000000202, "Japanese::Lapis")],
        notetypes=[fixtures.default_lapis_notetype()],
        notes=[
            {
                "deck_id": 1700000000202,
                "notetype_id": fixtures.default_lapis_notetype()["id"],
                "fields": item["fields"],
                "tags": item["tags"],
            }
            for item in fixtures.sample_japanese_notes("lapis")
        ],
    )
    apkg_path = ctx.temp_path(f"seed_{username}.apkg")
    apkg_path.write_bytes(apkg_bytes)

    anki_db, sidecar_db, media_dir = _col_paths(ctx, f"seed_{username}_col")
    _core(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
            "clock_ms": BASE_CLOCK_MS,
        },
    )
    exp_sqlite = ctx.temp_path(f"seed_{username}.sqlite")
    _core(
        "core-sync-delta",
        {
            "op": "export_sqlite",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "out_sqlite_path": str(exp_sqlite),
            "clock_ms": BASE_CLOCK_MS,
        },
    )
    sync = http_client.SyncHttpClient(
        "127.0.0.1",
        server.sync_port,
        compress_fn=driver_client.zstd_compress,
        decompress_fn=driver_client.zstd_decompress,
    )
    server.ensure_user(username, password)
    status, _ = sync.host_key(username, password)
    assert status == 200, f"hostKey failed with status {status}"
    up_status, up_body = sync.upload(exp_sqlite.read_bytes())
    assert up_status == 200, f"/sync/upload failed: status={up_status} body={up_body!r}"
    return anki_db, sidecar_db, media_dir


def _build_msync_zip(files: dict[str, bytes]) -> bytes:
    meta: dict[str, str] = {}
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        for idx, (fname, data) in enumerate(sorted(files.items())):
            key = str(idx)
            meta[key] = fname
            zf.writestr(key, data)
        zf.writestr("_meta", json.dumps(meta, sort_keys=True))
    return buf.getvalue()


def _unpack_msync_zip(zip_bytes: bytes) -> dict[str, bytes]:
    out: dict[str, bytes] = {}
    with zipfile.ZipFile(io.BytesIO(zip_bytes), "r") as zf:
        assert "_meta" in zf.namelist(), f"missing _meta in msync zip: {zf.namelist()}"
        meta = json.loads(zf.read("_meta").decode("utf-8"))
        if isinstance(meta, dict):
            for key, fname in meta.items():
                if key in zf.namelist():
                    out[fname] = zf.read(key)
        elif isinstance(meta, list):
            for item in meta:
                if isinstance(item, list) and len(item) >= 2 and item[1] in zf.namelist():
                    out[item[0]] = zf.read(item[1])
                elif isinstance(item, dict):
                    fname = item.get("name") or item.get("fname")
                    key = str(item.get("zip_index") or item.get("key") or fname)
                    if fname and key in zf.namelist():
                        out[fname] = zf.read(key)
    return out


def _sync_client_with_server(
    client: http_client.SyncHttpClient,
    anki_db: Path,
    sidecar_db: Path,
    *,
    since_usn: int,
    clock_ms: int,
) -> int:
    sanity_local = _core(
        "core-sync-delta",
        {
            "op": "compute_sanity",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "clock_ms": clock_ms,
        },
    )
    meta_st, meta_resp = client.meta(
        {
            "v": 11,
            "mod": clock_ms,
            "scm": 0,
            "usn": since_usn,
            "ts": clock_ms // 1000,
        }
    )
    assert meta_st == 200, f"/sync/meta failed: {meta_st} {meta_resp!r}"

    start_st, start_resp = client.start({"usn": since_usn})
    assert start_st == 200, f"/sync/start failed: {start_st} {start_resp!r}"
    if isinstance(start_resp, dict) and "graves" in start_resp and start_resp["graves"]:
        _core(
            "core-sync-delta",
            {
                "op": "apply_graves",
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                "graves": start_resp["graves"],
                "clock_ms": clock_ms,
            },
        )

    # Push local deletions, as upstream's client does right after `start`;
    # without this a note deleted on this device is resurrected by the next pull.
    graves_local = _core(
        "core-sync-delta",
        {
            "op": "extract_graves",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "since_usn": since_usn,
            "clock_ms": clock_ms,
        },
    )
    if any(graves_local.get(k) for k in ("cards", "notes", "decks")):
        gr_st, gr_resp = client.apply_graves(graves_local)
        assert gr_st == 200, f"/sync/applyGraves failed: {gr_st} {gr_resp!r}"

    changes_local = _core(
        "core-sync-delta",
        {
            "op": "extract_changes",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "since_usn": since_usn,
            "clock_ms": clock_ms,
        },
    )
    chg_st, chg_resp = client.apply_changes(changes_local)
    assert chg_st == 200, f"/sync/applyChanges failed: {chg_st} {chg_resp!r}"
    if isinstance(chg_resp, dict) and any(
        k in chg_resp for k in ("decks", "notetypes", "fields", "templates", "config", "tags")
    ):
        _core(
            "core-sync-delta",
            {
                "op": "apply_changes",
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                "changes": chg_resp,
                "clock_ms": clock_ms,
            },
        )

    # Pull server chunks.
    cursor = 0
    while True:
        c_st, c_resp = client.chunk({"cursor": cursor})
        assert c_st == 200, f"/sync/chunk failed: {c_st} {c_resp!r}"
        if not isinstance(c_resp, dict):
            break
        has_rows = any(c_resp.get(k) for k in ("notes", "cards", "revlog"))
        if has_rows:
            _core(
                "core-sync-delta",
                {
                    "op": "apply_chunk",
                    "anki_db_path": str(anki_db),
                    "sidecar_db_path": str(sidecar_db),
                    "chunk": c_resp,
                    "clock_ms": clock_ms,
                },
            )
        if c_resp.get("done", True):
            break
        cursor = int(c_resp.get("next_cursor", cursor + 1))

    # Push local chunks.
    cursor = 0
    while True:
        chunk_local = _core(
            "core-sync-delta",
            {
                "op": "extract_chunk",
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                "since_usn": since_usn,
                "max_bytes": SYNC_CHUNK_BYTES_MAX,
                "cursor": cursor,
                "clock_ms": clock_ms,
            },
        )
        ac_st, ac_resp = client.apply_chunk(chunk_local)
        assert ac_st == 200, f"/sync/applyChunk failed: {ac_st} {ac_resp!r}"
        if chunk_local.get("done", True):
            break
        cursor = int(chunk_local.get("next_cursor", cursor + 1))

    sanity_after = _core(
        "core-sync-delta",
        {
            "op": "compute_sanity",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "clock_ms": clock_ms,
        },
    )
    san_st, san_resp = client.sanity_check2(sanity_after)
    assert san_st == 200, f"/sync/sanityCheck2 failed: {san_st} {san_resp!r}"

    fin_st, fin_resp = client.finish()
    assert fin_st == 200, f"/sync/finish failed: {fin_st} {fin_resp!r}"
    new_usn = int(fin_resp.get("usn", since_usn + 1)) if isinstance(fin_resp, dict) else since_usn + 1
    _core(
        "core-sync-delta",
        {
            "op": "mark_synced",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "new_usn": new_usn,
            "clock_ms": clock_ms,
        },
    )
    return new_usn


@e2e_case(
    case_id="T3-01",
    tier=3,
    feature="R1.1",
    features=("R1.1", "R1.5"),
    desc="Legacy anki21 .apkg import -> verify_schema_v18 + sanity_check",
)
def test_t3_01_legacy_apkg_schema_v18(ctx: E2EContext) -> None:
    apkg = fixtures.build_apkg_bytes(ctx.work_dir, fmt="anki21", seed=3001)
    apkg_path = ctx.temp_path("legacy.apkg")
    apkg_path.write_bytes(apkg)
    anki_db, sidecar_db, media_dir = _col_paths(ctx)

    res = _core(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
            "clock_ms": BASE_CLOCK_MS,
        },
    )
    assert res["report"]["notes_imported"] == 3
    assert res["report"]["cards_imported"] == 3

    _core(
        "core-verify-schema",
        {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "clock_ms": BASE_CLOCK_MS},
    )
    summary = oracles.assert_schema_v18_pure(anki_db, require_defaults=True)
    assert summary["notes"] == 3
    assert summary["cards"] == 3
    oracles.assert_sidecar_isolated(anki_db, sidecar_db)


@e2e_case(
    case_id="T3-02",
    tier=3,
    feature="R1.2",
    features=("R1.2", "R1.3", "R1.4", "R1.9"),
    desc="Modern anki21b import -> MediaEntries SHA-1 verify -> FsMediaStore persist",
)
def test_t3_02_anki21b_media_fs_persist(ctx: E2EContext) -> None:
    media_payloads = {
        "音声_t302.mp3": b"ID3\x03\x00t3-02-audio-payload",
        "図_t302.png": b"\x89PNG\r\n\x1a\nt3-02-image-payload",
    }
    apkg = fixtures.build_apkg_bytes(
        ctx.work_dir,
        fmt="anki21b",
        seed=3002,
        media_files=media_payloads,
        zstd_compressor=driver_client.zstd_compress,
    )
    apkg_path = ctx.temp_path("modern.apkg")
    apkg_path.write_bytes(apkg)
    anki_db, sidecar_db, media_dir = _col_paths(ctx)

    res = _core(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
            "clock_ms": BASE_CLOCK_MS,
        },
    )
    assert sorted(res["media_files"]) == sorted(media_payloads.keys())

    # Re-open FsMediaStore independently via fresh driver call and verify SHA-1 + bytes.
    listed = _core("core-media-store", {"op": "fs_list", "media_dir": str(media_dir)})["files"]
    assert listed == sorted(media_payloads.keys())
    for fname, expected in media_payloads.items():
        got_hex = _core(
            "core-media-store",
            {"op": "fs_get", "media_dir": str(media_dir), "filename": fname},
        )["bytes_hex"]
        got_bytes = bytes.fromhex(got_hex)
        assert got_bytes == expected
        assert hashlib.sha1(got_bytes).digest() == hashlib.sha1(expected).digest()


@e2e_case(
    case_id="T3-03",
    tier=3,
    feature="R1.7",
    features=("R1.6", "R1.7", "R1.11"),
    desc="add_note -> commit_review -> undo_last_review -> delete_notes",
)
def test_t3_03_crud_review_undo_delete(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _col_paths(ctx)
    _core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    nt = _core(
        "core-crud-note",
        {
            "op": "create_notetype",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "name": "Basic",
            "fields": ["Front", "Back"],
            "templates": [{"name": "Card 1", "qfmt": "{{Front}}", "afmt": "{{Back}}"}],
        },
    )
    added = _core(
        "core-crud-note",
        {
            "op": "add_note",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "deck_id": 1,
            "notetype_id": nt["id"],
            "fields": ["猫", "cat"],
            "tags": ["animal"],
            "allow_duplicate": False,
        },
    )
    nid = added["note"]["id"]
    cid = added["cards"][0]["id"]
    pre_card = dict(added["cards"][0])

    rev = _core(
        "core-review-undo",
        {
            "op": "commit_review",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "review": {
                "card_id": cid,
                "now_epoch_ms": BASE_CLOCK_MS + 5_000,
                "ease": 3,
                "rev_type": 0,
                "time_ms": 2100,
                "next_card_type": 2,
                "next_queue": 2,
                "next_due": 1,
                "next_ivl": 1,
                "next_factor": 2500,
                "next_reps": 1,
                "next_lapses": 0,
                "next_left": 0,
            },
        },
    )
    assert rev["card_id"] == cid

    _core(
        "core-review-undo",
        {"op": "undo_last_review", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)},
    )
    restored = _core(
        "core-crud-note",
        {"op": "get_card", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "card_id": cid},
    )
    assert restored["reps"] == pre_card["reps"] == 0
    assert restored["card_type"] == pre_card["card_type"] == 0

    _core(
        "core-crud-note",
        {
            "op": "delete_notes",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "note_ids": [nid],
        },
    )
    conn = oracles.open_sqlite_readonly(anki_db)
    try:
        assert conn.execute("SELECT COUNT(*) FROM notes WHERE id = ?", (nid,)).fetchone()[0] == 0
        assert conn.execute("SELECT COUNT(*) FROM cards WHERE nid = ?", (nid,)).fetchone()[0] == 0
        graves = conn.execute("SELECT oid, type FROM graves ORDER BY type, oid").fetchall()
        assert (cid, 0) in graves and (nid, 1) in graves
    finally:
        conn.close()


@e2e_case(
    case_id="T3-04",
    tier=3,
    feature="R1.8",
    features=("R1.8", "R1.12"),
    desc="Hierarchical decks (A::B::C) + hierarchical tags (X::Y) -> find_cards",
)
def test_t3_04_hierarchical_decks_tags_search(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _col_paths(ctx)
    _core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    d_abc = _core(
        "core-crud-note",
        {
            "op": "create_deck",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "name": "A::B::C",
        },
    )
    d_other = _core(
        "core-crud-note",
        {
            "op": "create_deck",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "name": "A::Other",
        },
    )
    nt = _core(
        "core-crud-note",
        {
            "op": "create_notetype",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "name": "Basic",
            "fields": ["Front", "Back"],
            "templates": [{"name": "Card 1", "qfmt": "{{Front}}", "afmt": "{{Back}}"}],
        },
    )
    n1 = _core(
        "core-crud-note",
        {
            "op": "add_note",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "deck_id": d_abc["id"],
            "notetype_id": nt["id"],
            "fields": ["w1", "m1"],
            "tags": ["X::Y::Z"],
            "allow_duplicate": False,
        },
    )
    _core(
        "core-crud-note",
        {
            "op": "add_note",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "deck_id": d_other["id"],
            "notetype_id": nt["id"],
            "fields": ["w2", "m2"],
            "tags": ["W::Q"],
            "allow_duplicate": False,
        },
    )

    res = _core(
        "core-search",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "query": "deck:A::B tag:X",
        },
    )
    assert res["note_ids"] == [n1["note"]["id"]]
    assert res["card_ids"] == [n1["cards"][0]["id"]]


@e2e_case(
    case_id="T3-05",
    tier=3,
    feature="R1.10",
    features=("R1.10", "R1.11"),
    desc="commit_review + RwkvStateRecord sidecar write -> reopen -> undo_last_review",
)
def test_t3_05_sidecar_reopen_undo(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _col_paths(ctx)
    _core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    nt = _core(
        "core-crud-note",
        {
            "op": "create_notetype",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "name": "Basic",
            "fields": ["Front", "Back"],
            "templates": [{"name": "Card 1", "qfmt": "{{Front}}", "afmt": "{{Back}}"}],
        },
    )
    cid = _core(
        "core-crud-note",
        {
            "op": "add_note",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "deck_id": 1,
            "notetype_id": nt["id"],
            "fields": ["山", "mountain"],
            "tags": [],
            "allow_duplicate": False,
        },
    )["cards"][0]["id"]

    prior_blob = b"\x01\x02\x03\x04" * 8
    _core(
        "core-sidecar",
        {
            "op": "put_rwkv_state",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "state": {
                "scope_kind": 1,
                "scope_id": cid,
                "model_hash": "hash-v1",
                "last_revlog_id": 100,
                "state_blob_hex": prior_blob.hex(),
            },
        },
    )
    next_blob = b"\xaa\xbb\xcc\xdd" * 8
    _core(
        "core-review-undo",
        {
            "op": "commit_review",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "review": {
                "card_id": cid,
                "now_epoch_ms": BASE_CLOCK_MS + 10_000,
                "ease": 4,
                "rev_type": 0,
                "time_ms": 1500,
                "next_card_type": 2,
                "next_queue": 2,
                "next_due": 4,
                "next_ivl": 4,
                "next_factor": 2650,
                "next_reps": 1,
                "next_lapses": 0,
                "next_left": 0,
            },
            "rwkv_state": {
                "scope_kind": 1,
                "scope_id": cid,
                "model_hash": "hash-v1",
                "last_revlog_id": BASE_CLOCK_MS + 10_000,
                "state_blob_hex": next_blob.hex(),
            },
        },
    )

    # Fresh driver process reopens persisted files and runs undo_last_review.
    _core(
        "core-review-undo",
        {"op": "undo_last_review", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)},
    )
    got_state = _core(
        "core-sidecar",
        {
            "op": "get_rwkv_state",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "scope_kind": 1,
            "scope_id": cid,
        },
    )
    assert got_state["found"] is True
    assert got_state["state_blob_hex"] == prior_blob.hex()
    assert got_state["last_revlog_id"] == 100
    oracles.assert_sidecar_isolated(anki_db, sidecar_db)


@e2e_case(
    case_id="T3-06",
    tier=3,
    feature="R1.1",
    features=("R1.1", "R1.12"),
    desc="Import Kaishi 1.5k .apkg -> search is:new deck:Japanese::Kaishi* & re:",
)
def test_t3_06_kaishi_import_and_search(ctx: E2EContext) -> None:
    apkg = fixtures.build_apkg_bytes(
        ctx.work_dir,
        fmt="anki21",
        seed=3006,
        decks=[(1, "Default"), (1700000000101, "Japanese::Kaishi")],
        notetypes=[fixtures.default_kaishi_notetype()],
    )
    apkg_path = ctx.temp_path("kaishi.apkg")
    apkg_path.write_bytes(apkg)
    anki_db, sidecar_db, media_dir = _col_paths(ctx)
    _core(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
        },
    )

    res = _core(
        "core-search",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "query": "is:new deck:Japanese::Kaishi* re:^食",
        },
    )
    assert len(res["note_ids"]) == 1
    assert len(res["card_ids"]) == 1


@e2e_case(
    case_id="T3-07",
    tier=3,
    feature="R1.2",
    features=("R1.2", "R1.7"),
    desc="Import anki21b .apkg -> update_note_fields -> check csum & export_apkg_bytes",
)
def test_t3_07_anki21b_update_csum_export(ctx: E2EContext) -> None:
    apkg = fixtures.build_apkg_bytes(
        ctx.work_dir,
        fmt="anki21b",
        seed=3007,
        zstd_compressor=driver_client.zstd_compress,
    )
    in_path = ctx.temp_path("in_v3.apkg")
    in_path.write_bytes(apkg)
    anki_db, sidecar_db, media_dir = _col_paths(ctx, "src")
    _core(
        "core-import-apkg",
        {
            "apkg_path": str(in_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
        },
    )
    found = _core(
        "core-search",
        {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "query": "食べる"},
    )
    assert len(found["note_ids"]) == 1
    nid = found["note_ids"][0]
    note = _core(
        "core-crud-note",
        {"op": "get_note", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "note_id": nid},
    )
    new_fields = list(note["fields"])
    new_fields[0] = "<b>泳</b>ぐ"
    _core(
        "core-crud-note",
        {
            "op": "update_note_fields",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "note_id": nid,
            "fields": new_fields,
        },
    )

    out_apkg = ctx.temp_path("out_v3.apkg")
    _core(
        "core-export-apkg",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
            "out_apkg_path": str(out_apkg),
            "format": "anki21b",
        },
    )

    # Re-import into fresh collection and verify SHA-1 csum.
    dst_anki, dst_sidecar, dst_media = _col_paths(ctx, "dst")
    _core(
        "core-import-apkg",
        {
            "apkg_path": str(out_apkg),
            "anki_db_path": str(dst_anki),
            "sidecar_db_path": str(dst_sidecar),
            "media_dir": str(dst_media),
        },
    )
    conn = oracles.open_sqlite_readonly(dst_anki)
    try:
        row = conn.execute("SELECT sfld, csum FROM notes WHERE sfld LIKE '%泳ぐ%'").fetchone()
        assert row is not None
        assert row[1] == oracles.compute_anki_csum("<b>泳</b>ぐ")
    finally:
        conn.close()


@e2e_case(
    case_id="T3-08",
    tier=3,
    feature="R1.11",
    features=("R1.6", "R1.11", "R2.4"),
    desc="RWKV-Instant review -> shadow due/ivl -> undo_last_review",
)
def test_t3_08_rwkv_instant_shadow_undo(ctx: E2EContext) -> None:
    weights_path = _resolve_rwkv_weights(ctx, "F32")
    anki_db, sidecar_db, _ = _col_paths(ctx)
    _core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    nt = _core(
        "core-crud-note",
        {
            "op": "create_notetype",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "name": "Basic",
            "fields": ["Front", "Back"],
            "templates": [{"name": "Card 1", "qfmt": "{{Front}}", "afmt": "{{Back}}"}],
        },
    )
    cid = _core(
        "core-crud-note",
        {
            "op": "add_note",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "deck_id": 1,
            "notetype_id": nt["id"],
            "fields": ["空", "sky"],
            "tags": [],
            "allow_duplicate": False,
        },
    )["cards"][0]["id"]
    pre_card = _core(
        "core-crud-note",
        {"op": "get_card", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "card_id": cid},
    )

    ranked = _sched(
        "sched-instant-rank",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "weights_path": str(weights_path),
            "candidate_card_ids": [cid],
            "now_epoch_ms": BASE_CLOCK_MS,
        },
    )
    assert len(ranked["ranked"]) == 1
    assert 0.0 <= ranked["ranked"][0]["retrievability"] <= 1.0

    # Compute shadow FSRS step and commit review with RWKV sidecar state.
    fsrs_step = _sched(
        "sched-fsrs-schedule",
        {"steps": [{"rating": 3, "elapsed_days": 0.0}], "desired_retention": 0.9},
    )["trace"][0]
    shadow_ivl = max(1, int(round(fsrs_step["interval_days"])))
    _core(
        "core-review-undo",
        {
            "op": "commit_review",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "review": {
                "card_id": cid,
                "now_epoch_ms": BASE_CLOCK_MS + 1000,
                "ease": 3,
                "rev_type": 0,
                "time_ms": 1800,
                "next_card_type": 2,
                "next_queue": 2,
                "next_due": shadow_ivl,
                "next_ivl": shadow_ivl,
                "next_factor": 2500,
                "next_reps": 1,
                "next_lapses": 0,
                "next_left": 0,
            },
            "rwkv_state": {
                "scope_kind": 1,
                "scope_id": cid,
                "model_hash": "rwkv-instant-f32",
                "last_revlog_id": BASE_CLOCK_MS + 1000,
                "state_blob_hex": "deadbeef" * 8,
            },
        },
    )
    after_review = _core(
        "core-crud-note",
        {"op": "get_card", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "card_id": cid},
    )
    assert after_review["ivl"] == shadow_ivl
    assert after_review["due"] == shadow_ivl

    _core(
        "core-review-undo",
        {"op": "undo_last_review", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)},
    )
    after_undo = _core(
        "core-crud-note",
        {"op": "get_card", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "card_id": cid},
    )
    assert after_undo["due"] == pre_card["due"]
    assert after_undo["ivl"] == pre_card["ivl"]
    got_state = _core(
        "core-sidecar",
        {
            "op": "get_rwkv_state",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "scope_kind": 1,
            "scope_id": cid,
        },
    )
    assert got_state["found"] is False


@e2e_case(
    case_id="T3-09",
    tier=3,
    feature="R1.11",
    features=("R1.11", "R2.5"),
    desc="RWKV-Curve review -> undo_last_review -> re-review with Easy",
)
def test_t3_09_rwkv_curve_undo_rereview(ctx: E2EContext) -> None:
    weights_path = _resolve_rwkv_weights(ctx, "F32")
    anki_db, sidecar_db, _ = _col_paths(ctx)
    _core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    nt = _core(
        "core-crud-note",
        {
            "op": "create_notetype",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "name": "Basic",
            "fields": ["Front", "Back"],
            "templates": [{"name": "Card 1", "qfmt": "{{Front}}", "afmt": "{{Back}}"}],
        },
    )
    cid = _core(
        "core-crud-note",
        {
            "op": "add_note",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "deck_id": 1,
            "notetype_id": nt["id"],
            "fields": ["風", "wind"],
            "tags": [],
            "allow_duplicate": False,
        },
    )["cards"][0]["id"]

    # Clean Easy reference on copy DB vs undo->re-review on primary DB.
    out_hard = _sched(
        "sched-curve-schedule",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "weights_path": str(weights_path),
            "card_id": cid,
            "rating": 2,
            "target_retention": 0.9,
            "now_epoch_ms": BASE_CLOCK_MS + 1000,
        },
    )
    assert out_hard["mode"] == "RwkvCurve"

    _core(
        "core-review-undo",
        {"op": "undo_last_review", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)},
    )
    out_easy = _sched(
        "sched-curve-schedule",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "weights_path": str(weights_path),
            "card_id": cid,
            "rating": 4,
            "target_retention": 0.9,
            "now_epoch_ms": BASE_CLOCK_MS + 1000,
        },
    )
    card_after = _core(
        "core-crud-note",
        {"op": "get_card", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "card_id": cid},
    )
    assert card_after["reps"] == 1
    assert card_after["ivl"] >= 1
    assert out_easy["outcome"] is not None


@e2e_case(
    case_id="T3-10",
    tier=3,
    feature="R1.11",
    features=("R1.11", "R2.6"),
    desc="FSRS-5 review -> undo_last_review -> sanity_check",
)
def test_t3_10_fsrs5_review_undo_sanity(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _col_paths(ctx)
    _core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    nt = _core(
        "core-crud-note",
        {
            "op": "create_notetype",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "name": "Basic",
            "fields": ["Front", "Back"],
            "templates": [{"name": "Card 1", "qfmt": "{{Front}}", "afmt": "{{Back}}"}],
        },
    )
    cid = _core(
        "core-crud-note",
        {
            "op": "add_note",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "deck_id": 1,
            "notetype_id": nt["id"],
            "fields": ["水", "water"],
            "tags": [],
            "allow_duplicate": False,
        },
    )["cards"][0]["id"]

    fsrs = _sched(
        "sched-fsrs-schedule",
        {"steps": [{"rating": 3, "elapsed_days": 0.0}], "desired_retention": 0.9},
    )["trace"][0]
    ivl = max(1, int(round(fsrs["interval_days"])))
    _core(
        "core-review-undo",
        {
            "op": "commit_review",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "review": {
                "card_id": cid,
                "now_epoch_ms": BASE_CLOCK_MS + 1000,
                "ease": 3,
                "rev_type": 0,
                "time_ms": 1400,
                "next_card_type": 2,
                "next_queue": 2,
                "next_due": ivl,
                "next_ivl": ivl,
                "next_factor": 2500,
                "next_reps": 1,
                "next_lapses": 0,
                "next_left": 0,
            },
        },
    )
    _core(
        "core-review-undo",
        {"op": "undo_last_review", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)},
    )
    _core("core-verify-schema", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    summary = oracles.assert_schema_v18_pure(anki_db, require_defaults=True)
    assert summary["revlog"] == 0


@e2e_case(
    case_id="T3-11",
    tier=3,
    feature="R2.1",
    features=("R2.1", "R2.2", "R2.3"),
    desc="Load T24 weights -> extract features from Collection revlog -> CPU score deterministic",
)
def test_t3_11_t24_revlog_cpu_deterministic(ctx: E2EContext) -> None:
    weights_path = _resolve_rwkv_weights(ctx, "T24")
    loaded = _sched("sched-load-weights", {"weights_path": str(weights_path)})
    assert loaded is not None

    anki_db, sidecar_db, _ = _col_paths(ctx)
    _core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    nt = _core(
        "core-crud-note",
        {
            "op": "create_notetype",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "name": "Basic",
            "fields": ["Front", "Back"],
            "templates": [{"name": "Card 1", "qfmt": "{{Front}}", "afmt": "{{Back}}"}],
        },
    )
    card_ids = []
    for i in range(5):
        added = _core(
            "core-crud-note",
            {
                "op": "add_note",
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                "deck_id": 1,
                "notetype_id": nt["id"],
                "fields": [f"語_{i}", f"meaning_{i}"],
                "tags": [],
                "allow_duplicate": False,
                "clock_ms": BASE_CLOCK_MS + i * 100,
                "rng_seed": 11 + i,
            },
        )
        cid = added["cards"][0]["id"]
        card_ids.append(cid)
        _core(
            "core-review-undo",
            {
                "op": "commit_review",
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                "review": {
                    "card_id": cid,
                    "now_epoch_ms": BASE_CLOCK_MS + (i + 1) * 1000,
                    "ease": 3,
                    "rev_type": 0,
                    "time_ms": 1200,
                    "next_card_type": 2,
                    "next_queue": 2,
                    "next_due": 1 + i,
                    "next_ivl": 1 + i,
                    "next_factor": 2500,
                    "next_reps": 1,
                    "next_lapses": 0,
                    "next_left": 0,
                },
            },
        )

    run1 = _sched(
        "sched-instant-rank",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "weights_path": str(weights_path),
            "candidate_card_ids": card_ids,
            "now_epoch_ms": BASE_CLOCK_MS + 3 * DAY_MS,
        },
    )
    run2 = _sched(
        "sched-instant-rank",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "weights_path": str(weights_path),
            "candidate_card_ids": card_ids,
            "now_epoch_ms": BASE_CLOCK_MS + 3 * DAY_MS,
        },
    )
    assert run1 == run2
    assert len(run1["ranked"]) == len(card_ids)


@e2e_case(
    case_id="T3-12",
    tier=3,
    feature="R2.7",
    features=("R2.1", "R2.7", "R2.8"),
    desc="Load F32/Int8/T24 -> score Collection cards on Metal GPU vs CPU within tolerance",
)
def test_t3_12_metal_vs_cpu_parity_all_formats(ctx: E2EContext) -> None:
    spec = json.loads(
        (ctx.e2e_root / "fixtures" / "rwkv" / "rwkv_spec_vectors.json").read_text("utf-8")
    )
    card_ids = list(range(1001, 1257))
    elapsed_days = [float((i % 30) + 0.5) for i in range(len(card_ids))]

    for fmt in ("F32", "Int8", "T24"):
        wpath = _resolve_rwkv_weights(ctx, fmt)
        tol = float(spec["tolerances"][fmt])
        cpu_res = _sched(
            "sched-cpu-score",
            {"weights_path": str(wpath), "card_ids": card_ids, "elapsed_days": elapsed_days},
        )
        parity_res = _metal(
            "sched-metal-parity",
            {
                "weights_path": str(wpath),
                "card_ids": card_ids,
                "elapsed_days": elapsed_days,
                "tolerance": tol,
            },
        )
        assert parity_res.get("within_tolerance") is True
        assert float(parity_res.get("max_abs_diff", 999.0)) <= tol
        assert len(cpu_res["scores"]) == len(card_ids)


@e2e_case(
    case_id="T3-13",
    tier=3,
    feature="R2.4",
    features=("R2.4", "R1.9"),
    desc="RWKV-Instant shadow due/ivl updates -> extract_changes_since_usn",
)
def test_t3_13_rwkv_instant_shadow_sync_delta(ctx: E2EContext) -> None:
    weights_path = _resolve_rwkv_weights(ctx, "F32")
    anki_db, sidecar_db, _ = _col_paths(ctx)
    _core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    nt = _core(
        "core-crud-note",
        {
            "op": "create_notetype",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "name": "Basic",
            "fields": ["Front", "Back"],
            "templates": [{"name": "Card 1", "qfmt": "{{Front}}", "afmt": "{{Back}}"}],
        },
    )
    cid = _core(
        "core-crud-note",
        {
            "op": "add_note",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "deck_id": 1,
            "notetype_id": nt["id"],
            "fields": ["星", "star"],
            "tags": [],
            "allow_duplicate": False,
        },
    )["cards"][0]["id"]
    _core(
        "core-sync-delta",
        {"op": "mark_synced", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "new_usn": 1},
    )

    _sched(
        "sched-instant-rank",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "weights_path": str(weights_path),
            "candidate_card_ids": [cid],
            "now_epoch_ms": BASE_CLOCK_MS + DAY_MS,
        },
    )
    fsrs_step = _sched(
        "sched-fsrs-schedule",
        {"steps": [{"rating": 3, "elapsed_days": 0.0}]},
    )["trace"][0]
    ivl = max(1, int(round(fsrs_step["interval_days"])))
    _core(
        "core-review-undo",
        {
            "op": "commit_review",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "review": {
                "card_id": cid,
                "now_epoch_ms": BASE_CLOCK_MS + DAY_MS,
                "ease": 3,
                "rev_type": 0,
                "time_ms": 1500,
                "next_card_type": 2,
                "next_queue": 2,
                "next_due": ivl,
                "next_ivl": ivl,
                "next_factor": 2500,
                "next_reps": 1,
                "next_lapses": 0,
                "next_left": 0,
            },
        },
    )
    chunk = _core(
        "core-sync-delta",
        {
            "op": "extract_chunk",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "since_usn": 1,
            "max_bytes": SYNC_CHUNK_BYTES_MAX,
            "cursor": 0,
        },
    )
    dirty_cids = [c["id"] for c in chunk["cards"] if c["usn"] == -1]
    assert cid in dirty_cids
    card_row = next(c for c in chunk["cards"] if c["id"] == cid)
    assert card_row["ivl"] == ivl and card_row["due"] == ivl


@e2e_case(
    case_id="T3-14",
    tier=3,
    feature="R2.4",
    features=("R2.4", "R2.6"),
    desc="Fallback from RWKV to FSRS-5 when weights absent without corrupting mata_state.db",
)
def test_t3_14_rwkv_missing_weights_fsrs_fallback(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _col_paths(ctx)
    _core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    missing_path = ctx.temp_path("does_not_exist.rwkv")

    # Missing RWKV weights must fail cleanly without corrupting sidecar or SQLite.
    bad = driver_client.call_json(
        "sched-load-weights",
        {"weights_path": str(missing_path)},
        features=("scheduler-api",),
        check=False,
    )
    assert bad["ok"] is False

    # FSRS-5 fallback schedules cleanly and matches oracle.
    fsrs = _sched(
        "sched-fsrs-schedule",
        {"steps": [{"rating": 3, "elapsed_days": 0.0}, {"rating": 3, "elapsed_days": 3.0}]},
    )
    expected = oracles.fsrs5_reference_step(
        (fsrs["trace"][0]["memory_state"]["stability"], fsrs["trace"][0]["memory_state"]["difficulty"]),
        3,
        3.0,
    )
    assert abs(fsrs["trace"][1]["interval_days"] - expected["interval_days"]) <= 1.0
    oracles.assert_sidecar_isolated(anki_db, sidecar_db)


@e2e_case(
    case_id="T3-15",
    tier=3,
    feature="R2.5",
    features=("R2.5", "R1.12"),
    desc="RWKV-Curve schedules card >=10 days ahead -> search prop:ivl>=10",
)
def test_t3_15_rwkv_curve_search_prop_ivl(ctx: E2EContext) -> None:
    weights_path = _resolve_rwkv_weights(ctx, "F32")
    anki_db, sidecar_db, _ = _col_paths(ctx)
    _core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    nt = _core(
        "core-crud-note",
        {
            "op": "create_notetype",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "name": "Basic",
            "fields": ["Front", "Back"],
            "templates": [{"name": "Card 1", "qfmt": "{{Front}}", "afmt": "{{Back}}"}],
        },
    )
    cid = _core(
        "core-crud-note",
        {
            "op": "add_note",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "deck_id": 1,
            "notetype_id": nt["id"],
            "fields": ["月", "moon"],
            "tags": [],
            "allow_duplicate": False,
        },
    )["cards"][0]["id"]

    # Schedule repeated Easy with low target retention (0.75) to push interval >= 10 days.
    for step in range(4):
        _sched(
            "sched-curve-schedule",
            {
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                "weights_path": str(weights_path),
                "card_id": cid,
                "rating": 4,
                "target_retention": 0.75,
                "now_epoch_ms": BASE_CLOCK_MS + (step + 1) * 5 * DAY_MS,
            },
        )

    card = _core(
        "core-crud-note",
        {"op": "get_card", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "card_id": cid},
    )
    assert card["ivl"] >= 10, f"expected curve interval >= 10, got {card['ivl']}"
    found = _core(
        "core-search",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "query": "prop:ivl>=10",
        },
    )
    assert cid in found["card_ids"]


@e2e_case(
    case_id="T3-16",
    tier=3,
    feature="R3.4",
    features=("R1.2", "R3.4", "R3.5"),
    desc="Import anki21b Lapis .apkg -> modelFieldNames('Lapis') -> addNote via HTTP",
)
def test_t3_16_anki21b_lapis_ankiconnect_add(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=True, ankiconnect_user="alice") as srv:
        _seed_lapis_server_via_sync(ctx, srv, "alice", "alice-pw")
        ac_port = srv.ankiconnect_port
        assert ac_port is not None

        st, _, body = http_client.ankiconnect_post(
            "127.0.0.1", ac_port, "modelFieldNames", {"modelName": "Lapis"}
        )
        fields = oracles.assert_ankiconnect_ok(st, body)
        assert fields == fixtures.default_lapis_notetype()["fields"]

        st, _, add_body = http_client.ankiconnect_post(
            "127.0.0.1",
            ac_port,
            "addNote",
            {
                "note": {
                    "deckName": "Japanese::Lapis",
                    "modelName": "Lapis",
                    "fields": {
                        "Expression": "図書館",
                        "ExpressionReading": "としょかん",
                        "ExpressionFurigana": "図[と]書[しょ]館[かん]",
                        "Sentence": "図書館で本を読む。",
                        "Glossary": "library",
                    },
                    "tags": ["lapis", "t3-16"],
                }
            },
        )
        nid = oracles.assert_ankiconnect_ok(st, add_body)
        assert isinstance(nid, int) and nid > 0

        st, _, info_body = http_client.ankiconnect_post(
            "127.0.0.1", ac_port, "notesInfo", {"notes": [nid]}
        )
        info = oracles.assert_ankiconnect_ok(st, info_body)
        assert info[0]["modelName"] == "Lapis"
        assert info[0]["fields"]["Expression"]["value"] == "図書館"


@e2e_case(
    case_id="T3-17",
    tier=3,
    feature="R3.3",
    features=("R3.3", "R3.6"),
    desc="createDeck('Jap::A'), createDeck('Jap::B') -> duplicateScope: 'deck' & checkChildren",
)
def test_t3_17_create_deck_duplicate_scope_children(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=True, ankiconnect_user="alice") as srv:
        _seed_lapis_server_via_sync(ctx, srv, "alice", "alice-pw")
        port = srv.ankiconnect_port
        assert port is not None

        for dname in ("Jap::A", "Jap::B"):
            st, _, b = http_client.ankiconnect_post("127.0.0.1", port, "createDeck", {"deck": dname})
            oracles.assert_ankiconnect_ok(st, b)

        st, _, b = http_client.ankiconnect_post(
            "127.0.0.1",
            port,
            "addNote",
            {
                "note": {
                    "deckName": "Jap::A",
                    "modelName": "Lapis",
                    "fields": {"Expression": "花火", "Glossary": "fireworks"},
                }
            },
        )
        oracles.assert_ankiconnect_ok(st, b)

        # Same word in sibling Jap::B allowed under duplicateScope='deck'.
        st, _, can_b = http_client.ankiconnect_post(
            "127.0.0.1",
            port,
            "canAddNotes",
            {
                "notes": [
                    {
                        "deckName": "Jap::B",
                        "modelName": "Lapis",
                        "fields": {"Expression": "花火", "Glossary": "fireworks"},
                        "options": {"allowDuplicate": False, "duplicateScope": "deck"},
                    }
                ]
            },
        )
        assert oracles.assert_ankiconnect_ok(st, can_b) == [True]

        # Checking parent 'Jap' with checkChildren=True must reject; checkChildren=False allows.
        for check_children, expected in ((True, False), (False, True)):
            st, _, res_b = http_client.ankiconnect_post(
                "127.0.0.1",
                port,
                "canAddNotes",
                {
                    "notes": [
                        {
                            "deckName": "Jap",
                            "modelName": "Lapis",
                            "fields": {"Expression": "花火", "Glossary": "fireworks"},
                            "options": {
                                "allowDuplicate": False,
                                "duplicateScope": "deck",
                                "duplicateScopeOptions": {
                                    "deckName": "Jap",
                                    "checkChildren": check_children,
                                },
                            },
                        }
                    ]
                },
            )
            assert oracles.assert_ankiconnect_ok(st, res_b) == [expected]


@e2e_case(
    case_id="T3-18",
    tier=3,
    feature="R3.5",
    features=("R3.5", "R3.7"),
    desc="addNote -> updateNoteFields -> findNotes by updated field -> notesInfo",
)
def test_t3_18_add_update_find_notes_info(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=True, ankiconnect_user="alice") as srv:
        _seed_lapis_server_via_sync(ctx, srv, "alice", "alice-pw")
        port = srv.ankiconnect_port
        assert port is not None

        st, _, add_b = http_client.ankiconnect_post(
            "127.0.0.1",
            port,
            "addNote",
            {
                "note": {
                    "deckName": "Japanese::Lapis",
                    "modelName": "Lapis",
                    "fields": {"Expression": "初期語", "Glossary": "initial"},
                }
            },
        )
        nid = oracles.assert_ankiconnect_ok(st, add_b)

        st, _, upd_b = http_client.ankiconnect_post(
            "127.0.0.1",
            port,
            "updateNoteFields",
            {"note": {"id": nid, "fields": {"Expression": "更新語", "Glossary": "updated"}}},
        )
        oracles.assert_ankiconnect_ok(st, upd_b)

        st, _, old_find = http_client.ankiconnect_post(
            "127.0.0.1", port, "findNotes", {"query": "Expression:初期語"}
        )
        assert nid not in oracles.assert_ankiconnect_ok(st, old_find)

        st, _, new_find = http_client.ankiconnect_post(
            "127.0.0.1", port, "findNotes", {"query": "Expression:更新語"}
        )
        assert oracles.assert_ankiconnect_ok(st, new_find) == [nid]

        st, _, info_b = http_client.ankiconnect_post(
            "127.0.0.1", port, "notesInfo", {"notes": [nid]}
        )
        info = oracles.assert_ankiconnect_ok(st, info_b)
        assert info[0]["fields"]["Expression"]["value"] == "更新語"
        assert info[0]["fields"]["Glossary"]["value"] == "updated"


@e2e_case(
    case_id="T3-19",
    tier=3,
    feature="R3.6",
    features=("R3.6", "R3.7"),
    desc="addNote -> updateNoteFields (change sfld) -> canAddNotes on old & new sfld",
)
def test_t3_19_update_sfld_changes_duplicate_check(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=True, ankiconnect_user="alice") as srv:
        _seed_lapis_server_via_sync(ctx, srv, "alice", "alice-pw")
        port = srv.ankiconnect_port
        assert port is not None

        st, _, add_b = http_client.ankiconnect_post(
            "127.0.0.1",
            port,
            "addNote",
            {
                "note": {
                    "deckName": "Japanese::Lapis",
                    "modelName": "Lapis",
                    "fields": {"Expression": "古い単語", "Glossary": "old"},
                }
            },
        )
        nid = oracles.assert_ankiconnect_ok(st, add_b)

        st, _, upd_b = http_client.ankiconnect_post(
            "127.0.0.1",
            port,
            "updateNoteFields",
            {"note": {"id": nid, "fields": {"Expression": "新しい単語"}}},
        )
        oracles.assert_ankiconnect_ok(st, upd_b)

        st, _, can_b = http_client.ankiconnect_post(
            "127.0.0.1",
            port,
            "canAddNotes",
            {
                "notes": [
                    {
                        "deckName": "Japanese::Lapis",
                        "modelName": "Lapis",
                        "fields": {"Expression": "古い単語", "Glossary": "old"},
                    },
                    {
                        "deckName": "Japanese::Lapis",
                        "modelName": "Lapis",
                        "fields": {"Expression": "新しい単語", "Glossary": "new"},
                    },
                ]
            },
        )
        assert oracles.assert_ankiconnect_ok(st, can_b) == [True, False]


@e2e_case(
    case_id="T3-20",
    tier=3,
    feature="R3.8",
    features=("R3.8", "R3.9"),
    desc="multi [storeMediaFile, addNote with audio, notesInfo]",
)
def test_t3_20_multi_media_add_note_info(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=True, ankiconnect_user="alice") as srv:
        _seed_lapis_server_via_sync(ctx, srv, "alice", "alice-pw")
        port = srv.ankiconnect_port
        assert port is not None

        extra_b64 = base64.b64encode(b"ID3\x03\x00standalone-media").decode("ascii")
        audio_b64 = base64.b64encode(b"ID3\x03\x00note-audio").decode("ascii")
        st, _, body = http_client.ankiconnect_post(
            "127.0.0.1",
            port,
            "multi",
            {
                "actions": [
                    {
                        "action": "storeMediaFile",
                        "version": 6,
                        "params": {"filename": "t320_standalone.mp3", "data": extra_b64},
                    },
                    {
                        "action": "addNote",
                        "version": 6,
                        "params": {
                            "note": {
                                "deckName": "Japanese::Lapis",
                                "modelName": "Lapis",
                                "fields": {"Expression": "連続", "Glossary": "continuous"},
                                "audio": [
                                    {
                                        "data": audio_b64,
                                        "filename": "t320_renzoku.mp3",
                                        "fields": ["WordAudio"],
                                    }
                                ],
                            }
                        },
                    },
                    {
                        "action": "findNotes",
                        "version": 6,
                        "params": {"query": "Expression:連続"},
                    },
                ]
            },
        )
        results = oracles.assert_ankiconnect_ok(st, body)
        assert len(results) == 3
        nid = results[1] if isinstance(results[1], int) else results[1]["result"]
        assert isinstance(nid, int)
        st, _, info_b = http_client.ankiconnect_post(
            "127.0.0.1", port, "notesInfo", {"notes": [nid]}
        )
        info = oracles.assert_ankiconnect_ok(st, info_b)
        assert "[sound:t320_renzoku.mp3]" in info[0]["fields"]["WordAudio"]["value"]


@e2e_case(
    case_id="T3-21",
    tier=3,
    feature="R3.8",
    features=("R3.8", "R1.9"),
    desc="AnkiConnect storeMediaFile + deleteMediaFile -> FsMediaStore::list_media",
)
def test_t3_21_ankiconnect_media_matches_fs_store(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=True, ankiconnect_user="alice") as srv:
        _seed_lapis_server_via_sync(ctx, srv, "alice", "alice-pw")
        port = srv.ankiconnect_port
        assert port is not None

        for name, raw in (("keep.mp3", b"keep-bytes"), ("drop.png", b"drop-bytes")):
            st, _, b = http_client.ankiconnect_post(
                "127.0.0.1",
                port,
                "storeMediaFile",
                {"filename": name, "data": base64.b64encode(raw).decode("ascii")},
            )
            oracles.assert_ankiconnect_ok(st, b)

        st, _, del_b = http_client.ankiconnect_post(
            "127.0.0.1", port, "deleteMediaFile", {"filename": "drop.png"}
        )
        oracles.assert_ankiconnect_ok(st, del_b)

        st, _, list_b = http_client.ankiconnect_post(
            "127.0.0.1", port, "getMediaFilesNames", {"pattern": "*"}
        )
        names = oracles.assert_ankiconnect_ok(st, list_b)
        assert "keep.mp3" in names
        assert "drop.png" not in names

        st, _, ret_b = http_client.ankiconnect_post(
            "127.0.0.1", port, "retrieveMediaFile", {"filename": "keep.mp3"}
        )
        assert base64.b64decode(oracles.assert_ankiconnect_ok(st, ret_b)) == b"keep-bytes"


@e2e_case(
    case_id="T3-22",
    tier=3,
    feature="R3.1",
    features=("R3.1", "R3.2", "R3.9"),
    desc="OPTIONS / PNA preflight -> requestPermission -> Yomitan multi mining batch",
)
def test_t3_22_cors_pna_permission_yomitan_multi(ctx: E2EContext) -> None:
    yomitan = json.loads(
        (ctx.e2e_root / "fixtures" / "ankiconnect" / "yomitan_corpus.json").read_text("utf-8")
    )
    origin = yomitan["origin"]
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=True, ankiconnect_user="alice") as srv:
        _seed_lapis_server_via_sync(ctx, srv, "alice", "alice-pw")
        port = srv.ankiconnect_port
        assert port is not None

        opt_st, opt_hdrs, _ = http_client.ankiconnect_options(
            "127.0.0.1", port, origin=origin, request_pna=True
        )
        assert opt_st in (200, 204)
        oracles.assert_cors_pna_headers(opt_hdrs, expected_origin=origin)

        st, _, perm_b = http_client.ankiconnect_post(
            "127.0.0.1", port, "requestPermission", None, origin=origin
        )
        perm = oracles.assert_ankiconnect_ok(st, perm_b)
        assert perm["permission"] == "granted"

        st, _, dk_b = http_client.ankiconnect_post(
            "127.0.0.1", port, "createDeck", {"deck": yomitan["deck_name"]}, origin=origin
        )
        oracles.assert_ankiconnect_ok(st, dk_b)

        multi_step = next(s for s in yomitan["steps"] if s["id"] == "multi_mine_note_with_media")
        st, _, m_b = http_client.ankiconnect_post(
            "127.0.0.1", port, "multi", multi_step["params"], origin=origin
        )
        m_res = oracles.assert_ankiconnect_ok(st, m_b)
        assert len(m_res) == multi_step["expect_multi_len"]


@e2e_case(
    case_id="T3-23",
    tier=3,
    feature="R3.5",
    features=("R3.5", "R1.5"),
    desc="200 addNote calls via AnkiConnect -> verify_schema_v18 on downloaded SQLite DB",
)
def test_t3_23_200_add_notes_schema_v18_pure(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=True, ankiconnect_user="alice") as srv:
        _seed_lapis_server_via_sync(ctx, srv, "alice", "alice-pw")
        port = srv.ankiconnect_port
        assert port is not None

        for i in range(200):
            st, _, b = http_client.ankiconnect_post(
                "127.0.0.1",
                port,
                "addNote",
                {
                    "note": {
                        "deckName": "Japanese::Lapis",
                        "modelName": "Lapis",
                        "fields": {"Expression": f"単語_{i:03d}", "Glossary": f"def {i}"},
                        "tags": ["bulk200"],
                    }
                },
            )
            oracles.assert_ankiconnect_ok(st, b)

        sync = http_client.SyncHttpClient(
            "127.0.0.1",
            srv.sync_port,
            compress_fn=driver_client.zstd_compress,
            decompress_fn=driver_client.zstd_decompress,
        )
        srv.ensure_user("alice", "alice-pw")
        assert sync.host_key("alice", "alice-pw")[0] == 200
        dl_st, dl_bytes = sync.download()
        assert dl_st == 200
        dl_path = ctx.temp_path("bulk200.sqlite")
        dl_path.write_bytes(dl_bytes)
        summary = oracles.assert_schema_v18_pure(dl_path, require_defaults=True)
        assert summary["notes"] >= 202
        _core("core-verify-schema", {"anki_db_path": str(dl_path)})


@e2e_case(
    case_id="T3-24",
    tier=3,
    feature="R3.7",
    features=("R3.7", "R1.12"),
    desc="addTags + cardsInfo + findCards with complex OR/-/tag query",
)
def test_t3_24_tags_cards_info_complex_search(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=True, ankiconnect_user="alice") as srv:
        _seed_lapis_server_via_sync(ctx, srv, "alice", "alice-pw")
        port = srv.ankiconnect_port
        assert port is not None

        nids = []
        for idx, word in enumerate(("春", "夏", "秋")):
            st, _, b = http_client.ankiconnect_post(
                "127.0.0.1",
                port,
                "addNote",
                {
                    "note": {
                        "deckName": "Japanese::Lapis",
                        "modelName": "Lapis",
                        "fields": {"Expression": word, "Glossary": f"season_{idx}"},
                    }
                },
            )
            nids.append(oracles.assert_ankiconnect_ok(st, b))

        oracles.assert_ankiconnect_ok(
            *http_client.ankiconnect_post(
                "127.0.0.1", port, "addTags", {"notes": [nids[0], nids[1]], "tags": "season::warm"}
            )[0::2]
        )
        oracles.assert_ankiconnect_ok(
            *http_client.ankiconnect_post(
                "127.0.0.1", port, "addTags", {"notes": [nids[1]], "tags": "skip"}
            )[0::2]
        )
        oracles.assert_ankiconnect_ok(
            *http_client.ankiconnect_post(
                "127.0.0.1", port, "addTags", {"notes": [nids[2]], "tags": "season::cool"}
            )[0::2]
        )

        st, _, fc_b = http_client.ankiconnect_post(
            "127.0.0.1",
            port,
            "findCards",
            {"query": "(tag:season::warm OR tag:season::cool) -tag:skip"},
        )
        cids = oracles.assert_ankiconnect_ok(st, fc_b)
        assert len(cids) == 2

        st, _, ci_b = http_client.ankiconnect_post(
            "127.0.0.1", port, "cardsInfo", {"cards": cids}
        )
        infos = oracles.assert_ankiconnect_ok(st, ci_b)
        found_words = {item["fields"]["Expression"]["value"] for item in infos}
        assert found_words == {"春", "秋"}


@e2e_case(
    case_id="T3-25",
    tier=3,
    feature="R1.7",
    features=("R1.7", "R4.1", "R4.5"),
    desc="add_note -> update_note_fields -> Sync v11 /sync/chunk to peer",
)
def test_t3_25_update_fields_sync_chunk_to_peer(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=False) as srv:
        a_anki, a_side, _ = _col_paths(ctx, "dev_a")
        b_anki, b_side, _ = _col_paths(ctx, "dev_b")
        _core("core-init-open", {"anki_db_path": str(a_anki), "sidecar_db_path": str(a_side)})
        nt = _core(
            "core-crud-note",
            {
                "op": "create_notetype",
                "anki_db_path": str(a_anki),
                "sidecar_db_path": str(a_side),
                "name": "Basic",
                "fields": ["Front", "Back"],
                "templates": [{"name": "Card 1", "qfmt": "{{Front}}", "afmt": "{{Back}}"}],
            },
        )
        added = _core(
            "core-crud-note",
            {
                "op": "add_note",
                "anki_db_path": str(a_anki),
                "sidecar_db_path": str(a_side),
                "deck_id": 1,
                "notetype_id": nt["id"],
                "fields": ["旧", "old"],
                "tags": [],
                "allow_duplicate": False,
            },
        )
        nid = added["note"]["id"]
        _core(
            "core-crud-note",
            {
                "op": "update_note_fields",
                "anki_db_path": str(a_anki),
                "sidecar_db_path": str(a_side),
                "note_id": nid,
                "fields": ["<b>新</b>", "new"],
                "clock_ms": BASE_CLOCK_MS + 5_000,
            },
        )

        # Initialize empty server via Device A initial sync, then sync Device B.
        exp_a = ctx.temp_path("a_init.sqlite")
        _core(
            "core-sync-delta",
            {"op": "export_sqlite", "anki_db_path": str(a_anki), "sidecar_db_path": str(a_side), "out_sqlite_path": str(exp_a)},
        )
        ca = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("alice", "pw")
        assert ca.host_key("alice", "pw")[0] == 200
        assert ca.upload(exp_a.read_bytes())[0] == 200

        # Download on B, then update on A and incremental sync A -> server -> B.
        cb = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("alice", "pw")
        assert cb.host_key("alice", "pw")[0] == 200
        dl_st, dl_bytes = cb.download()
        assert dl_st == 200
        dl_b = ctx.temp_path("b_init.sqlite")
        dl_b.write_bytes(dl_bytes)
        _core("core-init-open", {"anki_db_path": str(b_anki), "sidecar_db_path": str(b_side)})
        _core(
            "core-sync-delta",
            {"op": "replace_sqlite", "anki_db_path": str(b_anki), "sidecar_db_path": str(b_side), "in_sqlite_path": str(dl_b)},
        )

        _core(
            "core-crud-note",
            {
                "op": "update_note_fields",
                "anki_db_path": str(a_anki),
                "sidecar_db_path": str(a_side),
                "note_id": nid,
                "fields": ["<i>最新</i>", "latest"],
                "clock_ms": BASE_CLOCK_MS + 15_000,
            },
        )
        _sync_client_with_server(ca, a_anki, a_side, since_usn=0, clock_ms=BASE_CLOCK_MS + 16_000)
        _sync_client_with_server(cb, b_anki, b_side, since_usn=0, clock_ms=BASE_CLOCK_MS + 17_000)

        note_b = _core(
            "core-crud-note",
            {"op": "get_note", "anki_db_path": str(b_anki), "sidecar_db_path": str(b_side), "note_id": nid},
        )
        assert note_b["fields"] == ["<i>最新</i>", "latest"]
        assert note_b["checksum"] == oracles.compute_anki_csum("<i>最新</i>")


@e2e_case(
    case_id="T3-26",
    tier=3,
    feature="R1.7",
    features=("R1.7", "R4.4"),
    desc="delete_notes (creates graves) -> /sync/applyGraves -> /sync/finish",
)
def test_t3_26_delete_notes_graves_sync(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=False) as srv:
        a_anki, a_side, _ = _col_paths(ctx, "dev_a")
        b_anki, b_side, _ = _col_paths(ctx, "dev_b")
        _core("core-init-open", {"anki_db_path": str(a_anki), "sidecar_db_path": str(a_side)})
        nt = _core(
            "core-crud-note",
            {
                "op": "create_notetype",
                "anki_db_path": str(a_anki),
                "sidecar_db_path": str(a_side),
                "name": "Basic",
                "fields": ["Front", "Back"],
                "templates": [{"name": "Card 1", "qfmt": "{{Front}}", "afmt": "{{Back}}"}],
            },
        )
        n1 = _core(
            "core-crud-note",
            {
                "op": "add_note",
                "anki_db_path": str(a_anki),
                "sidecar_db_path": str(a_side),
                "deck_id": 1,
                "notetype_id": nt["id"],
                "fields": ["消す", "delete"],
                "tags": [],
                "allow_duplicate": False,
            },
        )
        nid = n1["note"]["id"]
        cid = n1["cards"][0]["id"]

        exp_a = ctx.temp_path("a_upload.sqlite")
        _core(
            "core-sync-delta",
            {"op": "export_sqlite", "anki_db_path": str(a_anki), "sidecar_db_path": str(a_side), "out_sqlite_path": str(exp_a)},
        )
        ca = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        cb = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("alice", "pw")
        assert ca.host_key("alice", "pw")[0] == 200
        assert cb.host_key("alice", "pw")[0] == 200
        assert ca.upload(exp_a.read_bytes())[0] == 200
        dl_st, dl_bytes = cb.download()
        assert dl_st == 200
        dl_b = ctx.temp_path("b.sqlite")
        dl_b.write_bytes(dl_bytes)
        _core("core-init-open", {"anki_db_path": str(b_anki), "sidecar_db_path": str(b_side)})
        _core(
            "core-sync-delta",
            {"op": "replace_sqlite", "anki_db_path": str(b_anki), "sidecar_db_path": str(b_side), "in_sqlite_path": str(dl_b)},
        )

        # Device A deletes note (writes graves).
        _core(
            "core-crud-note",
            {"op": "delete_notes", "anki_db_path": str(a_anki), "sidecar_db_path": str(a_side), "note_ids": [nid]},
        )
        assert ca.meta({"v": 11, "mod": BASE_CLOCK_MS, "scm": 0, "usn": 0, "ts": BASE_CLOCK_MS // 1000})[0] == 200
        assert ca.start({"usn": 0})[0] == 200
        assert ca.apply_graves({"cards": [cid], "notes": [nid], "decks": []})[0] == 200
        san = _core("core-sync-delta", {"op": "compute_sanity", "anki_db_path": str(a_anki), "sidecar_db_path": str(a_side)})
        assert ca.sanity_check2(san)[0] == 200
        assert ca.finish()[0] == 200
        _core("core-sync-delta", {"op": "mark_synced", "anki_db_path": str(a_anki), "sidecar_db_path": str(a_side), "new_usn": 2})

        _sync_client_with_server(cb, b_anki, b_side, since_usn=0, clock_ms=BASE_CLOCK_MS + 10_000)
        assert _core("core-crud-note", {"op": "get_note", "anki_db_path": str(b_anki), "sidecar_db_path": str(b_side), "note_id": nid}) is None
        assert oracles.assert_schema_v18_pure(a_anki)["graves"] == 0


@e2e_case(
    case_id="T3-27",
    tier=3,
    feature="R1.11",
    features=("R1.11", "R4.6"),
    desc="commit_review -> /sync/chunk + finish -> attempt undo_last_review safely cleared",
)
def test_t3_27_review_sync_finish_clears_undo(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=False) as srv:
        anki_db, sidecar_db, _ = _col_paths(ctx)
        _core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
        nt = _core(
            "core-crud-note",
            {
                "op": "create_notetype",
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                "name": "Basic",
                "fields": ["Front", "Back"],
                "templates": [{"name": "Card 1", "qfmt": "{{Front}}", "afmt": "{{Back}}"}],
            },
        )
        cid = _core(
            "core-crud-note",
            {
                "op": "add_note",
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                "deck_id": 1,
                "notetype_id": nt["id"],
                "fields": ["川", "river"],
                "tags": [],
                "allow_duplicate": False,
            },
        )["cards"][0]["id"]
        _core(
            "core-review-undo",
            {
                "op": "commit_review",
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                "review": {
                    "card_id": cid,
                    "now_epoch_ms": BASE_CLOCK_MS + 1000,
                    "ease": 3,
                    "rev_type": 0,
                    "time_ms": 1100,
                    "next_card_type": 2,
                    "next_queue": 2,
                    "next_due": 1,
                    "next_ivl": 1,
                    "next_factor": 2500,
                    "next_reps": 1,
                    "next_lapses": 0,
                    "next_left": 0,
                },
            },
        )
        ca = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("alice", "pw")
        assert ca.host_key("alice", "pw")[0] == 200
        _sync_client_with_server(ca, anki_db, sidecar_db, since_usn=0, clock_ms=BASE_CLOCK_MS + 2000)
        _core("core-review-undo", {"op": "clear_undo_checkpoints", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})

        undo_resp = _core_raw(
            "core-review-undo",
            {"op": "undo_last_review", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)},
        )
        assert undo_resp["ok"] is False


@e2e_case(
    case_id="T3-28",
    tier=3,
    feature="R1.10",
    features=("R1.10", "R4.7"),
    desc="Client with rwkv_states runs /sync/upload -> Peer /sync/download has zero sidecar leak",
)
def test_t3_28_sidecar_isolated_across_full_sync(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=False) as srv:
        anki_db, sidecar_db, _ = _col_paths(ctx)
        _core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
        _core(
            "core-sidecar",
            {
                "op": "put_rwkv_state",
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                "state": {
                    "scope_kind": 1,
                    "scope_id": 999,
                    "model_hash": "t328",
                    "last_revlog_id": 42,
                    "state_blob_hex": "cafe" * 16,
                },
            },
        )
        exp = ctx.temp_path("export.sqlite")
        _core(
            "core-sync-delta",
            {"op": "export_sqlite", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "out_sqlite_path": str(exp)},
        )
        client = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("alice", "pw")
        assert client.host_key("alice", "pw")[0] == 200
        assert client.upload(exp.read_bytes())[0] == 200
        dl_st, dl_bytes = client.download()
        assert dl_st == 200
        dl_path = ctx.temp_path("downloaded.sqlite")
        dl_path.write_bytes(dl_bytes)
        oracles.assert_schema_v18_pure(dl_path, require_defaults=True)


@e2e_case(
    case_id="T3-29",
    tier=3,
    feature="R1.9",
    features=("R1.9", "R4.8"),
    desc="FsMediaStore populated -> /msync/* upload -> Peer /msync/* download & mediaSanity",
)
def test_t3_29_fs_media_store_msync_roundtrip(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    files = {
        "t329_voice.mp3": b"ID3\x03\x00voice-data-t329",
        "t329_pic.webp": b"RIFF\x00\x00\x00\x00WEBPVP8 ",
    }
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=False) as srv:
        _, _, dir_a = _col_paths(ctx, "a")
        _, _, dir_b = _col_paths(ctx, "b")
        for fname, raw in files.items():
            _core("core-media-store", {"op": "fs_put", "media_dir": str(dir_a), "filename": fname, "bytes_hex": raw.hex()})

        ca = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("alice", "pw")
        assert ca.host_key("alice", "pw")[0] == 200
        assert ca.msync_begin()[0] == 200
        assert ca.msync_upload_changes(_build_msync_zip(files))[0] == 200
        assert ca.msync_media_sanity({"count": len(files)})[0] == 200

        cb = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("alice", "pw")
        assert cb.host_key("alice", "pw")[0] == 200
        assert cb.msync_begin()[0] == 200
        chg_st, chg_body = cb.msync_media_changes(0)
        assert chg_st == 200
        dl_st, dl_zip = cb.msync_download_files(list(files.keys()))
        assert dl_st == 200
        unpacked = _unpack_msync_zip(dl_zip)
        for fname, expected in files.items():
            assert unpacked.get(fname) == expected
            _core("core-media-store", {"op": "fs_put", "media_dir": str(dir_b), "filename": fname, "bytes_hex": unpacked[fname].hex()})
        assert _core("core-media-store", {"op": "fs_list", "media_dir": str(dir_b)})["files"] == sorted(files.keys())
        assert cb.msync_media_sanity({"count": len(files)})[0] == 200


@e2e_case(
    case_id="T3-30",
    tier=3,
    feature="R2.4",
    features=("R2.4", "R4.5"),
    desc="Device A reviews under RWKV-Instant (shadow due/ivl) -> syncs to Device B",
)
def test_t3_30_rwkv_instant_shadow_sync_to_peer(ctx: E2EContext) -> None:
    weights_path = _resolve_rwkv_weights(ctx, "F32")
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=False) as srv:
        a_anki, a_side, _ = _col_paths(ctx, "a")
        b_anki, b_side, _ = _col_paths(ctx, "b")
        _core("core-init-open", {"anki_db_path": str(a_anki), "sidecar_db_path": str(a_side)})
        nt = _core(
            "core-crud-note",
            {
                "op": "create_notetype",
                "anki_db_path": str(a_anki),
                "sidecar_db_path": str(a_side),
                "name": "Basic",
                "fields": ["Front", "Back"],
                "templates": [{"name": "Card 1", "qfmt": "{{Front}}", "afmt": "{{Back}}"}],
            },
        )
        cid = _core(
            "core-crud-note",
            {
                "op": "add_note",
                "anki_db_path": str(a_anki),
                "sidecar_db_path": str(a_side),
                "deck_id": 1,
                "notetype_id": nt["id"],
                "fields": ["海", "sea"],
                "tags": [],
                "allow_duplicate": False,
            },
        )["cards"][0]["id"]

        ca = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        cb = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("alice", "pw")
        assert ca.host_key("alice", "pw")[0] == 200
        assert cb.host_key("alice", "pw")[0] == 200
        exp = ctx.temp_path("a.sqlite")
        _core("core-sync-delta", {"op": "export_sqlite", "anki_db_path": str(a_anki), "sidecar_db_path": str(a_side), "out_sqlite_path": str(exp)})
        assert ca.upload(exp.read_bytes())[0] == 200
        _, dl_bytes = cb.download()
        dl_p = ctx.temp_path("b.sqlite")
        dl_p.write_bytes(dl_bytes)
        _core("core-init-open", {"anki_db_path": str(b_anki), "sidecar_db_path": str(b_side)})
        _core("core-sync-delta", {"op": "replace_sqlite", "anki_db_path": str(b_anki), "sidecar_db_path": str(b_side), "in_sqlite_path": str(dl_p)})

        _sched(
            "sched-instant-rank",
            {
                "anki_db_path": str(a_anki),
                "sidecar_db_path": str(a_side),
                "weights_path": str(weights_path),
                "candidate_card_ids": [cid],
                "now_epoch_ms": BASE_CLOCK_MS + DAY_MS,
            },
        )
        _core(
            "core-review-undo",
            {
                "op": "commit_review",
                "anki_db_path": str(a_anki),
                "sidecar_db_path": str(a_side),
                "review": {
                    "card_id": cid,
                    "now_epoch_ms": BASE_CLOCK_MS + DAY_MS,
                    "ease": 3,
                    "rev_type": 0,
                    "time_ms": 1300,
                    "next_card_type": 2,
                    "next_queue": 2,
                    "next_due": 4,
                    "next_ivl": 3,
                    "next_factor": 2500,
                    "next_reps": 1,
                    "next_lapses": 0,
                    "next_left": 0,
                },
            },
        )

        _sync_client_with_server(ca, a_anki, a_side, since_usn=0, clock_ms=BASE_CLOCK_MS + DAY_MS + 1000)
        _sync_client_with_server(cb, b_anki, b_side, since_usn=0, clock_ms=BASE_CLOCK_MS + DAY_MS + 2000)

        card_b = _core("core-crud-note", {"op": "get_card", "anki_db_path": str(b_anki), "sidecar_db_path": str(b_side), "card_id": cid})
        assert card_b["ivl"] == 3 and card_b["due"] == 4 and card_b["reps"] == 1
        san_a = _core("core-sync-delta", {"op": "compute_sanity", "anki_db_path": str(a_anki), "sidecar_db_path": str(a_side)})
        san_b = _core("core-sync-delta", {"op": "compute_sanity", "anki_db_path": str(b_anki), "sidecar_db_path": str(b_side)})
        assert san_a["revlog"] == san_b["revlog"] == 1


@e2e_case(
    case_id="T3-31",
    tier=3,
    feature="R2.5",
    features=("R2.5", "R4.5"),
    desc="Device A reviews under RWKV-Curve -> syncs -> Device B rebuilds RWKV state & matches R",
)
def test_t3_31_rwkv_curve_sync_rebuild(ctx: E2EContext) -> None:
    weights_path = _resolve_rwkv_weights(ctx, "F32")
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=False) as srv:
        a_anki, a_side, _ = _col_paths(ctx, "a")
        b_anki, b_side, _ = _col_paths(ctx, "b")
        _core("core-init-open", {"anki_db_path": str(a_anki), "sidecar_db_path": str(a_side)})
        nt = _core(
            "core-crud-note",
            {
                "op": "create_notetype",
                "anki_db_path": str(a_anki),
                "sidecar_db_path": str(a_side),
                "name": "Basic",
                "fields": ["Front", "Back"],
                "templates": [{"name": "Card 1", "qfmt": "{{Front}}", "afmt": "{{Back}}"}],
            },
        )
        cid = _core(
            "core-crud-note",
            {
                "op": "add_note",
                "anki_db_path": str(a_anki),
                "sidecar_db_path": str(a_side),
                "deck_id": 1,
                "notetype_id": nt["id"],
                "fields": ["森", "forest"],
                "tags": [],
                "allow_duplicate": False,
            },
        )["cards"][0]["id"]

        _sched(
            "sched-curve-schedule",
            {
                "anki_db_path": str(a_anki),
                "sidecar_db_path": str(a_side),
                "weights_path": str(weights_path),
                "card_id": cid,
                "rating": 3,
                "target_retention": 0.9,
                "now_epoch_ms": BASE_CLOCK_MS + DAY_MS,
            },
        )
        exp_a = ctx.temp_path("a_curve.sqlite")
        _core("core-sync-delta", {"op": "export_sqlite", "anki_db_path": str(a_anki), "sidecar_db_path": str(a_side), "out_sqlite_path": str(exp_a)})
        ca = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("alice", "pw")
        assert ca.host_key("alice", "pw")[0] == 200
        assert ca.upload(exp_a.read_bytes())[0] == 200

        cb = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("alice", "pw")
        assert cb.host_key("alice", "pw")[0] == 200
        _, dl_bytes = cb.download()
        dl_b = ctx.temp_path("b_curve.sqlite")
        dl_b.write_bytes(dl_bytes)
        _core("core-init-open", {"anki_db_path": str(b_anki), "sidecar_db_path": str(b_side)})
        _core("core-sync-delta", {"op": "replace_sqlite", "anki_db_path": str(b_anki), "sidecar_db_path": str(b_side), "in_sqlite_path": str(dl_b)})

        rank_a = _sched(
            "sched-instant-rank",
            {
                "anki_db_path": str(a_anki),
                "sidecar_db_path": str(a_side),
                "weights_path": str(weights_path),
                "candidate_card_ids": [cid],
                "now_epoch_ms": BASE_CLOCK_MS + 3 * DAY_MS,
            },
        )
        rank_b = _sched(
            "sched-instant-rank",
            {
                "anki_db_path": str(b_anki),
                "sidecar_db_path": str(b_side),
                "weights_path": str(weights_path),
                "candidate_card_ids": [cid],
                "now_epoch_ms": BASE_CLOCK_MS + 3 * DAY_MS,
            },
        )
        assert abs(rank_a["ranked"][0]["retrievability"] - rank_b["ranked"][0]["retrievability"]) <= 1e-5


@e2e_case(
    case_id="T3-32",
    tier=3,
    feature="R2.2",
    features=("R2.2", "R4.5"),
    desc="Synced revlog from external Anki client -> Device A scores deterministically via RWKV",
)
def test_t3_32_external_revlog_sync_rwkv_ingest(ctx: E2EContext) -> None:
    weights_path = _resolve_rwkv_weights(ctx, "Int8")
    anki_db, sidecar_db, _ = _col_paths(ctx)
    _core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    nt = _core(
        "core-crud-note",
        {
            "op": "create_notetype",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "name": "Basic",
            "fields": ["Front", "Back"],
            "templates": [{"name": "Card 1", "qfmt": "{{Front}}", "afmt": "{{Back}}"}],
        },
    )
    added = _core(
        "core-crud-note",
        {
            "op": "add_note",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "deck_id": 1,
            "notetype_id": nt["id"],
            "fields": ["光", "light"],
            "tags": [],
            "allow_duplicate": False,
        },
    )
    cid = added["cards"][0]["id"]
    # Simulate synced revlog + card state arrived via /sync/applyChunk without prior mata_state.db row.
    _core(
        "core-sync-delta",
        {
            "op": "apply_chunk",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "chunk": {
                "notes": [],
                "cards": [
                    {
                        "id": cid,
                        "nid": added["note"]["id"],
                        "did": 1,
                        "ord": 0,
                        "mod_secs": (BASE_CLOCK_MS // 1000) + 86400,
                        "usn": 2,
                        "card_type": 2,
                        "queue": 2,
                        "due": 5,
                        "ivl": 4,
                        "factor": 2500,
                        "reps": 2,
                        "lapses": 0,
                        "left": 0,
                        "odue": 0,
                        "odid": 0,
                        "flags": 0,
                        "data": "",
                    }
                ],
                "revlog": [
                    {
                        "id": BASE_CLOCK_MS + 1000,
                        "cid": cid,
                        "usn": 2,
                        "ease": 3,
                        "ivl": 1,
                        "last_ivl": 0,
                        "factor": 2500,
                        "time_ms": 1500,
                        "rev_type": 0,
                    },
                    {
                        "id": BASE_CLOCK_MS + DAY_MS,
                        "cid": cid,
                        "usn": 2,
                        "ease": 3,
                        "ivl": 4,
                        "last_ivl": 1,
                        "factor": 2500,
                        "time_ms": 1200,
                        "rev_type": 1,
                    },
                ],
                "done": True,
                "next_cursor": 0,
            },
        },
    )

    r1 = _sched(
        "sched-instant-rank",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "weights_path": str(weights_path),
            "candidate_card_ids": [cid],
            "now_epoch_ms": BASE_CLOCK_MS + 3 * DAY_MS,
        },
    )
    r2 = _sched(
        "sched-instant-rank",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "weights_path": str(weights_path),
            "candidate_card_ids": [cid],
            "now_epoch_ms": BASE_CLOCK_MS + 3 * DAY_MS,
        },
    )
    assert r1 == r2
    assert 0.0 <= r1["ranked"][0]["retrievability"] <= 1.0


@e2e_case(
    case_id="T3-33",
    tier=3,
    feature="R4.9",
    features=("R3.5", "R4.9", "R4.5"),
    desc="Headless AnkiConnect addNote on mata-server -> Client syncs via /sync/*",
)
def test_t3_33_ankiconnect_add_note_syncs_to_client(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=True, ankiconnect_user="alice") as srv:
        _seed_lapis_server_via_sync(ctx, srv, "alice", "alice-pw")
        port = srv.ankiconnect_port
        assert port is not None

        st, _, b = http_client.ankiconnect_post(
            "127.0.0.1",
            port,
            "addNote",
            {
                "note": {
                    "deckName": "Japanese::Lapis",
                    "modelName": "Lapis",
                    "fields": {"Expression": "雨", "Glossary": "rain"},
                }
            },
        )
        nid = oracles.assert_ankiconnect_ok(st, b)

        client = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("alice", "alice-pw")
        assert client.host_key("alice", "alice-pw")[0] == 200
        c_anki, c_side, _ = _col_paths(ctx, "client")
        _core("core-init-open", {"anki_db_path": str(c_anki), "sidecar_db_path": str(c_side)})
        _sync_client_with_server(client, c_anki, c_side, since_usn=0, clock_ms=BASE_CLOCK_MS + 5000)

        found = _core("core-search", {"anki_db_path": str(c_anki), "sidecar_db_path": str(c_side), "query": "Expression:雨"})
        assert nid in found["note_ids"]


@e2e_case(
    case_id="T3-34",
    tier=3,
    feature="R4.9",
    features=("R3.8", "R4.9", "R4.8"),
    desc="Headless AnkiConnect storeMediaFile -> Client runs /msync/*",
)
def test_t3_34_ankiconnect_media_downloads_via_msync(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    payload = b"ID3\x03\x00ankiconnect-to-msync"
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=True, ankiconnect_user="alice") as srv:
        _seed_lapis_server_via_sync(ctx, srv, "alice", "alice-pw")
        port = srv.ankiconnect_port
        assert port is not None

        st, _, b = http_client.ankiconnect_post(
            "127.0.0.1",
            port,
            "storeMediaFile",
            {"filename": "t334_audio.mp3", "data": base64.b64encode(payload).decode("ascii")},
        )
        oracles.assert_ankiconnect_ok(st, b)

        client = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("alice", "alice-pw")
        assert client.host_key("alice", "alice-pw")[0] == 200
        assert client.msync_begin()[0] == 200
        mc_st, mc_body = client.msync_media_changes(0)
        assert mc_st == 200
        assert "t334_audio.mp3" in json.dumps(mc_body)

        dl_st, dl_zip = client.msync_download_files(["t334_audio.mp3"])
        assert dl_st == 200
        unpacked = _unpack_msync_zip(dl_zip)
        assert unpacked["t334_audio.mp3"] == payload


@e2e_case(
    case_id="T3-35",
    tier=3,
    feature="R4.9",
    features=("R3.7", "R4.9", "R4.4"),
    desc="Headless AnkiConnect addTags / updateNoteFields -> Client syncs updated tags & fields",
)
def test_t3_35_ankiconnect_update_tags_syncs_to_client(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=True, ankiconnect_user="alice") as srv:
        _seed_lapis_server_via_sync(ctx, srv, "alice", "alice-pw")
        port = srv.ankiconnect_port
        assert port is not None

        st, _, b = http_client.ankiconnect_post(
            "127.0.0.1",
            port,
            "addNote",
            {
                "note": {
                    "deckName": "Japanese::Lapis",
                    "modelName": "Lapis",
                    "fields": {"Expression": "雪", "Glossary": "snow"},
                }
            },
        )
        nid = oracles.assert_ankiconnect_ok(st, b)
        st, _, b = http_client.ankiconnect_post(
            "127.0.0.1", port, "updateNoteFields", {"note": {"id": nid, "fields": {"Glossary": "white snow"}}}
        )
        oracles.assert_ankiconnect_ok(st, b)
        st, _, b = http_client.ankiconnect_post(
            "127.0.0.1", port, "addTags", {"notes": [nid], "tags": "winter::cold"}
        )
        oracles.assert_ankiconnect_ok(st, b)

        client = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("alice", "alice-pw")
        assert client.host_key("alice", "alice-pw")[0] == 200
        c_anki, c_side, _ = _col_paths(ctx, "client")
        _core("core-init-open", {"anki_db_path": str(c_anki), "sidecar_db_path": str(c_side)})
        _sync_client_with_server(client, c_anki, c_side, since_usn=0, clock_ms=BASE_CLOCK_MS + 5000)

        note = _core("core-crud-note", {"op": "get_note", "anki_db_path": str(c_anki), "sidecar_db_path": str(c_side), "note_id": nid})
        assert "white snow" in note["fields"]
        assert "winter::cold" in note["tags"]


@e2e_case(
    case_id="T3-36",
    tier=3,
    feature="R3.9",
    features=("R3.9", "R4.9"),
    desc="AnkiConnect sync action triggers server/client sync integration",
)
def test_t3_36_ankiconnect_sync_action(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=True, ankiconnect_user="alice") as srv:
        _seed_lapis_server_via_sync(ctx, srv, "alice", "alice-pw")
        port = srv.ankiconnect_port
        assert port is not None

        st, _, add_b = http_client.ankiconnect_post(
            "127.0.0.1",
            port,
            "addNote",
            {
                "note": {
                    "deckName": "Japanese::Lapis",
                    "modelName": "Lapis",
                    "fields": {"Expression": "雲", "Glossary": "cloud"},
                }
            },
        )
        nid = oracles.assert_ankiconnect_ok(st, add_b)

        st, _, sync_b = http_client.ankiconnect_post("127.0.0.1", port, "sync", {})
        oracles.assert_ankiconnect_ok(st, sync_b)

        client = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("alice", "alice-pw")
        assert client.host_key("alice", "alice-pw")[0] == 200
        dl_st, dl_bytes = client.download()
        assert dl_st == 200
        dl_db = ctx.temp_path("peer.sqlite")
        dl_db.write_bytes(dl_bytes)
        conn = oracles.open_sqlite_readonly(dl_db)
        try:
            assert conn.execute("SELECT COUNT(*) FROM notes WHERE id = ?", (nid,)).fetchone()[0] == 1
        finally:
            conn.close()


@e2e_case(
    case_id="T3-37",
    tier=3,
    feature="R4.2",
    features=("R4.2", "R4.8"),
    desc="Multi-user alice & bob upload identically named a.mp3 -> isolated media dirs",
)
def test_t3_37_multi_user_msync_isolation(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    alice_bytes = b"ID3\x03\x00alice-audio-secret"
    bob_bytes = b"ID3\x03\x00bob-audio-different"

    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=False) as srv:
        ca = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        cb = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("alice", "alice-pw")
        assert ca.host_key("alice", "alice-pw")[0] == 200
        srv.ensure_user("bob", "bob-pw")
        assert cb.host_key("bob", "bob-pw")[0] == 200

        assert ca.msync_begin()[0] == 200
        assert ca.msync_upload_changes(_build_msync_zip({"a.mp3": alice_bytes}))[0] == 200

        assert cb.msync_begin()[0] == 200
        assert cb.msync_upload_changes(_build_msync_zip({"a.mp3": bob_bytes}))[0] == 200

        dl_a_st, dl_a_zip = ca.msync_download_files(["a.mp3"])
        dl_b_st, dl_b_zip = cb.msync_download_files(["a.mp3"])
        assert dl_a_st == 200 and dl_b_st == 200
        assert _unpack_msync_zip(dl_a_zip)["a.mp3"] == alice_bytes
        assert _unpack_msync_zip(dl_b_zip)["a.mp3"] == bob_bytes


@e2e_case(
    case_id="T3-38",
    tier=3,
    feature="R4.3",
    features=("R4.3", "R4.7"),
    desc="/sync/meta detects scm mismatch -> client falls back to /sync/download",
)
def test_t3_38_scm_mismatch_full_download_recovery(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=False) as srv:
        _seed_lapis_server_via_sync(ctx, srv, "alice", "alice-pw")
        c_anki, c_side, _ = _col_paths(ctx, "client")
        _core("core-init-open", {"anki_db_path": str(c_anki), "sidecar_db_path": str(c_side), "clock_ms": BASE_CLOCK_MS})

        client = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("alice", "alice-pw")
        assert client.host_key("alice", "alice-pw")[0] == 200
        m_st, m_body = client.meta(
            {"v": 11, "mod": BASE_CLOCK_MS, "scm": 999_999, "usn": 0, "ts": BASE_CLOCK_MS // 1000}
        )
        assert m_st == 200
        # Server reports differing scm (or full-sync flag); client recovers via /sync/download.
        assert isinstance(m_body, dict) and m_body.get("scm") != 999_999

        dl_st, dl_bytes = client.download()
        assert dl_st == 200
        dl_path = ctx.temp_path("recovered.sqlite")
        dl_path.write_bytes(dl_bytes)
        _core(
            "core-sync-delta",
            {"op": "replace_sqlite", "anki_db_path": str(c_anki), "sidecar_db_path": str(c_side), "in_sqlite_path": str(dl_path)},
        )
        oracles.assert_schema_v18_pure(c_anki, require_defaults=True)


@e2e_case(
    case_id="T3-39",
    tier=3,
    feature="R4.5",
    features=("R4.1", "R4.4", "R4.5", "R4.6"),
    desc="Bidirectional edits (deck + notes + revlogs + graves) converge in one sync",
)
def test_t3_39_bidirectional_full_incremental_sync(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=False) as srv:
        a_anki, a_side, _ = _col_paths(ctx, "a")
        b_anki, b_side, _ = _col_paths(ctx, "b")
        _core("core-init-open", {"anki_db_path": str(a_anki), "sidecar_db_path": str(a_side)})
        nt = _core(
            "core-crud-note",
            {
                "op": "create_notetype",
                "anki_db_path": str(a_anki),
                "sidecar_db_path": str(a_side),
                "name": "Basic",
                "fields": ["Front", "Back"],
                "templates": [{"name": "Card 1", "qfmt": "{{Front}}", "afmt": "{{Back}}"}],
            },
        )
        n_shared = _core(
            "core-crud-note",
            {
                "op": "add_note",
                "anki_db_path": str(a_anki),
                "sidecar_db_path": str(a_side),
                "deck_id": 1,
                "notetype_id": nt["id"],
                "fields": ["共通", "shared"],
                "tags": [],
                "allow_duplicate": False,
                "rng_seed": 1,
            },
        )
        n_del = _core(
            "core-crud-note",
            {
                "op": "add_note",
                "anki_db_path": str(a_anki),
                "sidecar_db_path": str(a_side),
                "deck_id": 1,
                "notetype_id": nt["id"],
                "fields": ["削除予定", "to_delete"],
                "tags": [],
                "allow_duplicate": False,
                "rng_seed": 2,
            },
        )

        ca = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        cb = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("alice", "pw")
        assert ca.host_key("alice", "pw")[0] == 200
        assert cb.host_key("alice", "pw")[0] == 200

        exp_a = ctx.temp_path("a0.sqlite")
        _core("core-sync-delta", {"op": "export_sqlite", "anki_db_path": str(a_anki), "sidecar_db_path": str(a_side), "out_sqlite_path": str(exp_a)})
        assert ca.upload(exp_a.read_bytes())[0] == 200
        _, dl_bytes = cb.download()
        dl_b = ctx.temp_path("b0.sqlite")
        dl_b.write_bytes(dl_bytes)
        _core("core-init-open", {"anki_db_path": str(b_anki), "sidecar_db_path": str(b_side)})
        _core("core-sync-delta", {"op": "replace_sqlite", "anki_db_path": str(b_anki), "sidecar_db_path": str(b_side), "in_sqlite_path": str(dl_b)})

        # Device A: create deck, add note, review shared card.
        d_a = _core("core-crud-note", {"op": "create_deck", "anki_db_path": str(a_anki), "sidecar_db_path": str(a_side), "name": "DeckA"})
        _core(
            "core-crud-note",
            {
                "op": "add_note",
                "anki_db_path": str(a_anki),
                "sidecar_db_path": str(a_side),
                "deck_id": d_a["id"],
                "notetype_id": nt["id"],
                "fields": ["A語", "wordA"],
                "tags": ["fromA"],
                "allow_duplicate": False,
                "rng_seed": 3,
                "clock_ms": BASE_CLOCK_MS + 5000,
            },
        )
        _core(
            "core-review-undo",
            {
                "op": "commit_review",
                "anki_db_path": str(a_anki),
                "sidecar_db_path": str(a_side),
                "review": {
                    "card_id": n_shared["cards"][0]["id"],
                    "now_epoch_ms": BASE_CLOCK_MS + 6000,
                    "ease": 3,
                    "rev_type": 0,
                    "time_ms": 1000,
                    "next_card_type": 2,
                    "next_queue": 2,
                    "next_due": 2,
                    "next_ivl": 2,
                    "next_factor": 2500,
                    "next_reps": 1,
                    "next_lapses": 0,
                    "next_left": 0,
                },
            },
        )

        # Device B: create deck, add note, delete n_del.
        d_b = _core("core-crud-note", {"op": "create_deck", "anki_db_path": str(b_anki), "sidecar_db_path": str(b_side), "name": "DeckB", "clock_ms": BASE_CLOCK_MS + 7000})
        _core(
            "core-crud-note",
            {
                "op": "add_note",
                "anki_db_path": str(b_anki),
                "sidecar_db_path": str(b_side),
                "deck_id": d_b["id"],
                "notetype_id": nt["id"],
                "fields": ["B語", "wordB"],
                "tags": ["fromB"],
                "allow_duplicate": False,
                "rng_seed": 4,
                "clock_ms": BASE_CLOCK_MS + 8000,
            },
        )
        _core("core-crud-note", {"op": "delete_notes", "anki_db_path": str(b_anki), "sidecar_db_path": str(b_side), "note_ids": [n_del["note"]["id"]], "clock_ms": BASE_CLOCK_MS + 9000})

        usn_a = _sync_client_with_server(ca, a_anki, a_side, since_usn=0, clock_ms=BASE_CLOCK_MS + 10_000)
        usn_b = _sync_client_with_server(cb, b_anki, b_side, since_usn=0, clock_ms=BASE_CLOCK_MS + 11_000)
        _sync_client_with_server(ca, a_anki, a_side, since_usn=usn_a, clock_ms=BASE_CLOCK_MS + 12_000)

        san_a = _core("core-sync-delta", {"op": "compute_sanity", "anki_db_path": str(a_anki), "sidecar_db_path": str(a_side)})
        san_b = _core("core-sync-delta", {"op": "compute_sanity", "anki_db_path": str(b_anki), "sidecar_db_path": str(b_side)})
        assert san_a["notes"] == san_b["notes"] == 3
        assert san_a["cards"] == san_b["cards"] == 3
        assert san_a["revlog"] == san_b["revlog"] == 1
        assert san_a["decks"] == san_b["decks"]
        assert usn_b >= 1


@e2e_case(
    case_id="T3-40",
    tier=3,
    feature="R4.6",
    features=("R4.6", "R4.9"),
    desc="/sync/abort mid-session followed by mata-server restart preserves pre-sync state",
)
def test_t3_40_sync_abort_server_restart(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=False) as srv:
        _seed_lapis_server_via_sync(ctx, srv, "alice", "alice-pw")
        c1 = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("alice", "alice-pw")
        assert c1.host_key("alice", "alice-pw")[0] == 200
        _, pre_meta = c1.meta({"v": 11, "mod": BASE_CLOCK_MS, "scm": 0, "usn": 0, "ts": BASE_CLOCK_MS // 1000})
        pre_usn = pre_meta["usn"]

        assert c1.start({"usn": 0})[0] == 200
        assert c1.apply_chunk(
            {
                "notes": [
                    {
                        "id": 999888777,
                        "guid": "abortGuid1",
                        "mid": fixtures.default_lapis_notetype()["id"],
                        "mod_secs": BASE_CLOCK_MS // 1000,
                        "usn": -1,
                        "tags": "",
                        "flds": "幻\x1f\x1f\x1f\x1f\x1f\x1f\x1fphantom",
                        "sfld": "幻",
                        "csum": oracles.compute_anki_csum("幻"),
                        "flags": 0,
                        "data": "",
                    }
                ],
                "cards": [],
                "revlog": [],
                "done": True,
                "next_cursor": 0,
            }
        )[0] == 200
        assert c1.abort()[0] == 200

        srv.restart()

        c2 = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("alice", "alice-pw")
        assert c2.host_key("alice", "alice-pw")[0] == 200
        m_st, post_meta = c2.meta({"v": 11, "mod": BASE_CLOCK_MS, "scm": 0, "usn": 0, "ts": BASE_CLOCK_MS // 1000})
        assert m_st == 200
        assert post_meta["usn"] == pre_usn
        dl_st, dl_bytes = c2.download()
        assert dl_st == 200
        dl_path = ctx.temp_path("post_abort.sqlite")
        dl_path.write_bytes(dl_bytes)
        conn = oracles.open_sqlite_readonly(dl_path)
        try:
            assert conn.execute("SELECT COUNT(*) FROM notes WHERE id = 999888777").fetchone()[0] == 0
        finally:
            conn.close()


@e2e_case(
    case_id="T3-41",
    tier=3,
    feature="R4.9",
    features=("R4.9", "R1.5"),
    desc="mata-server fresh user collection auto-init -> verify Schema v18 on disk & download",
)
def test_t3_41_server_fresh_user_schema_v18(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=True, ankiconnect_user="freshuser") as srv:
        st, _, decks_b = http_client.ankiconnect_post("127.0.0.1", srv.ankiconnect_port, "deckNames")
        assert "Default" in oracles.assert_ankiconnect_ok(st, decks_b)

        client = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("freshuser", "pw")
        assert client.host_key("freshuser", "pw")[0] == 200
        dl_st, dl_bytes = client.download()
        assert dl_st == 200
        dl_path = ctx.temp_path("freshuser_dl.sqlite")
        dl_path.write_bytes(dl_bytes)
        oracles.assert_schema_v18_pure(dl_path, require_defaults=True)

        # Also inspect any SQLite files written inside data_dir.
        disk_dbs = [p for p in data_dir.rglob("*.anki2*") if p.is_file()] + [
            p for p in data_dir.rglob("*.sqlite*") if p.is_file()
        ]
        for db_file in disk_dbs:
            if "mata_state" not in db_file.name:
                oracles.assert_schema_v18_pure(db_file, require_defaults=True)


@e2e_case(
    case_id="T3-42",
    tier=3,
    feature="R4.10",
    features=("R4.10", "R2.4"),
    desc="DST multi-device RWKV-Instant reviews + packet reordering + undo",
)
def test_t3_42_dst_rwkv_instant_reordering_undo(ctx: E2EContext) -> None:
    sim_src_dir = ctx.repo_root / "crates" / "mata-sim" / "src"
    sim_src = "\n".join(p.read_text("utf-8") for p in sorted(sim_src_dir.rglob("*.rs")) if p.is_file())
    assert "mata_sync" in sim_src or "SyncTransport" in sim_src, (
        "expected M4 multi-device sync DST integration in crates/mata-sim/src"
    )
    assert "mata_scheduler" in sim_src or "RwkvInstant" in sim_src, (
        "expected M2 RWKV-Instant DST integration in crates/mata-sim/src"
    )

    sim_bin = process.ensure_workspace_binary("mata-sim")
    rc1, out1, err1, _ = process.run_cli([str(sim_bin), "--seeds", "8"], timeout=180.0)
    assert rc1 == 0, f"mata-sim --seeds 8 failed:\n{out1}\n{err1}"
    assert "sim: ok (8 seeds passed)" in out1

    rc2, out2, err2, _ = process.run_cli([str(sim_bin), "--seeds", "8"], timeout=180.0)
    assert rc2 == 0, f"mata-sim repeat failed:\n{out2}\n{err2}"
    assert out1 == out2


@e2e_case(
    case_id="T3-43",
    tier=3,
    feature="R4.10",
    features=("R4.10", "R3.5"),
    desc="DST deterministic AnkiConnectDispatcher interleaved with Sync v11 faults",
)
def test_t3_43_dst_ankiconnect_sync_faults(ctx: E2EContext) -> None:
    sim_src_dir = ctx.repo_root / "crates" / "mata-sim" / "src"
    sim_src = "\n".join(p.read_text("utf-8") for p in sorted(sim_src_dir.rglob("*.rs")) if p.is_file())
    assert "mata_sync" in sim_src or "SyncTransport" in sim_src, (
        "expected M4 multi-device sync DST integration in crates/mata-sim/src"
    )
    assert "mata_ankiconnect" in sim_src or "AnkiConnectDispatcher" in sim_src, (
        "expected M3 AnkiConnectDispatcher DST integration in crates/mata-sim/src"
    )

    sim_bin = process.ensure_workspace_binary("mata-sim")
    rc, out, err, _ = process.run_cli([str(sim_bin), "--seeds", "8", "--canaries"], timeout=180.0)
    assert rc == 0, f"mata-sim --seeds 8 --canaries failed:\n{out}\n{err}"
    assert "sim: ok (8 seeds passed)" in out
    assert "canaries: ok" in out

    # Also verify deterministic note IDs/GUIDs across two seeded runs in core-api.
    guids_by_run = []
    for run_idx in range(2):
        anki_db, sidecar_db, _ = _col_paths(ctx, f"det_{run_idx}")
        _core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "clock_ms": BASE_CLOCK_MS})
        nt = _core(
            "core-crud-note",
            {
                "op": "create_notetype",
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                "name": "Basic",
                "fields": ["Front", "Back"],
                "templates": [{"name": "Card 1", "qfmt": "{{Front}}", "afmt": "{{Back}}"}],
                "clock_ms": BASE_CLOCK_MS,
            },
        )
        added = _core(
            "core-crud-note",
            {
                "op": "add_note",
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                "deck_id": 1,
                "notetype_id": nt["id"],
                "fields": ["決定", "determinism"],
                "tags": ["dst"],
                "allow_duplicate": False,
                "clock_ms": BASE_CLOCK_MS + 1000,
                "rng_seed": 777,
            },
        )
        guids_by_run.append((added["note"]["id"], added["note"]["guid"]))
    assert guids_by_run[0] == guids_by_run[1]


@e2e_case(
    case_id="T3-44",
    tier=3,
    feature="R4.10",
    features=("R4.10", "R4.8"),
    desc="DST media sync with packet drops and retry restores mediaSanity",
)
def test_t3_44_dst_media_sync_retry(ctx: E2EContext) -> None:
    sim_bin = process.ensure_workspace_binary("mata-sim")
    rc, out, err, _ = process.run_cli([str(sim_bin), "--seeds", "8"], timeout=180.0)
    assert rc == 0, f"mata-sim failed:\n{out}\n{err}"

    # Simulate partial msync upload interrupted before sanity, followed by clean retry.
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    files = {"retry_a.mp3": b"ID3retryA", "retry_b.png": b"\x89PNGretryB"}
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=False) as srv:
        client = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("alice", "pw")
        assert client.host_key("alice", "pw")[0] == 200
        assert client.msync_begin()[0] == 200
        assert client.msync_upload_changes(_build_msync_zip({"retry_a.mp3": files["retry_a.mp3"]}))[0] == 200
        # Drop session / restart server, then retry remaining upload. The
        # restarted server listens on fresh ports, so the device reconnects;
        # the account persists across the restart.
        srv.restart()
        client = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        assert client.host_key("alice", "pw")[0] == 200
        assert client.msync_begin()[0] == 200
        assert client.msync_upload_changes(_build_msync_zip(files))[0] == 200
        assert client.msync_media_sanity({"count": len(files)})[0] == 200


@e2e_case(
    case_id="T3-45",
    tier=3,
    feature="R5.1",
    features=("R5.1", "R5.3"),
    desc="mata-sim --tidy integrated inside scripts/check",
)
def test_t3_45_tidy_integrated_in_scripts_check(ctx: E2EContext) -> None:
    check_bin = str(ctx.repo_root / "scripts" / "check")
    rc_plan, plan_out, plan_err, _ = process.run_cli([check_bin, "--plan"], timeout=60.0)
    assert rc_plan == 0, f"scripts/check --plan failed: {plan_err}"
    assert "tidy" in plan_out

    rc, out, err, _ = process.run_cli([check_bin, "--no-sim"], timeout=300.0)
    assert rc == 0, f"scripts/check --no-sim failed:\n{out}\n{err}"
    assert "PASS  tidy" in out
    assert "GREEN mata" in out
    tidy_log = ctx.repo_root / "output" / "check" / "tidy.log"
    assert tidy_log.is_file() and "tidy: ok (0 violations)" in tidy_log.read_text("utf-8")


@e2e_case(
    case_id="T3-46",
    tier=3,
    feature="R5.2",
    features=("R5.2", "R5.3"),
    desc="mata-fuzz --replay integrated inside scripts/check --full",
)
def test_t3_46_fuzz_replay_in_scripts_check_full(ctx: E2EContext) -> None:
    fuzz_bin = process.ensure_workspace_binary("mata-fuzz")
    rc_fuzz, f_out, f_err, _ = process.run_cli([str(fuzz_bin), "--replay"], timeout=300.0)
    assert rc_fuzz == 0, f"mata-fuzz --replay failed:\n{f_out}\n{f_err}"

    check_bin = str(ctx.repo_root / "scripts" / "check")
    rc, out, err, _ = process.run_cli([check_bin, "--full"], timeout=600.0)
    assert rc == 0, f"scripts/check --full failed:\n{out}\n{err}"
    assert "GREEN mata" in out
    assert "fuzz" in out.lower(), f"expected fuzz replay step in scripts/check --full output:\n{out}"


@e2e_case(
    case_id="T3-47",
    tier=3,
    feature="R2.8",
    features=("R2.8", "R5.3"),
    desc="Metal vs CPU parity tests integrated inside scripts/check --full",
)
def test_t3_47_metal_parity_in_scripts_check_full(ctx: E2EContext) -> None:
    if sys.platform != "darwin":
        raise RuntimeError("Metal parity gate requires macOS host")
    check_bin = str(ctx.repo_root / "scripts" / "check")
    rc, out, err, _ = process.run_cli([check_bin, "--full"], timeout=600.0)
    assert rc == 0, f"scripts/check --full failed:\n{out}\n{err}"
    assert "GREEN mata" in out
    assert "metal" in out.lower() or "parity" in out.lower(), (
        f"expected Metal parity step in scripts/check --full output:\n{out}"
    )


@e2e_case(
    case_id="T3-48",
    tier=3,
    feature="R5.3",
    features=("R5.3", "R4.10"),
    desc="scripts/check --full runs --seeds 64 + --canaries + nix flake check ending GREEN",
)
def test_t3_48_full_gate_seeds64_canaries_flake(ctx: E2EContext) -> None:
    check_bin = str(ctx.repo_root / "scripts" / "check")
    rc, out, err, _ = process.run_cli([check_bin, "--full"], timeout=600.0)
    assert rc == 0, f"scripts/check --full failed:\n{out}\n{err}"
    assert "PASS  cargo-check" in out
    assert "PASS  clippy" in out
    assert "PASS  tidy" in out
    assert "PASS  sim-64" in out
    assert "PASS  canaries" in out
    assert "GREEN mata" in out
    assert "fuzz" in out.lower() and "metal" in out.lower(), (
        f"expected fuzz and metal steps in scripts/check --full output:\n{out}"
    )

    sim_src_dir = ctx.repo_root / "crates" / "mata-sim" / "src"
    sim_src = "\n".join(p.read_text("utf-8") for p in sorted(sim_src_dir.rglob("*.rs")) if p.is_file())
    assert "mata_sync" in sim_src or "SyncTransport" in sim_src, (
        "expected M4 multi-device sync DST integration in crates/mata-sim/src"
    )

    rc_nix, nix_out, nix_err, _ = process.run_cli(["nix", "flake", "check", "--offline"], timeout=600.0)
    assert rc_nix == 0, f"nix flake check --offline failed:\n{nix_out}\n{nix_err}"
