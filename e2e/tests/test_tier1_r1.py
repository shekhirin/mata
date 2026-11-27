"""Tier 1 E2E tests for R1.1-R1.12 (Core Storage, Import, Undo & Search, 60 tests)."""

from __future__ import annotations

import hashlib
import io
import json
from pathlib import Path
import sqlite3
from typing import Any, Dict, List, Tuple
import zipfile

from e2e.lib import driver_client, fixtures, oracles
from e2e.lib.runner import E2EContext, e2e_case

CORE_FEATURES = ("core-api",)
DEFAULT_CLOCK_MS = 1_700_000_000_000


def _paths(ctx: E2EContext, suffix: str = "") -> Tuple[Path, Path, Path]:
    tag = f"_{suffix}" if suffix else ""
    anki_db = ctx.temp_path(f"collection{tag}.anki2")
    sidecar_db = ctx.temp_path(f"mata_state{tag}.db")
    media_dir = ctx.make_subdir(f"media{tag}")
    return anki_db, sidecar_db, media_dir


def _call_core(subcommand: str, payload: Dict[str, Any], *, check: bool = True) -> Dict[str, Any]:
    resp = driver_client.call_json(subcommand, payload, features=CORE_FEATURES, check=check)
    return resp["result"] if check else resp


def _create_basic_setup(
    anki_db: Path,
    sidecar_db: Path,
    *,
    deck_name: str = "Japanese",
    notetype_name: str = "Basic",
    fields: List[str] | None = None,
    templates: List[Dict[str, str]] | None = None,
    clock_ms: int = DEFAULT_CLOCK_MS,
) -> Tuple[int, int]:
    _call_core(
        "core-init-open",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "clock_ms": clock_ms,
        },
    )
    deck = _call_core(
        "core-crud-note",
        {
            "op": "create_deck",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "name": deck_name,
            "clock_ms": clock_ms,
        },
    )
    nt = _call_core(
        "core-crud-note",
        {
            "op": "create_notetype",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "name": notetype_name,
            "fields": fields or ["Front", "Back"],
            "templates": templates
            or [{"name": "Card 1", "qfmt": "{{Front}}", "afmt": "{{FrontSide}}<hr id=answer>{{Back}}"}],
            "clock_ms": clock_ms,
        },
    )
    return int(deck["id"]), int(nt["id"])


def _add_note(
    anki_db: Path,
    sidecar_db: Path,
    deck_id: int,
    notetype_id: int,
    fields: List[str],
    tags: List[str] | None = None,
    *,
    allow_duplicate: bool = False,
    clock_ms: int = DEFAULT_CLOCK_MS,
    rng_seed: int = 42,
) -> Tuple[Dict[str, Any], List[Dict[str, Any]]]:
    res = _call_core(
        "core-crud-note",
        {
            "op": "add_note",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "deck_id": deck_id,
            "notetype_id": notetype_id,
            "fields": fields,
            "tags": tags or [],
            "allow_duplicate": allow_duplicate,
            "clock_ms": clock_ms,
            "rng_seed": rng_seed,
        },
    )
    return res["note"], res["cards"]


def _commit_review(
    anki_db: Path,
    sidecar_db: Path,
    *,
    card_id: int,
    now_epoch_ms: int,
    ease: int,
    rev_type: int,
    time_ms: int,
    next_card_type: int,
    next_queue: int,
    next_due: int,
    next_ivl: int,
    next_factor: int,
    next_reps: int,
    next_lapses: int,
    next_left: int,
    rwkv_state: Dict[str, Any] | None = None,
) -> Dict[str, Any]:
    return _call_core(
        "core-review-undo",
        {
            "op": "commit_review",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "review": {
                "card_id": card_id,
                "now_epoch_ms": now_epoch_ms,
                "ease": ease,
                "rev_type": rev_type,
                "time_ms": time_ms,
                "next_card_type": next_card_type,
                "next_queue": next_queue,
                "next_due": next_due,
                "next_ivl": next_ivl,
                "next_factor": next_factor,
                "next_reps": next_reps,
                "next_lapses": next_lapses,
                "next_left": next_left,
            },
            "rwkv_state": rwkv_state,
            "clock_ms": now_epoch_ms,
        },
    )


# ---------------------------------------------------------------------------
# R1.1 Legacy .apkg/.colpkg (anki2/anki21)
# ---------------------------------------------------------------------------


@e2e_case("T1-R1.1-01", 1, "R1.1", "Import collection.anki21 .apkg with Basic deck")
def test_r1_1_import_anki21_basic(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _paths(ctx)
    nt = fixtures.default_basic_notetype()
    notes = [
        {"deck_id": 1700000000101, "notetype_id": nt["id"], "fields": [f"Front {i}", f"Back {i}"], "tags": ["basic"]}
        for i in range(5)
    ]
    apkg_bytes = fixtures.build_apkg_bytes(
        ctx.work_dir,
        fmt="anki21",
        seed=1101,
        decks=[(1, "Default"), (1700000000101, "BasicDeck")],
        notetypes=[nt],
        notes=notes,
        media_files={},
    )
    apkg_path = ctx.temp_path("basic_anki21.apkg")
    apkg_path.write_bytes(apkg_bytes)

    res = _call_core(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
            "clock_ms": DEFAULT_CLOCK_MS,
        },
    )
    assert res["report"]["notes_imported"] == 5
    assert res["report"]["cards_imported"] == 5
    summary = oracles.assert_schema_v18_pure(anki_db, require_defaults=True)
    assert summary["notes"] == 5
    assert summary["cards"] == 5


@e2e_case("T1-R1.1-02", 1, "R1.1", "Import collection.anki2 legacy fallback .apkg")
def test_r1_1_import_anki2_fallback(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _paths(ctx)
    apkg_bytes = fixtures.build_apkg_bytes(
        ctx.work_dir,
        fmt="anki2",
        seed=1102,
        media_files={},
    )
    apkg_path = ctx.temp_path("legacy_anki2.apkg")
    apkg_path.write_bytes(apkg_bytes)

    res = _call_core(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
            "clock_ms": DEFAULT_CLOCK_MS,
        },
    )
    assert res["report"]["notes_imported"] == 3
    assert res["report"]["cards_imported"] == 3
    assert res["media_files"] == []
    summary = oracles.assert_schema_v18_pure(anki_db, require_defaults=True)
    assert summary["notes"] == 3


@e2e_case("T1-R1.1-03", 1, "R1.1", "Prefer collection.anki21 over dummy collection.anki2")
def test_r1_1_prefer_anki21_over_dummy_anki2(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _paths(ctx)
    apkg_bytes = fixtures.build_apkg_bytes(
        ctx.work_dir,
        fmt="anki21",
        seed=1103,
        include_dummy_anki2=True,
    )
    apkg_path = ctx.temp_path("prefer_anki21.apkg")
    apkg_path.write_bytes(apkg_bytes)

    _call_core(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
            "clock_ms": DEFAULT_CLOCK_MS,
        },
    )
    conn = oracles.open_sqlite_readonly(anki_db)
    try:
        sflds = [r[0] for r in conn.execute("SELECT sfld FROM notes ORDER BY id").fetchall()]
    finally:
        conn.close()
    assert "Please update Anki" not in sflds
    assert sflds == ["食べる", "飲む", "本"]


@e2e_case("T1-R1.1-04", 1, "R1.1", "Sparse JSON media map extraction")
def test_r1_1_sparse_json_media_extraction(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _paths(ctx)
    media = {
        "a.mp3": b"ID3\x03\x00audio-bytes-a",
        "b.png": b"\x89PNG\r\n\x1a\nimage-bytes-b",
    }
    apkg_bytes = fixtures.build_apkg_bytes(
        ctx.work_dir,
        fmt="anki21",
        seed=1104,
        media_files=media,
        sparse_media_keys=True,
    )
    apkg_path = ctx.temp_path("sparse_media.apkg")
    apkg_path.write_bytes(apkg_bytes)

    res = _call_core(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
            "clock_ms": DEFAULT_CLOCK_MS,
        },
    )
    assert res["media_files"] == ["a.mp3", "b.png"]
    for fname, expected_bytes in media.items():
        got = _call_core(
            "core-media-store",
            {"op": "fs_get", "media_dir": str(media_dir), "filename": fname},
        )
        assert bytes.fromhex(got["bytes_hex"]) == expected_bytes


@e2e_case("T1-R1.1-05", 1, "R1.1", ".colpkg roundtrip export and re-import (anki21)")
def test_r1_1_colpkg_roundtrip_anki21(ctx: E2EContext) -> None:
    src_anki, src_sidecar, src_media = _paths(ctx, "src")
    did, ntid = _create_basic_setup(src_anki, src_sidecar, deck_name="RoundtripDeck")
    _add_note(src_anki, src_sidecar, did, ntid, ["犬", "dog"], ["noun"], rng_seed=101)
    _add_note(src_anki, src_sidecar, did, ntid, ["猫", "cat"], ["noun"], rng_seed=102)
    _call_core(
        "core-media-store",
        {"op": "fs_put", "media_dir": str(src_media), "filename": "inu.mp3", "bytes_hex": b"audio-inu".hex()},
    )

    out_colpkg = ctx.temp_path("roundtrip.colpkg")
    _call_core(
        "core-export-apkg",
        {
            "anki_db_path": str(src_anki),
            "sidecar_db_path": str(src_sidecar),
            "media_dir": str(src_media),
            "out_apkg_path": str(out_colpkg),
            "format": "anki21",
            "clock_ms": DEFAULT_CLOCK_MS,
        },
    )
    assert out_colpkg.is_file()

    dst_anki, dst_sidecar, dst_media = _paths(ctx, "dst")
    res = _call_core(
        "core-import-apkg",
        {
            "apkg_path": str(out_colpkg),
            "anki_db_path": str(dst_anki),
            "sidecar_db_path": str(dst_sidecar),
            "media_dir": str(dst_media),
            "clock_ms": DEFAULT_CLOCK_MS,
        },
    )
    assert res["media_files"] == ["inu.mp3"]
    summary = oracles.assert_schema_v18_pure(dst_anki, require_defaults=True)
    assert summary["notes"] == 2
    assert summary["cards"] == 2
    got = _call_core(
        "core-media-store",
        {"op": "fs_get", "media_dir": str(dst_media), "filename": "inu.mp3"},
    )
    assert bytes.fromhex(got["bytes_hex"]) == b"audio-inu"


# ---------------------------------------------------------------------------
# R1.2 Modern .apkg/.colpkg (anki21b v3)
# ---------------------------------------------------------------------------


@e2e_case("T1-R1.2-01", 1, "R1.2", "Import anki21b v3 .apkg with zstd collection.anki21b")
def test_r1_2_import_v3_zstd_apkg(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _paths(ctx)
    apkg_bytes = fixtures.build_apkg_bytes(
        ctx.work_dir,
        fmt="anki21b",
        seed=1201,
        zstd_compressor=driver_client.zstd_compress,
        include_dummy_anki2=True,
    )
    apkg_path = ctx.temp_path("modern_v3.apkg")
    apkg_path.write_bytes(apkg_bytes)

    res = _call_core(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
            "clock_ms": DEFAULT_CLOCK_MS,
        },
    )
    assert res["report"]["notes_imported"] == 3
    summary = oracles.assert_schema_v18_pure(anki_db, require_defaults=True)
    assert summary["notes"] == 3


@e2e_case("T1-R1.2-02", 1, "R1.2", "Import zstd-compressed MediaEntries and zstd media files")
def test_r1_2_import_v3_zstd_media_entries(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _paths(ctx)
    media = {
        "voice_01.mp3": b"ID3\x03\x00voice-data-123456",
        "pic_01.webp": b"RIFF\x00\x00\x00\x00WEBPVP8 dummy",
    }
    apkg_bytes = fixtures.build_apkg_bytes(
        ctx.work_dir,
        fmt="anki21b",
        seed=1202,
        media_files=media,
        zstd_compressor=driver_client.zstd_compress,
    )
    apkg_path = ctx.temp_path("v3_media.apkg")
    apkg_path.write_bytes(apkg_bytes)

    res = _call_core(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
            "clock_ms": DEFAULT_CLOCK_MS,
        },
    )
    assert res["media_files"] == sorted(media.keys())
    for fname, raw in media.items():
        got = _call_core(
            "core-media-store",
            {"op": "fs_get", "media_dir": str(media_dir), "filename": fname},
        )
        got_bytes = bytes.fromhex(got["bytes_hex"])
        assert len(got_bytes) == len(raw)
        assert hashlib.sha1(got_bytes).digest() == hashlib.sha1(raw).digest()


@e2e_case("T1-R1.2-03", 1, "R1.2", "Defensive raw media fallback inside anki21b v3")
def test_r1_2_v3_raw_media_fallback(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _paths(ctx)
    media = {"raw_audio.mp3": b"RAW-UNCOMPRESSED-MP3-PAYLOAD"}
    apkg_bytes = fixtures.build_apkg_bytes(
        ctx.work_dir,
        fmt="anki21b",
        seed=1203,
        media_files=media,
        raw_media_in_v3=True,
        zstd_compressor=driver_client.zstd_compress,
    )
    apkg_path = ctx.temp_path("v3_raw_media.apkg")
    apkg_path.write_bytes(apkg_bytes)

    res = _call_core(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
            "clock_ms": DEFAULT_CLOCK_MS,
        },
    )
    assert res["media_files"] == ["raw_audio.mp3"]
    got = _call_core(
        "core-media-store",
        {"op": "fs_get", "media_dir": str(media_dir), "filename": "raw_audio.mp3"},
    )
    assert bytes.fromhex(got["bytes_hex"]) == b"RAW-UNCOMPRESSED-MP3-PAYLOAD"


@e2e_case("T1-R1.2-04", 1, "R1.2", "Import modern anki21b .colpkg full collection")
def test_r1_2_import_v3_colpkg_full_collection(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _paths(ctx)
    lapis = fixtures.default_lapis_notetype()
    notes = [
        {"deck_id": 1700000000301, "notetype_id": lapis["id"], "fields": n["fields"], "tags": n["tags"]}
        for n in fixtures.sample_japanese_notes("lapis")
    ]
    colpkg_bytes = fixtures.build_apkg_bytes(
        ctx.work_dir,
        fmt="anki21b",
        seed=1204,
        zstd_compressor=driver_client.zstd_compress,
        decks=[(1, "Default"), (1700000000301, "Japanese::Lapis")],
        notetypes=[lapis],
        notes=notes,
        include_revlog=True,
    )
    colpkg_path = ctx.temp_path("full_v3.colpkg")
    colpkg_path.write_bytes(colpkg_bytes)

    res = _call_core(
        "core-import-apkg",
        {
            "apkg_path": str(colpkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
            "clock_ms": DEFAULT_CLOCK_MS,
        },
    )
    assert res["report"]["notes_imported"] == 2
    assert res["report"]["revlog_imported"] >= 1
    summary = oracles.assert_schema_v18_pure(anki_db, require_defaults=True)
    assert summary["revlog"] >= 1


@e2e_case("T1-R1.2-05", 1, "R1.2", "Roundtrip export_apkg_bytes(V3) -> import_apkg_bytes")
def test_r1_2_v3_export_import_roundtrip(ctx: E2EContext) -> None:
    src_anki, src_sidecar, src_media = _paths(ctx, "src")
    lapis = fixtures.default_lapis_notetype()
    did, ntid = _create_basic_setup(
        src_anki,
        src_sidecar,
        deck_name="Japanese::Lapis",
        notetype_name="Lapis",
        fields=lapis["fields"],
        templates=lapis["templates"],
    )
    sample = fixtures.sample_japanese_notes("lapis")[0]
    _add_note(src_anki, src_sidecar, did, ntid, sample["fields"], sample["tags"], rng_seed=205)
    _call_core(
        "core-media-store",
        {"op": "fs_put", "media_dir": str(src_media), "filename": "lapis_cafe.webp", "bytes_hex": b"WEBP-DATA".hex()},
    )

    out_v3 = ctx.temp_path("roundtrip_v3.apkg")
    _call_core(
        "core-export-apkg",
        {
            "anki_db_path": str(src_anki),
            "sidecar_db_path": str(src_sidecar),
            "media_dir": str(src_media),
            "out_apkg_path": str(out_v3),
            "format": "anki21b",
            "clock_ms": DEFAULT_CLOCK_MS,
        },
    )
    with zipfile.ZipFile(out_v3, "r") as zf:
        assert "meta" in zf.namelist()
        assert "collection.anki21b" in zf.namelist()
        assert fixtures.decode_package_metadata(zf.read("meta"))["version"] == 3

    dst_anki, dst_sidecar, dst_media = _paths(ctx, "dst")
    res = _call_core(
        "core-import-apkg",
        {
            "apkg_path": str(out_v3),
            "anki_db_path": str(dst_anki),
            "sidecar_db_path": str(dst_sidecar),
            "media_dir": str(dst_media),
            "clock_ms": DEFAULT_CLOCK_MS,
        },
    )
    assert res["media_files"] == ["lapis_cafe.webp"]
    conn = oracles.open_sqlite_readonly(dst_anki)
    try:
        row = conn.execute("SELECT flds, tags FROM notes").fetchone()
    finally:
        conn.close()
    assert row[0].split("\x1f") == sample["fields"]
    for tag in sample["tags"]:
        assert tag in row[1]


# ---------------------------------------------------------------------------
# R1.3 PackageMetadata (meta) codec
# ---------------------------------------------------------------------------


@e2e_case("T1-R1.3-01", 1, "R1.3", "Decode PackageMetadata VERSION_LEGACY_1 (1)")
def test_r1_3_decode_meta_legacy_1(ctx: E2EContext) -> None:
    res = _call_core("core-codec-meta", {"op": "decode", "bytes_hex": "0801"})
    assert res["version"] == 1


@e2e_case("T1-R1.3-02", 1, "R1.3", "Decode PackageMetadata VERSION_LEGACY_2 (2)")
def test_r1_3_decode_meta_legacy_2(ctx: E2EContext) -> None:
    res = _call_core("core-codec-meta", {"op": "decode", "bytes_hex": "0802"})
    assert res["version"] == 2


@e2e_case("T1-R1.3-03", 1, "R1.3", "Decode PackageMetadata VERSION_LATEST (3)")
def test_r1_3_decode_meta_latest_3(ctx: E2EContext) -> None:
    res = _call_core("core-codec-meta", {"op": "decode", "bytes_hex": "0803"})
    assert res["version"] == 3


@e2e_case("T1-R1.3-04", 1, "R1.3", "Encode -> decode PackageMetadata roundtrip")
def test_r1_3_roundtrip_all_versions(ctx: E2EContext) -> None:
    for ver in (1, 2, 3):
        enc = _call_core("core-codec-meta", {"op": "encode", "version": ver})
        rt = _call_core("core-codec-meta", {"op": "roundtrip", "bytes_hex": enc["bytes_hex"]})
        assert rt["version"] == ver
        assert rt["bytes_hex"] == enc["bytes_hex"]


@e2e_case("T1-R1.3-05", 1, "R1.3", "Decode PackageMetadata with unknown trailing proto3 fields")
def test_r1_3_decode_meta_ignores_unknown_fields(ctx: E2EContext) -> None:
    extra = fixtures.encode_varint((99 << 3) | 0) + fixtures.encode_varint(7)
    raw = fixtures.encode_package_metadata(3, extra_bytes=extra)
    res = _call_core("core-codec-meta", {"op": "decode", "bytes_hex": raw.hex()})
    assert res["version"] == 3


# ---------------------------------------------------------------------------
# R1.4 MediaEntries (media) codec
# ---------------------------------------------------------------------------


@e2e_case("T1-R1.4-01", 1, "R1.4", "Decode single MediaEntry (name, size, sha1)")
def test_r1_4_decode_single_media_entry(ctx: E2EContext) -> None:
    payload = b"single-audio-sample"
    sha1 = hashlib.sha1(payload).digest()
    raw = fixtures.encode_media_entries(
        [{"name": "word.mp3", "size": len(payload), "sha1": sha1}]
    )
    res = _call_core("core-codec-media", {"op": "decode", "bytes_hex": raw.hex()})
    assert len(res["entries"]) == 1
    entry = res["entries"][0]
    assert entry["name"] == "word.mp3"
    assert entry["size"] == len(payload)
    assert entry["sha1_hex"] == sha1.hex()


@e2e_case("T1-R1.4-02", 1, "R1.4", "Decode multi-entry MediaEntries with legacy_zip_filename")
def test_r1_4_multi_entry_legacy_zip_filename(ctx: E2EContext) -> None:
    entries_in = [
        {
            "name": f"file_{i}.mp3",
            "size": 10 + i,
            "sha1_hex": hashlib.sha1(f"data-{i}".encode()).hexdigest(),
            "legacy_zip_filename": str(i),
        }
        for i in range(3)
    ]
    enc = _call_core("core-codec-media", {"op": "encode", "entries": entries_in})
    dec = _call_core("core-codec-media", {"op": "decode", "bytes_hex": enc["bytes_hex"]})
    assert len(dec["entries"]) == 3
    for idx, entry in enumerate(dec["entries"]):
        assert entry["name"] == f"file_{idx}.mp3"
        assert entry["size"] == 10 + idx
        assert entry["legacy_zip_filename"] == str(idx)


@e2e_case("T1-R1.4-03", 1, "R1.4", "Encode -> decode MediaEntries roundtrip with Unicode names")
def test_r1_4_unicode_media_entries_roundtrip(ctx: E2EContext) -> None:
    entries_in = [
        {
            "name": "音声.mp3",
            "size": 12,
            "sha1_hex": hashlib.sha1(b"123456789012").hexdigest(),
            "legacy_zip_filename": None,
        },
        {
            "name": "図 1.webp",
            "size": 5,
            "sha1_hex": hashlib.sha1(b"webp1").hexdigest(),
            "legacy_zip_filename": None,
        },
    ]
    enc = _call_core("core-codec-media", {"op": "encode", "entries": entries_in})
    dec = _call_core("core-codec-media", {"op": "decode", "bytes_hex": enc["bytes_hex"]})
    assert [e["name"] for e in dec["entries"]] == ["音声.mp3", "図 1.webp"]
    assert [e["sha1_hex"] for e in dec["entries"]] == [e["sha1_hex"] for e in entries_in]


@e2e_case("T1-R1.4-04", 1, "R1.4", "SHA-1 and byte-size verification passes on valid media")
def test_r1_4_sha1_size_verification_passes(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _paths(ctx)
    payload = b"verified-sha1-media-content-0123456789"
    apkg_bytes = fixtures.build_apkg_bytes(
        ctx.work_dir,
        fmt="anki21b",
        seed=1404,
        media_files={"verified.ogg": payload},
        zstd_compressor=driver_client.zstd_compress,
    )
    apkg_path = ctx.temp_path("verified_media.apkg")
    apkg_path.write_bytes(apkg_bytes)
    res = _call_core(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
        },
    )
    assert res["media_files"] == ["verified.ogg"]


@e2e_case("T1-R1.4-05", 1, "R1.4", "Empty MediaEntries (0 media files) codec and import")
def test_r1_4_empty_media_entries(ctx: E2EContext) -> None:
    enc = _call_core("core-codec-media", {"op": "encode", "entries": []})
    dec = _call_core("core-codec-media", {"op": "decode", "bytes_hex": enc["bytes_hex"]})
    assert dec["entries"] == []

    anki_db, sidecar_db, media_dir = _paths(ctx)
    apkg_bytes = fixtures.build_apkg_bytes(
        ctx.work_dir,
        fmt="anki21b",
        seed=1405,
        media_files={},
        zstd_compressor=driver_client.zstd_compress,
    )
    apkg_path = ctx.temp_path("empty_media_v3.apkg")
    apkg_path.write_bytes(apkg_bytes)
    res = _call_core(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
        },
    )
    assert res["media_files"] == []


# ---------------------------------------------------------------------------
# R1.5 Schema v18 & default collection init
# ---------------------------------------------------------------------------


@e2e_case("T1-R1.5-01", 1, "R1.5", "Fresh collection creates upstream's exact 12 tables (unicase names, not STRICT)")
def test_r1_5_exact_12_upstream_tables(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    _call_core(
        "core-init-open",
        {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "clock_ms": DEFAULT_CLOCK_MS},
    )
    oracles.assert_schema_v18_pure(anki_db, check_indexes=False, check_ddl=True)


@e2e_case("T1-R1.5-02", 1, "R1.5", "Fresh collection creates upstream's exact 16 indexes")
def test_r1_5_exact_upstream_indexes(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    _call_core(
        "core-init-open",
        {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "clock_ms": DEFAULT_CLOCK_MS},
    )
    oracles.assert_schema_v18_pure(anki_db, check_indexes=True, check_ddl=True)


@e2e_case("T1-R1.5-03", 1, "R1.5", "Default col row (id=1, ver=18) seeded")
def test_r1_5_default_col_row_seeded(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    clock_ms = 1_712_345_678_000
    _call_core(
        "core-init-open",
        {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "clock_ms": clock_ms},
    )
    summary = oracles.assert_schema_v18_pure(anki_db, require_defaults=True)
    assert summary["col_id"] == 1
    assert summary["ver"] == 18
    assert summary["crt"] == clock_ms // 1000
    assert summary["dty"] == 0
    assert summary["usn"] == 0


@e2e_case("T1-R1.5-04", 1, "R1.5", "Default deck (id=1) and default deck_config (id=1) exist")
def test_r1_5_default_deck_and_dconf(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    res = _call_core(
        "core-init-open",
        {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "clock_ms": DEFAULT_CLOCK_MS},
    )
    assert any(d["id"] == 1 and d["name"] == "Default" for d in res["decks"])
    oracles.assert_schema_v18_pure(anki_db, require_defaults=True)


@e2e_case("T1-R1.5-05", 1, "R1.5", "verify_schema_v18 passes on reopen of persisted SQLite")
def test_r1_5_verify_schema_on_reopen(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    _call_core(
        "core-init-open",
        {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "clock_ms": DEFAULT_CLOCK_MS},
    )
    _call_core(
        "core-init-open",
        {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "clock_ms": DEFAULT_CLOCK_MS + 1000},
    )
    res = _call_core(
        "core-verify-schema",
        {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "clock_ms": DEFAULT_CLOCK_MS + 1000},
    )
    assert res["valid"] is True
    oracles.assert_schema_v18_pure(anki_db, require_defaults=True)


# ---------------------------------------------------------------------------
# R1.6 cards state encoding & validation
# ---------------------------------------------------------------------------


@e2e_case("T1-R1.6-01", 1, "R1.6", "New card initial state encoding")
def test_r1_6_new_card_initial_state(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    did, ntid = _create_basic_setup(
        anki_db,
        sidecar_db,
        notetype_name="BasicReverse",
        templates=[
            {"name": "Forward", "qfmt": "{{Front}}", "afmt": "{{Back}}"},
            {"name": "Reverse", "qfmt": "{{Back}}", "afmt": "{{Front}}"},
        ],
    )
    _, cards = _add_note(anki_db, sidecar_db, did, ntid, ["犬", "dog"])
    assert len(cards) == 2
    for c in cards:
        assert c["card_type"] == 0
        assert c["queue"] == 0
        assert c["ivl"] == 0
        assert c["reps"] == 0
        assert c["lapses"] == 0


@e2e_case("T1-R1.6-02", 1, "R1.6", "Learning (type=1, queue=1) and day-learn (queue=3) encoding")
def test_r1_6_learning_and_day_learn_encoding(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    did, ntid = _create_basic_setup(anki_db, sidecar_db)
    _, cards = _add_note(anki_db, sidecar_db, did, ntid, ["学習", "study"])
    cid = cards[0]["id"]
    due_epoch_s = (DEFAULT_CLOCK_MS // 1000) + 600
    _commit_review(
        anki_db,
        sidecar_db,
        card_id=cid,
        now_epoch_ms=DEFAULT_CLOCK_MS + 1000,
        ease=1,
        rev_type=0,
        time_ms=2500,
        next_card_type=1,
        next_queue=1,
        next_due=due_epoch_s,
        next_ivl=-600,
        next_factor=2500,
        next_reps=1,
        next_lapses=0,
        next_left=2,
    )
    card1 = _call_core("core-crud-note", {"op": "get_card", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "card_id": cid})
    assert card1["card_type"] == 1 and card1["queue"] == 1 and card1["left"] == 2 and card1["due"] == due_epoch_s

    _commit_review(
        anki_db,
        sidecar_db,
        card_id=cid,
        now_epoch_ms=DEFAULT_CLOCK_MS + 2000,
        ease=3,
        rev_type=0,
        time_ms=2000,
        next_card_type=1,
        next_queue=3,
        next_due=10,
        next_ivl=1,
        next_factor=2500,
        next_reps=2,
        next_lapses=0,
        next_left=1,
    )
    card2 = _call_core("core-crud-note", {"op": "get_card", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "card_id": cid})
    assert card2["card_type"] == 1 and card2["queue"] == 3 and card2["left"] == 1


@e2e_case("T1-R1.6-03", 1, "R1.6", "Review card (type=2, queue=2) day-offset due & ivl")
def test_r1_6_review_card_day_offset_due(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    did, ntid = _create_basic_setup(anki_db, sidecar_db)
    _, cards = _add_note(anki_db, sidecar_db, did, ntid, ["復習", "review"])
    cid = cards[0]["id"]
    _commit_review(
        anki_db,
        sidecar_db,
        card_id=cid,
        now_epoch_ms=DEFAULT_CLOCK_MS + 1000,
        ease=3,
        rev_type=1,
        time_ms=1800,
        next_card_type=2,
        next_queue=2,
        next_due=4,
        next_ivl=4,
        next_factor=2500,
        next_reps=1,
        next_lapses=0,
        next_left=0,
    )
    conn = oracles.open_sqlite_readonly(anki_db)
    try:
        row = conn.execute("SELECT type, queue, due, ivl, factor FROM cards WHERE id = ?", (cid,)).fetchone()
    finally:
        conn.close()
    assert row == (2, 2, 4, 4, 2500)


@e2e_case("T1-R1.6-04", 1, "R1.6", "Relearning (type=3, queue=1|3) on lapse (Again)")
def test_r1_6_relearning_on_lapse(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    did, ntid = _create_basic_setup(anki_db, sidecar_db)
    _, cards = _add_note(anki_db, sidecar_db, did, ntid, ["忘却", "forgetting"])
    cid = cards[0]["id"]
    _commit_review(
        anki_db,
        sidecar_db,
        card_id=cid,
        now_epoch_ms=DEFAULT_CLOCK_MS + 1000,
        ease=3,
        rev_type=1,
        time_ms=1500,
        next_card_type=2,
        next_queue=2,
        next_due=5,
        next_ivl=5,
        next_factor=2500,
        next_reps=1,
        next_lapses=0,
        next_left=0,
    )
    _commit_review(
        anki_db,
        sidecar_db,
        card_id=cid,
        now_epoch_ms=DEFAULT_CLOCK_MS + 86_400_000,
        ease=1,
        rev_type=2,
        time_ms=3200,
        next_card_type=3,
        next_queue=1,
        next_due=(DEFAULT_CLOCK_MS + 86_400_000) // 1000 + 600,
        next_ivl=1,
        next_factor=2300,
        next_reps=2,
        next_lapses=1,
        next_left=1,
    )
    card = _call_core("core-crud-note", {"op": "get_card", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "card_id": cid})
    assert card["card_type"] == 3
    assert card["lapses"] == 1
    assert card["left"] == 1


@e2e_case("T1-R1.6-05", 1, "R1.6", "Suspended (queue=-1), user-buried (-3), sibling-buried (-2)")
def test_r1_6_suspended_and_buried_queues(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    did, ntid = _create_basic_setup(anki_db, sidecar_db)
    cids = []
    for idx, q in enumerate((-1, -3, -2)):
        _, cards = _add_note(anki_db, sidecar_db, did, ntid, [f"w{idx}", f"m{idx}"], rng_seed=50 + idx)
        cid = cards[0]["id"]
        cids.append((cid, q))
        _commit_review(
            anki_db,
            sidecar_db,
            card_id=cid,
            now_epoch_ms=DEFAULT_CLOCK_MS + 1000 + idx,
            ease=3,
            rev_type=0,
            time_ms=100,
            next_card_type=0,
            next_queue=q,
            next_due=idx + 1,
            next_ivl=0,
            next_factor=0,
            next_reps=0,
            next_lapses=0,
            next_left=0,
        )
    conn = oracles.open_sqlite_readonly(anki_db)
    try:
        for cid, expected_q in cids:
            q_val = conn.execute("SELECT queue FROM cards WHERE id = ?", (cid,)).fetchone()[0]
            assert q_val == expected_q
    finally:
        conn.close()


# ---------------------------------------------------------------------------
# R1.7 notes SHA-1 csum & CRUD/dup-scope APIs
# ---------------------------------------------------------------------------


@e2e_case("T1-R1.7-01", 1, "R1.7", "notes.csum matches Anki SHA-1 HTML-stripped sfld")
def test_r1_7_notes_csum_sha1_html_stripped(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    did, ntid = _create_basic_setup(anki_db, sidecar_db)
    raw_sfld = '<b>食</b>べる<img src="a.png">[sound:x.mp3]'
    note, _ = _add_note(anki_db, sidecar_db, did, ntid, [raw_sfld, "to eat"])
    expected = oracles.compute_anki_csum(raw_sfld)
    # Upstream keeps the padded image filename and the [sound:] reference.
    assert oracles.strip_html(raw_sfld) == "食べる a.png [sound:x.mp3]"
    assert expected == int(hashlib.sha1("食べる a.png [sound:x.mp3]".encode("utf-8")).hexdigest()[:8], 16)
    assert note["checksum"] == expected
    conn = oracles.open_sqlite_readonly(anki_db)
    try:
        db_csum = conn.execute("SELECT csum FROM notes WHERE id = ?", (note["id"],)).fetchone()[0]
    finally:
        conn.close()
    assert db_csum == expected


@e2e_case("T1-R1.7-02", 1, "R1.7", "notes.guid 10-char Base91 uniqueness & \\x1f joining")
def test_r1_7_guid_uniqueness_and_x1f_joining(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    did, ntid = _create_basic_setup(anki_db, sidecar_db)
    guids = []
    for i in range(20):
        note, _ = _add_note(anki_db, sidecar_db, did, ntid, [f"word_{i}", f"meaning_{i}"], rng_seed=700 + i)
        assert len(note["guid"]) == 10
        guids.append(note["guid"])
    assert len(set(guids)) == 20
    conn = oracles.open_sqlite_readonly(anki_db)
    try:
        flds_rows = [r[0] for r in conn.execute("SELECT flds FROM notes ORDER BY id").fetchall()]
    finally:
        conn.close()
    assert all("\x1f" in f for f in flds_rows)


@e2e_case("T1-R1.7-03", 1, "R1.7", "update_note_fields updates flds, sfld, csum, mod, usn")
def test_r1_7_update_note_fields(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    did, ntid = _create_basic_setup(anki_db, sidecar_db)
    note, _ = _add_note(anki_db, sidecar_db, did, ntid, ["古い", "old"])
    _call_core(
        "core-sync-delta",
        {"op": "mark_synced", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "new_usn": 5, "clock_ms": DEFAULT_CLOCK_MS},
    )
    new_clock = DEFAULT_CLOCK_MS + 50_000
    _call_core(
        "core-crud-note",
        {
            "op": "update_note_fields",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "note_id": note["id"],
            "fields": ["<i>新</i>しい", "new"],
            "clock_ms": new_clock,
        },
    )
    updated = _call_core(
        "core-crud-note",
        {"op": "get_note", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "note_id": note["id"]},
    )
    assert updated["fields"] == ["<i>新</i>しい", "new"]
    assert updated["checksum"] == oracles.compute_anki_csum("新しい")
    assert updated["usn"] == -1
    assert updated["mod_secs"] == new_clock // 1000


@e2e_case("T1-R1.7-04", 1, "R1.7", "add_tags / remove_tags / list_tags normalization")
def test_r1_7_tags_normalization(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    did, ntid = _create_basic_setup(anki_db, sidecar_db)
    note, _ = _add_note(anki_db, sidecar_db, did, ntid, ["語彙", "vocabulary"])
    _call_core(
        "core-crud-note",
        {
            "op": "add_tags",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "note_ids": [note["id"]],
            "tags": ["JLPT::N3", "vocab"],
        },
    )
    _call_core(
        "core-crud-note",
        {
            "op": "remove_tags",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "note_ids": [note["id"]],
            "tags": ["vocab"],
        },
    )
    conn = oracles.open_sqlite_readonly(anki_db)
    try:
        raw_tags = conn.execute("SELECT tags FROM notes WHERE id = ?", (note["id"],)).fetchone()[0]
    finally:
        conn.close()
    assert raw_tags == " JLPT::N3 "
    all_tags = _call_core("core-crud-note", {"op": "list_tags", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    # Upstream keeps a tag registered after removing it from every note (Check Database
    # or "clear unused tags" prunes it), and Mata matches.
    assert sorted(all_tags, key=str.lower) == ["JLPT::N3", "vocab"]


@e2e_case("T1-R1.7-05", 1, "R1.7", "delete_notes removes note+cards and writes graves")
def test_r1_7_delete_notes_writes_graves(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    did, ntid = _create_basic_setup(
        anki_db,
        sidecar_db,
        templates=[
            {"name": "C1", "qfmt": "{{Front}}", "afmt": "{{Back}}"},
            {"name": "C2", "qfmt": "{{Back}}", "afmt": "{{Front}}"},
        ],
    )
    note, cards = _add_note(anki_db, sidecar_db, did, ntid, ["削除", "delete"])
    _call_core(
        "core-crud-note",
        {"op": "delete_notes", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "note_ids": [note["id"]]},
    )
    conn = oracles.open_sqlite_readonly(anki_db)
    try:
        assert conn.execute("SELECT COUNT(*) FROM notes WHERE id = ?", (note["id"],)).fetchone()[0] == 0
        assert conn.execute("SELECT COUNT(*) FROM cards WHERE nid = ?", (note["id"],)).fetchone()[0] == 0
        graves = conn.execute("SELECT oid, type FROM graves ORDER BY type, oid").fetchall()
    finally:
        conn.close()
    expected_graves = sorted([(c["id"], 0) for c in cards] + [(note["id"], 1)], key=lambda x: (x[1], x[0]))
    assert graves == expected_graves


# ---------------------------------------------------------------------------
# R1.8 Schema v18 metadata BLOB/config handling
# ---------------------------------------------------------------------------


@e2e_case("T1-R1.8-01", 1, "R1.8", "Notetype fields & templates persisted in notetypes/fields/templates")
def test_r1_8_notetype_fields_and_templates(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    fields = ["Expression", "Reading", "Sentence", "Audio", "Glossary"]
    templates = [
        {"name": "Recognition", "qfmt": "{{Expression}}", "afmt": "{{Glossary}}"},
        {"name": "Listening", "qfmt": "{{Audio}}", "afmt": "{{Expression}}<br>{{Glossary}}"},
    ]
    _, ntid = _create_basic_setup(anki_db, sidecar_db, notetype_name="Lapis5", fields=fields, templates=templates)
    conn = oracles.open_sqlite_readonly(anki_db)
    try:
        db_fields = conn.execute("SELECT ord, name FROM fields WHERE ntid = ? ORDER BY ord", (ntid,)).fetchall()
        db_tpls = conn.execute("SELECT ord, name FROM templates WHERE ntid = ? ORDER BY ord", (ntid,)).fetchall()
    finally:
        conn.close()
    assert db_fields == list(enumerate(fields))
    assert db_tpls == [(0, "Recognition"), (1, "Listening")]


@e2e_case("T1-R1.8-02", 1, "R1.8", "Deck hierarchy (Parent::Child::Leaf) persistence")
def test_r1_8_deck_hierarchy_persistence(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    _call_core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    for name in ("Japanese", "Japanese::Mining", "Japanese::Mining::Lapis"):
        _call_core("core-crud-note", {"op": "create_deck", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "name": name})
    reopened = _call_core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    names = [d["name"] for d in reopened["decks"]]
    for expected in ("Default", "Japanese", "Japanese::Mining", "Japanese::Mining::Lapis"):
        assert expected in names


@e2e_case("T1-R1.8-03", 1, "R1.8", "deck_config protobuf/JSON roundtrip")
def test_r1_8_deck_config_roundtrip(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    _call_core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    cfg_blob = list(json.dumps({"new": {"perDay": 25}, "rev": {"perDay": 200}}).encode("utf-8"))
    _call_core(
        "core-sync-delta",
        {
            "op": "apply_changes",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "changes": {
                "notetypes": [],
                "fields": [],
                "templates": [],
                "decks": [],
                "deck_config": [{"id": 2001, "name": "JapanesePreset", "mtime_secs": 1700000100, "usn": -1, "config": cfg_blob}],
                "config": [],
                "tags": [],
            },
        },
    )
    extracted = _call_core(
        "core-sync-delta",
        {"op": "extract_changes", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "since_usn": 0},
    )
    dconfs = [dc for dc in extracted["deck_config"] if dc["id"] == 2001]
    assert len(dconfs) == 1
    assert dconfs[0]["name"] == "JapanesePreset"
    assert dconfs[0]["config"] == cfg_blob


@e2e_case("T1-R1.8-04", 1, "R1.8", "Global config key-value BLOB persistence")
def test_r1_8_global_config_persistence(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    _call_core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    val_blob = list(b'{"schedVer":2,"rollover":4}')
    _call_core(
        "core-sync-delta",
        {
            "op": "apply_changes",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "changes": {
                "notetypes": [],
                "fields": [],
                "templates": [],
                "decks": [],
                "deck_config": [],
                "config": [{"key": "schedVer", "usn": -1, "mtime_secs": 1700000200, "val": val_blob}],
                "tags": [],
            },
        },
    )
    conn = oracles.open_sqlite_readonly(anki_db)
    try:
        row = conn.execute("SELECT key, usn, mtime_secs, val FROM config WHERE key = 'schedVer'").fetchone()
    finally:
        conn.close()
    assert row == ("schedVer", -1, 1700000200, bytes(val_blob))


@e2e_case("T1-R1.8-05", 1, "R1.8", "tags table metadata (collapsed, config) roundtrip")
def test_r1_8_tags_table_metadata_roundtrip(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    _call_core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    _call_core(
        "core-sync-delta",
        {
            "op": "apply_changes",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "changes": {
                "notetypes": [],
                "fields": [],
                "templates": [],
                "decks": [],
                "deck_config": [],
                "config": [],
                "tags": [{"tag": "JLPT::N2", "usn": -1, "collapsed": 1, "config": list(b"cfg")}],
            },
        },
    )
    extracted = _call_core(
        "core-sync-delta",
        {"op": "extract_changes", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "since_usn": 0},
    )
    assert any(t["tag"] == "JLPT::N2" and t["collapsed"] == 1 for t in extracted["tags"])


# ---------------------------------------------------------------------------
# R1.9 MediaStore, sanityCheck2 & sync delta APIs
# ---------------------------------------------------------------------------


@e2e_case("T1-R1.9-01", 1, "R1.9", "InMemoryMediaStore CRUD & deterministic sorted list_media")
def test_r1_9_in_memory_media_store(ctx: E2EContext) -> None:
    res = _call_core(
        "core-media-store",
        {
            "op": "in_memory_roundtrip",
            "files": {"z.png": b"png".hex(), "a.mp3": b"mp3".hex(), "m.jpg": b"jpg".hex()},
            "delete_keys": ["m.jpg"],
        },
    )
    assert res["files"] == ["a.mp3", "z.png"]


@e2e_case("T1-R1.9-02", 1, "R1.9", "FsMediaStore persistence across process/instance restart")
def test_r1_9_fs_media_store_persistence(ctx: E2EContext) -> None:
    media_dir = ctx.make_subdir("fs_media")
    payload = bytes(range(256))
    _call_core(
        "core-media-store",
        {"op": "fs_put", "media_dir": str(media_dir), "filename": "bin.dat", "bytes_hex": payload.hex()},
    )
    got = _call_core("core-media-store", {"op": "fs_get", "media_dir": str(media_dir), "filename": "bin.dat"})
    assert bytes.fromhex(got["bytes_hex"]) == payload
    listed = _call_core("core-media-store", {"op": "fs_list", "media_dir": str(media_dir)})
    assert listed["files"] == ["bin.dat"]


@e2e_case("T1-R1.9-03", 1, "R1.9", "compute_sanity_counts accuracy")
def test_r1_9_compute_sanity_counts(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    did, ntid = _create_basic_setup(anki_db, sidecar_db)
    n1, c1 = _add_note(anki_db, sidecar_db, did, ntid, ["a", "1"], rng_seed=1)
    n2, c2 = _add_note(anki_db, sidecar_db, did, ntid, ["b", "2"], rng_seed=2)
    n3, _ = _add_note(anki_db, sidecar_db, did, ntid, ["c", "3"], rng_seed=3)
    _commit_review(
        anki_db,
        sidecar_db,
        card_id=c2[0]["id"],
        now_epoch_ms=DEFAULT_CLOCK_MS + 1000,
        ease=3,
        rev_type=1,
        time_ms=1000,
        next_card_type=2,
        next_queue=2,
        next_due=0,
        next_ivl=1,
        next_factor=2500,
        next_reps=1,
        next_lapses=0,
        next_left=0,
    )
    _call_core("core-crud-note", {"op": "delete_notes", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "note_ids": [n3["id"]]})
    counts = _call_core("core-sync-delta", {"op": "compute_sanity", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    assert counts["notes"] == 2
    assert counts["cards"] == 2
    assert counts["revlog"] == 1
    assert counts["graves"] == 2
    assert counts["due_counts"] == [1, 0, 1]


@e2e_case("T1-R1.9-04", 1, "R1.9", "extract_changes_since_usn & extract_chunk pagination")
def test_r1_9_extract_changes_and_chunk(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    did, ntid = _create_basic_setup(anki_db, sidecar_db)
    for i in range(10):
        _add_note(anki_db, sidecar_db, did, ntid, [f"term_{i}", f"def_{i}"], rng_seed=900 + i)
    changes = _call_core(
        "core-sync-delta",
        {"op": "extract_changes", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "since_usn": 0},
    )
    assert any(d["id"] == did for d in changes["decks"])
    chunk = _call_core(
        "core-sync-delta",
        {"op": "extract_chunk", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "since_usn": 0, "max_bytes": 65536, "cursor": 0},
    )
    assert len(chunk["notes"]) == 10
    assert len(chunk["cards"]) == 10


@e2e_case("T1-R1.9-05", 1, "R1.9", "mark_synced clears usn=-1 to server new_usn")
def test_r1_9_mark_synced(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    did, ntid = _create_basic_setup(anki_db, sidecar_db)
    n1, _ = _add_note(anki_db, sidecar_db, did, ntid, ["keep", "k"])
    n2, _ = _add_note(anki_db, sidecar_db, did, ntid, ["drop", "d"], rng_seed=43)
    _call_core("core-crud-note", {"op": "delete_notes", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "note_ids": [n2["id"]]})

    res = _call_core(
        "core-sync-delta",
        {"op": "mark_synced", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "new_usn": 7},
    )
    assert res["synced_usn"] == 7
    conn = oracles.open_sqlite_readonly(anki_db)
    try:
        assert conn.execute("SELECT usn FROM col WHERE id = 1").fetchone()[0] == 7
        assert conn.execute("SELECT usn FROM notes WHERE id = ?", (n1["id"],)).fetchone()[0] == 7
        assert conn.execute("SELECT COUNT(*) FROM graves").fetchone()[0] == 0
    finally:
        conn.close()


# ---------------------------------------------------------------------------
# R1.10 mata_state.db sidecar isolation
# ---------------------------------------------------------------------------


@e2e_case("T1-R1.10-01", 1, "R1.10", "mata_state.db physically separate from Anki SQLite DB")
def test_r1_10_sidecar_physically_separate(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    _call_core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    counts = oracles.assert_sidecar_isolated(anki_db, sidecar_db)
    assert counts["rwkv_states"] == 0


@e2e_case("T1-R1.10-02", 1, "R1.10", "rwkv_states upsert & read-back by (scope_kind, scope_id)")
def test_r1_10_rwkv_states_upsert_and_read(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    _call_core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    _call_core(
        "core-sidecar",
        {
            "op": "put_rwkv_state",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "state": {
                "scope_kind": 2,
                "scope_id": 101,
                "model_hash": "sha256:v1",
                "last_revlog_id": 10,
                "state_blob_hex": b"state-v1".hex(),
            },
        },
    )
    _call_core(
        "core-sidecar",
        {
            "op": "put_rwkv_state",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "state": {
                "scope_kind": 2,
                "scope_id": 101,
                "model_hash": "sha256:v2",
                "last_revlog_id": 25,
                "state_blob_hex": b"state-v2".hex(),
            },
        },
    )
    got = _call_core(
        "core-sidecar",
        {"op": "get_rwkv_state", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "scope_kind": 2, "scope_id": 101},
    )
    assert got["found"] is True
    assert got["model_hash"] == "sha256:v2"
    assert got["last_revlog_id"] == 25
    assert bytes.fromhex(got["state_blob_hex"]) == b"state-v2"


@e2e_case("T1-R1.10-03", 1, "R1.10", "undo_checkpoints stored strictly in mata_state.db")
def test_r1_10_undo_checkpoints_in_sidecar_only(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    did, ntid = _create_basic_setup(anki_db, sidecar_db)
    _, cards = _add_note(anki_db, sidecar_db, did, ntid, ["チェック", "check"])
    cid = cards[0]["id"]
    for i in range(3):
        _commit_review(
            anki_db,
            sidecar_db,
            card_id=cid,
            now_epoch_ms=DEFAULT_CLOCK_MS + (i + 1) * 1000,
            ease=3,
            rev_type=1,
            time_ms=1000,
            next_card_type=2,
            next_queue=2,
            next_due=i + 1,
            next_ivl=i + 1,
            next_factor=2500,
            next_reps=i + 1,
            next_lapses=0,
            next_left=0,
        )
    sc = oracles.assert_sidecar_isolated(anki_db, sidecar_db)
    assert sc["undo_checkpoints"] == 3


@e2e_case("T1-R1.10-04", 1, "R1.10", "mata_meta key-value persistence in mata_state.db")
def test_r1_10_mata_meta_persistence(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    _call_core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    conn = oracles.connect_anki(str(sidecar_db))
    try:
        conn.execute("INSERT INTO mata_meta (key, val) VALUES ('scheduler_mode', 'rwkv_instant')")
        conn.commit()
    finally:
        conn.close()
    _call_core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    sc = oracles.assert_sidecar_isolated(anki_db, sidecar_db)
    assert sc["mata_meta"] == 1
    ro = oracles.open_sqlite_readonly(sidecar_db)
    try:
        val = ro.execute("SELECT val FROM mata_meta WHERE key = 'scheduler_mode'").fetchone()[0]
    finally:
        ro.close()
    assert val == "rwkv_instant"


@e2e_case("T1-R1.10-05", 1, "R1.10", "export_sqlite_bytes excludes mata_state.db entirely")
def test_r1_10_export_sqlite_excludes_sidecar(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    did, ntid = _create_basic_setup(anki_db, sidecar_db)
    _, cards = _add_note(anki_db, sidecar_db, did, ntid, ["分離", "isolation"])
    _commit_review(
        anki_db,
        sidecar_db,
        card_id=cards[0]["id"],
        now_epoch_ms=DEFAULT_CLOCK_MS + 1000,
        ease=3,
        rev_type=1,
        time_ms=1000,
        next_card_type=2,
        next_queue=2,
        next_due=2,
        next_ivl=2,
        next_factor=2500,
        next_reps=1,
        next_lapses=0,
        next_left=0,
        rwkv_state={
            "scope_kind": 2,
            "scope_id": cards[0]["id"],
            "model_hash": "hash1",
            "last_revlog_id": 1,
            "state_blob_hex": b"secret-rwkv".hex(),
        },
    )
    exported_path = ctx.temp_path("exported.sqlite")
    _call_core(
        "core-sync-delta",
        {
            "op": "export_sqlite",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "out_sqlite_path": str(exported_path),
        },
    )
    oracles.assert_schema_v18_pure(exported_path, require_defaults=True)


# ---------------------------------------------------------------------------
# R1.11 revlog commit & atomic LIFO undo
# ---------------------------------------------------------------------------


@e2e_case("T1-R1.11-01", 1, "R1.11", "commit_review creates revlog, updates cards, stores checkpoint")
def test_r1_11_commit_review(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    did, ntid = _create_basic_setup(anki_db, sidecar_db)
    _, cards = _add_note(anki_db, sidecar_db, did, ntid, ["記録", "record"])
    cid = cards[0]["id"]
    rev = _commit_review(
        anki_db,
        sidecar_db,
        card_id=cid,
        now_epoch_ms=DEFAULT_CLOCK_MS + 5000,
        ease=3,
        rev_type=0,
        time_ms=2100,
        next_card_type=2,
        next_queue=2,
        next_due=3,
        next_ivl=3,
        next_factor=2500,
        next_reps=1,
        next_lapses=0,
        next_left=0,
        rwkv_state={
            "scope_kind": 2,
            "scope_id": cid,
            "model_hash": "m1",
            "last_revlog_id": 99,
            "state_blob_hex": b"rwkv-after".hex(),
        },
    )
    assert rev["card_id"] == cid
    assert rev["ease"] == 3
    card_after = _call_core("core-crud-note", {"op": "get_card", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "card_id": cid})
    assert card_after["reps"] == 1
    rwkv = _call_core("core-sidecar", {"op": "get_rwkv_state", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "scope_kind": 2, "scope_id": cid})
    assert rwkv["found"] is True


@e2e_case("T1-R1.11-02", 1, "R1.11", "undo_last_review atomically restores cards, revlog, rwkv_states")
def test_r1_11_undo_last_review_atomic(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    did, ntid = _create_basic_setup(anki_db, sidecar_db)
    _, cards = _add_note(anki_db, sidecar_db, did, ntid, ["取消", "undo"])
    cid = cards[0]["id"]
    card_before = _call_core("core-crud-note", {"op": "get_card", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "card_id": cid})
    _call_core(
        "core-sidecar",
        {
            "op": "put_rwkv_state",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "state": {"scope_kind": 2, "scope_id": cid, "model_hash": "m0", "last_revlog_id": 0, "state_blob_hex": b"before".hex()},
        },
    )
    _commit_review(
        anki_db,
        sidecar_db,
        card_id=cid,
        now_epoch_ms=DEFAULT_CLOCK_MS + 5000,
        ease=3,
        rev_type=0,
        time_ms=1500,
        next_card_type=2,
        next_queue=2,
        next_due=3,
        next_ivl=3,
        next_factor=2500,
        next_reps=1,
        next_lapses=0,
        next_left=0,
        rwkv_state={"scope_kind": 2, "scope_id": cid, "model_hash": "m0", "last_revlog_id": 1, "state_blob_hex": b"after".hex()},
    )
    _call_core("core-review-undo", {"op": "undo_last_review", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})

    card_restored = _call_core("core-crud-note", {"op": "get_card", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "card_id": cid})
    assert card_restored == card_before
    conn = oracles.open_sqlite_readonly(anki_db)
    try:
        assert conn.execute("SELECT COUNT(*) FROM revlog").fetchone()[0] == 0
    finally:
        conn.close()
    rwkv = _call_core("core-sidecar", {"op": "get_rwkv_state", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "scope_kind": 2, "scope_id": cid})
    assert bytes.fromhex(rwkv["state_blob_hex"]) == b"before"


@e2e_case("T1-R1.11-03", 1, "R1.11", "Multi-step LIFO undo order across 3 reviews")
def test_r1_11_lifo_undo_order(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    did, ntid = _create_basic_setup(anki_db, sidecar_db)
    _, c1_list = _add_note(anki_db, sidecar_db, did, ntid, ["c1", "1"], rng_seed=11)
    _, c2_list = _add_note(anki_db, sidecar_db, did, ntid, ["c2", "2"], rng_seed=12)
    c1, c2 = c1_list[0]["id"], c2_list[0]["id"]

    r1 = _commit_review(anki_db, sidecar_db, card_id=c1, now_epoch_ms=DEFAULT_CLOCK_MS + 1000, ease=3, rev_type=0, time_ms=1000, next_card_type=2, next_queue=2, next_due=1, next_ivl=1, next_factor=2500, next_reps=1, next_lapses=0, next_left=0)
    r2 = _commit_review(anki_db, sidecar_db, card_id=c2, now_epoch_ms=DEFAULT_CLOCK_MS + 2000, ease=3, rev_type=0, time_ms=1000, next_card_type=2, next_queue=2, next_due=1, next_ivl=1, next_factor=2500, next_reps=1, next_lapses=0, next_left=0)
    r3 = _commit_review(anki_db, sidecar_db, card_id=c1, now_epoch_ms=DEFAULT_CLOCK_MS + 3000, ease=4, rev_type=1, time_ms=900, next_card_type=2, next_queue=2, next_due=5, next_ivl=4, next_factor=2650, next_reps=2, next_lapses=0, next_left=0)

    u1 = _call_core("core-review-undo", {"op": "undo_last_review", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    assert u1["removed_revlog_id"] == r3["id"]
    assert u1["restored_card"]["id"] == c1 and u1["restored_card"]["reps"] == 1

    u2 = _call_core("core-review-undo", {"op": "undo_last_review", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    assert u2["removed_revlog_id"] == r2["id"]
    assert u2["restored_card"]["id"] == c2 and u2["restored_card"]["reps"] == 0

    u3 = _call_core("core-review-undo", {"op": "undo_last_review", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    assert u3["removed_revlog_id"] == r1["id"]
    assert u3["restored_card"]["id"] == c1 and u3["restored_card"]["reps"] == 0


@e2e_case("T1-R1.11-04", 1, "R1.11", "clear_undo_checkpoints on collection sync")
def test_r1_11_clear_undo_checkpoints_on_sync(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    did, ntid = _create_basic_setup(anki_db, sidecar_db)
    _, cards = _add_note(anki_db, sidecar_db, did, ntid, ["同期", "sync"])
    _commit_review(anki_db, sidecar_db, card_id=cards[0]["id"], now_epoch_ms=DEFAULT_CLOCK_MS + 1000, ease=3, rev_type=0, time_ms=1000, next_card_type=2, next_queue=2, next_due=1, next_ivl=1, next_factor=2500, next_reps=1, next_lapses=0, next_left=0)
    _call_core("core-review-undo", {"op": "clear_undo_checkpoints", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    resp = _call_core("core-review-undo", {"op": "undo_last_review", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)}, check=False)
    assert resp["ok"] is False


@e2e_case("T1-R1.11-05", 1, "R1.11", "commit_review updates cards.mod and usn=-1")
def test_r1_11_commit_review_sets_mod_and_usn(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    did, ntid = _create_basic_setup(anki_db, sidecar_db)
    _, cards = _add_note(anki_db, sidecar_db, did, ntid, ["更新", "update"])
    cid = cards[0]["id"]
    _call_core("core-sync-delta", {"op": "mark_synced", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "new_usn": 5})
    rev_ms = DEFAULT_CLOCK_MS + 120_000
    rev = _commit_review(anki_db, sidecar_db, card_id=cid, now_epoch_ms=rev_ms, ease=3, rev_type=0, time_ms=1000, next_card_type=2, next_queue=2, next_due=1, next_ivl=1, next_factor=2500, next_reps=1, next_lapses=0, next_left=0)
    assert rev["usn"] == -1
    card = _call_core("core-crud-note", {"op": "get_card", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "card_id": cid})
    assert card["usn"] == -1
    assert card["mod_secs"] == rev_ms // 1000


# ---------------------------------------------------------------------------
# R1.12 Anki search query parser
# ---------------------------------------------------------------------------


@e2e_case("T1-R1.12-01", 1, "R1.12", "deck: & tag: hierarchical prefix matching")
def test_r1_12_deck_and_tag_prefix_matching(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    d_parent, ntid = _create_basic_setup(anki_db, sidecar_db, deck_name="Japanese::Kaishi")
    d_child = _call_core("core-crud-note", {"op": "create_deck", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "name": "Japanese::Kaishi::Verbs"})["id"]
    d_other = _call_core("core-crud-note", {"op": "create_deck", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "name": "English"})["id"]

    n1, _ = _add_note(anki_db, sidecar_db, d_parent, ntid, ["本", "book"], ["JLPT::N5"], rng_seed=1)
    n2, _ = _add_note(anki_db, sidecar_db, d_child, ntid, ["食べる", "eat"], ["JLPT::N3::Core"], rng_seed=2)
    _add_note(anki_db, sidecar_db, d_other, ntid, ["apple", "fruit"], ["JLPT::N3"], rng_seed=3)

    res = _call_core("core-search", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "query": "deck:Japanese::Kaishi tag:JLPT::N3"})
    assert res["note_ids"] == [n2["id"]]
    all_kaishi = _call_core("core-search", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "query": "deck:Japanese::Kaishi"})
    assert all_kaishi["note_ids"] == sorted([n1["id"], n2["id"]])


@e2e_case("T1-R1.12-02", 1, "R1.12", "note:, card:, mid:, cid:, nid: identity filters")
def test_r1_12_identity_filters(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    did, ntid = _create_basic_setup(
        anki_db,
        sidecar_db,
        notetype_name="DualCard",
        templates=[
            {"name": "Forward", "qfmt": "{{Front}}", "afmt": "{{Back}}"},
            {"name": "Reverse", "qfmt": "{{Back}}", "afmt": "{{Front}}"},
        ],
    )
    n1, c1 = _add_note(anki_db, sidecar_db, did, ntid, ["星", "star"], rng_seed=21)
    _add_note(anki_db, sidecar_db, did, ntid, ["月", "moon"], rng_seed=22)

    assert _call_core("core-search", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "query": f"nid:{n1['id']}"})["note_ids"] == [n1["id"]]
    assert _call_core("core-search", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "query": f"cid:{c1[1]['id']}"})["card_ids"] == [c1[1]["id"]]
    assert _call_core("core-search", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "query": "note:DualCard card:Reverse"})["card_ids"] == sorted(
        [r for r in _call_core("core-search", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "query": "card:Reverse"})["card_ids"]]
    )
    assert len(_call_core("core-search", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "query": f"mid:{ntid}"})["note_ids"]) == 2


@e2e_case("T1-R1.12-03", 1, "R1.12", "is: & flag: & prop: state/property filters")
def test_r1_12_state_and_property_filters(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    did, ntid = _create_basic_setup(anki_db, sidecar_db)
    _, c_due = _add_note(anki_db, sidecar_db, did, ntid, ["due", "1"], rng_seed=31)
    _, c_susp = _add_note(anki_db, sidecar_db, did, ntid, ["susp", "2"], rng_seed=32)

    _commit_review(anki_db, sidecar_db, card_id=c_due[0]["id"], now_epoch_ms=DEFAULT_CLOCK_MS + 1000, ease=3, rev_type=1, time_ms=1000, next_card_type=2, next_queue=2, next_due=0, next_ivl=15, next_factor=2500, next_reps=3, next_lapses=1, next_left=0)
    _commit_review(anki_db, sidecar_db, card_id=c_susp[0]["id"], now_epoch_ms=DEFAULT_CLOCK_MS + 1000, ease=3, rev_type=0, time_ms=100, next_card_type=0, next_queue=-1, next_due=1, next_ivl=0, next_factor=0, next_reps=0, next_lapses=0, next_left=0)

    conn = oracles.connect_anki(str(anki_db))
    try:
        conn.execute("UPDATE cards SET flags = 1 WHERE id = ?", (c_due[0]["id"],))
        conn.commit()
    finally:
        conn.close()

    assert _call_core("core-search", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "query": "is:due prop:ivl>=10 prop:lapses>0 flag:1", "clock_ms": DEFAULT_CLOCK_MS + 86_400_000})["card_ids"] == [c_due[0]["id"]]
    assert _call_core("core-search", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "query": "is:suspended"})["card_ids"] == [c_susp[0]["id"]]


@e2e_case("T1-R1.12-04", 1, "R1.12", "Date, regex, word & no-combining filters (added:, rated:, edited:, introduced:, re:, w:, nc:)")
def test_r1_12_date_regex_word_count_filters(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    did, ntid = _create_basic_setup(
        anki_db,
        sidecar_db,
        notetype_name="TwoCards",
        templates=[
            {"name": "C1", "qfmt": "{{Front}}", "afmt": "{{Back}}"},
            {"name": "C2", "qfmt": "{{Back}}", "afmt": "{{Front}}"},
        ],
    )
    n1, c1 = _add_note(anki_db, sidecar_db, did, ntid, ["食べる", "eat bread café"], rng_seed=41, clock_ms=DEFAULT_CLOCK_MS)
    _commit_review(anki_db, sidecar_db, card_id=c1[0]["id"], now_epoch_ms=DEFAULT_CLOCK_MS + 1000, ease=3, rev_type=0, time_ms=1000, next_card_type=2, next_queue=2, next_due=1, next_ivl=1, next_factor=2500, next_reps=1, next_lapses=0, next_left=0)

    for q in ("added:1", "rated:1", "edited:1", "introduced:1", "re:食.*る", "w:bread", "nc:cafe"):
        res = _call_core("core-search", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "query": q, "clock_ms": DEFAULT_CLOCK_MS + 2000})
        assert n1["id"] in res["note_ids"], f"expected note {n1['id']} for query {q!r}, got {res}"

    bare_cafe = _call_core("core-search", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "query": "cafe", "clock_ms": DEFAULT_CLOCK_MS + 2000})
    assert n1["id"] not in bare_cafe["note_ids"], f"expected bare 'cafe' not to match 'café' without nc:, got {bare_cafe}"


@e2e_case("T1-R1.12-05", 1, "R1.12", "Field filter (Front:value), OR, negation -, grouping (...), escaping")
def test_r1_12_boolean_grouping_field_and_escaping(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _paths(ctx)
    d_a, ntid = _create_basic_setup(anki_db, sidecar_db, deck_name="DeckA", fields=["Expression", "Glossary"])
    d_b = _call_core("core-crud-note", {"op": "create_deck", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "name": "DeckB"})["id"]
    d_c = _call_core("core-crud-note", {"op": "create_deck", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "name": "DeckC"})["id"]

    n_match, _ = _add_note(anki_db, sidecar_db, d_a, ntid, ["食 べる", "eat 100* foo:bar"], ["keep"], rng_seed=51)
    _add_note(anki_db, sidecar_db, d_b, ntid, ["食 べる", "skip"], ["skip"], allow_duplicate=True, rng_seed=52)
    n_other, _ = _add_note(anki_db, sidecar_db, d_c, ntid, ["食 べる", "other 100x"], ["keep"], allow_duplicate=True, rng_seed=53)

    res = _call_core(
        "core-search",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "query": '(deck:DeckA OR deck:DeckB) -tag:skip Expression:"食 べる"',
        },
    )
    assert res["note_ids"] == [n_match["id"]]

    esc_colon = _call_core(
        "core-search",
        {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "query": r"foo\:bar"},
    )
    assert esc_colon["note_ids"] == [n_match["id"]]

    esc_star = _call_core(
        "core-search",
        {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "query": r"100\*"},
    )
    assert esc_star["note_ids"] == [n_match["id"]]

    unesc_star = _call_core(
        "core-search",
        {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "query": "*100*"},
    )
    assert sorted(unesc_star["note_ids"]) == sorted([n_match["id"], n_other["id"]])
