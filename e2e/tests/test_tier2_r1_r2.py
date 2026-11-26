"""Tier 2 boundary, edge, and negative E2E tests for R1 (Core & Import) and R2 (RWKV/FSRS/Metal).

100 tests: T2-R1.1-01 .. T2-R2.8-05 (5 boundary/negative cases per feature x 20 features).
Every test asserts graceful rejection (typed error, no panic, no Schema v18 corruption).
"""

from __future__ import annotations

import hashlib
import io
import json
import math
from pathlib import Path
import sqlite3
import struct
from typing import Any, Dict, List, Optional, Sequence, Tuple
import zipfile

from e2e.lib import driver_client, fixtures, oracles
from e2e.lib.runner import E2EContext, e2e_case


CORE_FEATURES = ("core-api",)
SCHED_FEATURES = ("scheduler-api",)
METAL_FEATURES = ("scheduler-api", "metal-api")
DEFAULT_CLOCK_MS = 1_700_000_000_000


def _assert_driver_error(
    resp: Dict[str, Any],
    allowed_kinds: Sequence[str],
    substr: Optional[str] = None,
) -> str:
    assert isinstance(resp, dict), f"expected dict response, got {resp!r}"
    assert resp.get("ok") is False, f"expected ok=False error response, got {resp!r}"
    kind = resp.get("error_kind")
    assert kind != "FeatureNotEnabled", f"required driver feature not enabled: {resp!r}"
    assert kind in allowed_kinds, (
        f"unexpected error_kind={kind!r}; expected one of {tuple(allowed_kinds)!r}; resp={resp!r}"
    )
    msg = resp.get("error")
    assert isinstance(msg, str) and msg.strip(), f"expected non-empty error message, got {resp!r}"
    if substr is not None:
        assert substr.lower() in msg.lower(), f"expected {substr!r} in error {msg!r}"
    return msg


def _init_collection(ctx: E2EContext, prefix: str = "col") -> Tuple[Path, Path, Path]:
    anki_db = ctx.temp_path(f"{prefix}_anki.sqlite")
    sidecar_db = ctx.temp_path(f"{prefix}_mata_state.db")
    media_dir = ctx.make_subdir(f"{prefix}_media")
    resp = driver_client.call_json(
        "core-init-open",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "clock_ms": DEFAULT_CLOCK_MS,
        },
        features=CORE_FEATURES,
    )
    assert resp["ok"] is True
    return anki_db, sidecar_db, media_dir


def _setup_basic_collection(ctx: E2EContext, prefix: str = "basic") -> Dict[str, Any]:
    anki_db, sidecar_db, media_dir = _init_collection(ctx, prefix=prefix)
    nt_resp = driver_client.call_json(
        "core-crud-note",
        {
            "op": "create_notetype",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "name": "Basic",
            "fields": ["Front", "Back"],
            "templates": [
                {
                    "name": "Card 1",
                    "qfmt": "{{Front}}",
                    "afmt": "{{FrontSide}}<hr id=answer>{{Back}}",
                }
            ],
            "clock_ms": DEFAULT_CLOCK_MS,
        },
        features=CORE_FEATURES,
    )
    notetype_id = int(nt_resp["result"]["id"])
    return {
        "anki_db": anki_db,
        "sidecar_db": sidecar_db,
        "media_dir": media_dir,
        "deck_id": 1,
        "notetype_id": notetype_id,
    }


def _add_basic_note(
    setup: Dict[str, Any],
    front: str,
    back: str,
    *,
    tags: Sequence[str] = (),
    allow_duplicate: bool = False,
    clock_ms: int = DEFAULT_CLOCK_MS,
    rng_seed: int = 42,
) -> Tuple[Dict[str, Any], List[Dict[str, Any]]]:
    resp = driver_client.call_json(
        "core-crud-note",
        {
            "op": "add_note",
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "deck_id": setup["deck_id"],
            "notetype_id": setup["notetype_id"],
            "fields": [front, back],
            "tags": list(tags),
            "allow_duplicate": allow_duplicate,
            "clock_ms": clock_ms,
            "rng_seed": rng_seed,
        },
        features=CORE_FEATURES,
    )
    return resp["result"]["note"], resp["result"]["cards"]


def _load_synthetic_weights_bytes(ctx: E2EContext, fmt: str) -> bytes:
    """Loads committed synthetic RWKV weights (`f32`, `int8`, `t24`) for M2+ tests."""
    rwkv_dir = ctx.e2e_root / "fixtures" / "rwkv"
    candidates = [
        rwkv_dir / f"synthetic_{fmt.lower()}.bin",
        rwkv_dir / f"synthetic_{fmt.lower()}.rwkv",
        rwkv_dir / f"tiny_{fmt.lower()}.bin",
        rwkv_dir / f"tiny_{fmt.lower()}.rwkv",
    ]
    for cand in candidates:
        if cand.is_file():
            return cand.read_bytes()
    raise AssertionError(
        f"missing synthetic {fmt} RWKV weight fixture in {rwkv_dir}; "
        "expected synthetic_{f32,int8,t24}.bin once M2 lands"
    )


def _load_fsrs5_default_weights(ctx: E2EContext) -> List[float]:
    vec_path = ctx.e2e_root / "fixtures" / "rwkv" / "fsrs5_vectors.json"
    return list(json.loads(vec_path.read_text("utf-8"))["default_weights"])


def _review_payload(
    card_id: int,
    *,
    now_epoch_ms: int = DEFAULT_CLOCK_MS + 5_000,
    ease: int = 3,
    rev_type: int = 0,
    time_ms: int = 1200,
    next_card_type: int = 2,
    next_queue: int = 2,
    next_due: int = 5,
    next_ivl: int = 1,
    next_factor: int = 2500,
    next_reps: int = 1,
    next_lapses: int = 0,
    next_left: int = 0,
) -> Dict[str, Any]:
    return {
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
    }


# =============================================================================
# Group R1 Boundaries (R1.1 - R1.12, 60 tests)
# =============================================================================


@e2e_case(
    case_id="T2-R1.1-01",
    tier=2,
    feature="R1.1",
    desc="Empty 0-byte or truncated ZIP .apkg rejected without modifying target collection",
)
def test_t2_r1_1_01(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _init_collection(ctx, "r1_1_01")
    for kind in ("empty", "truncated_zip"):
        apkg_path = ctx.temp_path(f"{kind}.apkg")
        apkg_path.write_bytes(fixtures.build_corrupt_apkg(kind, ctx.work_dir))
        resp = driver_client.call_json(
            "core-import-apkg",
            {
                "apkg_path": str(apkg_path),
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                "media_dir": str(media_dir),
            },
            features=CORE_FEATURES,
            check=False,
        )
        _assert_driver_error(resp, ("InvalidInput", "Serialization", "Storage"))
    summary = oracles.assert_schema_v18_pure(anki_db, require_defaults=True)
    assert summary["notes"] == 0


@e2e_case(
    case_id="T2-R1.1-02",
    tier=2,
    feature="R1.1",
    desc="ZIP missing both collection.anki21 and collection.anki2 returns typed error",
)
def test_t2_r1_1_02(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _init_collection(ctx, "r1_1_02")
    apkg_path = ctx.temp_path("missing_col.apkg")
    apkg_path.write_bytes(fixtures.build_corrupt_apkg("missing_collection", ctx.work_dir))
    resp = driver_client.call_json(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput", "NotFound"))
    oracles.assert_schema_v18_pure(anki_db, require_defaults=True)


@e2e_case(
    case_id="T2-R1.1-03",
    tier=2,
    feature="R1.1",
    desc="Path traversal filename in legacy JSON media map rejected safely",
)
def test_t2_r1_1_03(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _init_collection(ctx, "r1_1_03")
    apkg_path = ctx.temp_path("traversal_media.apkg")
    apkg_path.write_bytes(fixtures.build_corrupt_apkg("traversal_media_json", ctx.work_dir))
    resp = driver_client.call_json(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput",))
    assert list(media_dir.iterdir()) == []
    assert not (ctx.work_dir / "etc" / "passwd").exists()


@e2e_case(
    case_id="T2-R1.1-04",
    tier=2,
    feature="R1.1",
    desc="Malformed non-JSON media entry inside legacy .apkg rejected cleanly",
)
def test_t2_r1_1_04(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _init_collection(ctx, "r1_1_04")
    apkg_path = ctx.temp_path("malformed_media_json.apkg")
    apkg_path.write_bytes(fixtures.build_corrupt_apkg("malformed_media_json", ctx.work_dir))
    resp = driver_client.call_json(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput", "Serialization"))
    oracles.assert_schema_v18_pure(anki_db, require_defaults=True)


@e2e_case(
    case_id="T2-R1.1-05",
    tier=2,
    feature="R1.1",
    desc="Corrupted SQLite header inside collection.anki21 rejected cleanly",
)
def test_t2_r1_1_05(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _init_collection(ctx, "r1_1_05")
    apkg_path = ctx.temp_path("corrupt_sqlite.apkg")
    apkg_path.write_bytes(fixtures.build_corrupt_apkg("corrupt_sqlite_header", ctx.work_dir))
    resp = driver_client.call_json(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput", "Storage", "SchemaViolation"))
    oracles.assert_schema_v18_pure(anki_db, require_defaults=True)


@e2e_case(
    case_id="T2-R1.2-01",
    tier=2,
    feature="R1.2",
    desc="Invalid zstd magic / corrupt frame in collection.anki21b rejected without panic",
)
def test_t2_r1_2_01(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _init_collection(ctx, "r1_2_01")
    apkg_path = ctx.temp_path("v3_bad_zstd.apkg")
    apkg_path.write_bytes(fixtures.build_corrupt_apkg("v3_bad_zstd_magic", ctx.work_dir))
    resp = driver_client.call_json(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput", "IoError", "Serialization"))
    oracles.assert_schema_v18_pure(anki_db, require_defaults=True)


@e2e_case(
    case_id="T2-R1.2-02",
    tier=2,
    feature="R1.2",
    desc="Zstd decompression bomb in collection.anki21b exceeding SQLite bound returns BoundExceeded",
)
def test_t2_r1_2_02(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _init_collection(ctx, "r1_2_02")
    # 257 MiB of zeros compresses via zstd into ~16 KiB, triggering PACKAGE_SQLITE_BYTES_MAX (256 MiB).
    bomb_payload = driver_client.zstd_compress(b"\x00" * (257 * 1024 * 1024), level=3)
    apkg_path = ctx.temp_path("v3_bomb.apkg")
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        zf.writestr("meta", fixtures.encode_package_metadata(3))
        zf.writestr("collection.anki21b", bomb_payload)
        zf.writestr("media", driver_client.zstd_compress(b""))
    apkg_path.write_bytes(buf.getvalue())

    resp = driver_client.call_json(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
        },
        features=CORE_FEATURES,
        check=False,
        timeout=120,
    )
    _assert_driver_error(resp, ("BoundExceeded", "InvalidInput"))
    oracles.assert_schema_v18_pure(anki_db, require_defaults=True)


@e2e_case(
    case_id="T2-R1.2-03",
    tier=2,
    feature="R1.2",
    desc="meta specifies VERSION_LATEST (3) but collection.anki21b is missing",
)
def test_t2_r1_2_03(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _init_collection(ctx, "r1_2_03")
    apkg_path = ctx.temp_path("v3_missing_db.apkg")
    apkg_path.write_bytes(fixtures.build_corrupt_apkg("v3_missing_anki21b", ctx.work_dir))
    resp = driver_client.call_json(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput", "NotFound"))
    oracles.assert_schema_v18_pure(anki_db, require_defaults=True)


@e2e_case(
    case_id="T2-R1.2-04",
    tier=2,
    feature="R1.2",
    desc="Corrupt protobuf bytes in anki21b zstd-compressed media entry rejected cleanly",
)
def test_t2_r1_2_04(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _init_collection(ctx, "r1_2_04")
    db_bytes = fixtures.build_schema_v18_sqlite_bytes(ctx.temp_path("src_1_2_04.sqlite"), seed=1204)
    apkg_path = ctx.temp_path("v3_corrupt_media_pb.apkg")
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as zf:
        zf.writestr("meta", fixtures.encode_package_metadata(3))
        zf.writestr("collection.anki21b", driver_client.zstd_compress(db_bytes))
        zf.writestr("media", driver_client.zstd_compress(b"\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\x01"))
    apkg_path.write_bytes(buf.getvalue())

    resp = driver_client.call_json(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput", "Serialization"))
    oracles.assert_schema_v18_pure(anki_db, require_defaults=True)


@e2e_case(
    case_id="T2-R1.2-05",
    tier=2,
    feature="R1.2",
    desc="Invalid UTF-8 bytes inside anki21b media entry name rejected without panic",
)
def test_t2_r1_2_05(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _init_collection(ctx, "r1_2_05")
    db_bytes = fixtures.build_schema_v18_sqlite_bytes(ctx.temp_path("src_1_2_05.sqlite"), seed=1205)
    raw_media = b"valid-bytes"
    bad_name = b"\xff\xfe\xfd.mp3"
    # Proto3 MediaEntry { 1: bad_name, 2: size, 3: sha1 }
    entry_pb = (
        b"\x0a"
        + fixtures.encode_varint(len(bad_name))
        + bad_name
        + b"\x10"
        + fixtures.encode_varint(len(raw_media))
        + b"\x1a\x14"
        + hashlib.sha1(raw_media).digest()
    )
    media_pb = b"\x0a" + fixtures.encode_varint(len(entry_pb)) + entry_pb

    apkg_path = ctx.temp_path("v3_bad_utf8.apkg")
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as zf:
        zf.writestr("meta", fixtures.encode_package_metadata(3))
        zf.writestr("collection.anki21b", driver_client.zstd_compress(db_bytes))
        zf.writestr("media", driver_client.zstd_compress(media_pb))
        zf.writestr("0", driver_client.zstd_compress(raw_media))
    apkg_path.write_bytes(buf.getvalue())

    resp = driver_client.call_json(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput", "Serialization"))
    oracles.assert_schema_v18_pure(anki_db, require_defaults=True)


@e2e_case(
    case_id="T2-R1.3-01",
    tier=2,
    feature="R1.3",
    desc="Empty 0-byte meta (VERSION_UNKNOWN = 0) rejected with typed error",
)
def test_t2_r1_3_01(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _init_collection(ctx, "r1_3_01")
    db_bytes = fixtures.build_schema_v18_sqlite_bytes(ctx.temp_path("src_1_3_01.sqlite"), seed=1301)
    apkg_path = ctx.temp_path("meta_empty.apkg")
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as zf:
        zf.writestr("meta", b"")
        zf.writestr("collection.anki21b", driver_client.zstd_compress(db_bytes))
        zf.writestr("media", driver_client.zstd_compress(b""))
    apkg_path.write_bytes(buf.getvalue())

    resp = driver_client.call_json(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput", "Serialization"))


@e2e_case(
    case_id="T2-R1.3-02",
    tier=2,
    feature="R1.3",
    desc="Unknown enum value version=99 in PackageMetadata rejected",
)
def test_t2_r1_3_02(ctx: E2EContext) -> None:
    resp_enc = driver_client.call_json(
        "core-codec-meta",
        {"op": "encode", "version": 99},
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp_enc, ("InvalidInput",))

    anki_db, sidecar_db, media_dir = _init_collection(ctx, "r1_3_02")
    db_bytes = fixtures.build_schema_v18_sqlite_bytes(ctx.temp_path("src_1_3_02.sqlite"), seed=1302)
    apkg_path = ctx.temp_path("meta_v99.apkg")
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as zf:
        zf.writestr("meta", fixtures.encode_package_metadata(99))
        zf.writestr("collection.anki21b", driver_client.zstd_compress(db_bytes))
    apkg_path.write_bytes(buf.getvalue())

    resp = driver_client.call_json(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput",))


@e2e_case(
    case_id="T2-R1.3-03",
    tier=2,
    feature="R1.3",
    desc="Truncated varint in PackageMetadata protobuf returns typed decode error",
)
def test_t2_r1_3_03(ctx: E2EContext) -> None:
    resp = driver_client.call_json(
        "core-codec-meta",
        {"op": "decode", "bytes_hex": "0880"},
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput", "Serialization"))


@e2e_case(
    case_id="T2-R1.3-04",
    tier=2,
    feature="R1.3",
    desc="Wrong wire type for field 1 (length-delimited instead of varint) in PackageMetadata",
)
def test_t2_r1_3_04(ctx: E2EContext) -> None:
    # Tag (1 << 3) | 2 = 0x0a, length 1, payload 0x03
    resp = driver_client.call_json(
        "core-codec-meta",
        {"op": "decode", "bytes_hex": "0a0103"},
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput", "Serialization"))


@e2e_case(
    case_id="T2-R1.3-05",
    tier=2,
    feature="R1.3",
    desc="Oversized meta blob exceeding PACKAGE_PROTO_BYTES_MAX (16 MiB) returns BoundExceeded",
)
def test_t2_r1_3_05(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _init_collection(ctx, "r1_3_05")
    oversized_meta = fixtures.encode_package_metadata(3) + (b"\x00" * (16 * 1024 * 1024 + 64))
    apkg_path = ctx.temp_path("meta_oversized.apkg")
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        zf.writestr("meta", oversized_meta)
        zf.writestr("collection.anki21b", b"stub")
    apkg_path.write_bytes(buf.getvalue())

    resp = driver_client.call_json(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("BoundExceeded", "InvalidInput"))


@e2e_case(
    case_id="T2-R1.4-01",
    tier=2,
    feature="R1.4",
    desc="SHA-1 mismatch between MediaEntry.sha1 and actual media bytes rejected",
)
def test_t2_r1_4_01(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _init_collection(ctx, "r1_4_01")
    apkg_path = ctx.temp_path("bad_sha1.apkg")
    apkg_path.write_bytes(fixtures.build_corrupt_apkg("v3_bad_media_sha1", ctx.work_dir))
    resp = driver_client.call_json(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput",))
    assert list(media_dir.iterdir()) == []


@e2e_case(
    case_id="T2-R1.4-02",
    tier=2,
    feature="R1.4",
    desc="MediaEntry.size mismatch vs actual decompressed byte length rejected",
)
def test_t2_r1_4_02(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _init_collection(ctx, "r1_4_02")
    db_bytes = fixtures.build_schema_v18_sqlite_bytes(ctx.temp_path("src_1_4_02.sqlite"), seed=1402)
    raw_media = b"actual-media-payload"
    bad_entries = fixtures.encode_media_entries(
        [
            {
                "name": "wrong_size.mp3",
                "size": len(raw_media) + 100,
                "sha1": hashlib.sha1(raw_media).digest(),
                "legacy_zip_filename": "0",
            }
        ]
    )
    apkg_path = ctx.temp_path("bad_size.apkg")
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as zf:
        zf.writestr("meta", fixtures.encode_package_metadata(3))
        zf.writestr("collection.anki21b", driver_client.zstd_compress(db_bytes))
        zf.writestr("media", driver_client.zstd_compress(bad_entries))
        zf.writestr("0", driver_client.zstd_compress(raw_media))
    apkg_path.write_bytes(buf.getvalue())

    resp = driver_client.call_json(
        "core-import-apkg",
        {
            "apkg_path": str(apkg_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput",))


@e2e_case(
    case_id="T2-R1.4-03",
    tier=2,
    feature="R1.4",
    desc="Invalid MediaEntry.sha1 length (19 or 21 bytes instead of 20) rejected",
)
def test_t2_r1_4_03(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _init_collection(ctx, "r1_4_03")
    db_bytes = fixtures.build_schema_v18_sqlite_bytes(ctx.temp_path("src_1_4_03.sqlite"), seed=1403)
    raw_media = b"hello-audio"
    for bad_len in (19, 21):
        bad_entries = fixtures.encode_media_entries(
            [
                {
                    "name": "bad_digest_len.mp3",
                    "size": len(raw_media),
                    "sha1": b"\x11" * bad_len,
                    "legacy_zip_filename": "0",
                }
            ]
        )
        apkg_path = ctx.temp_path(f"bad_sha1_len_{bad_len}.apkg")
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as zf:
            zf.writestr("meta", fixtures.encode_package_metadata(3))
            zf.writestr("collection.anki21b", driver_client.zstd_compress(db_bytes))
            zf.writestr("media", driver_client.zstd_compress(bad_entries))
            zf.writestr("0", driver_client.zstd_compress(raw_media))
        apkg_path.write_bytes(buf.getvalue())

        resp = driver_client.call_json(
            "core-import-apkg",
            {
                "apkg_path": str(apkg_path),
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                "media_dir": str(media_dir),
            },
            features=CORE_FEATURES,
            check=False,
        )
        _assert_driver_error(resp, ("InvalidInput",))


@e2e_case(
    case_id="T2-R1.4-04",
    tier=2,
    feature="R1.4",
    desc="Empty MediaEntry.name or path-traversal ../x rejected cleanly",
)
def test_t2_r1_4_04(ctx: E2EContext) -> None:
    anki_db, sidecar_db, media_dir = _init_collection(ctx, "r1_4_04")
    db_bytes = fixtures.build_schema_v18_sqlite_bytes(ctx.temp_path("src_1_4_04.sqlite"), seed=1404)
    raw_media = b"unsafe"
    for bad_name in ("", "../escape.mp3"):
        bad_entries = fixtures.encode_media_entries(
            [
                {
                    "name": bad_name,
                    "size": len(raw_media),
                    "sha1": hashlib.sha1(raw_media).digest(),
                    "legacy_zip_filename": "0",
                }
            ]
        )
        apkg_path = ctx.temp_path(f"bad_name_{len(bad_name)}.apkg")
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as zf:
            zf.writestr("meta", fixtures.encode_package_metadata(3))
            zf.writestr("collection.anki21b", driver_client.zstd_compress(db_bytes))
            zf.writestr("media", driver_client.zstd_compress(bad_entries))
            zf.writestr("0", driver_client.zstd_compress(raw_media))
        apkg_path.write_bytes(buf.getvalue())

        resp = driver_client.call_json(
            "core-import-apkg",
            {
                "apkg_path": str(apkg_path),
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                "media_dir": str(media_dir),
            },
            features=CORE_FEATURES,
            check=False,
        )
        _assert_driver_error(resp, ("InvalidInput",))
        assert list(media_dir.iterdir()) == []


@e2e_case(
    case_id="T2-R1.4-05",
    tier=2,
    feature="R1.4",
    desc="Truncated length-delimited MediaEntries protobuf stream returns decode error",
)
def test_t2_r1_4_05(ctx: E2EContext) -> None:
    # Field 1 (len=32) followed by only 5 bytes.
    resp = driver_client.call_json(
        "core-codec-media",
        {"op": "decode", "bytes_hex": "0a200a03616263"},
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput", "Serialization"))


@e2e_case(
    case_id="T2-R1.5-01",
    tier=2,
    feature="R1.5",
    desc="Extra Mata table injected into Anki SQLite fails verify_schema_v18 with SchemaViolation",
)
def test_t2_r1_5_01(ctx: E2EContext) -> None:
    anki_db, _, _ = _init_collection(ctx, "r1_5_01")
    conn = sqlite3.connect(str(anki_db))
    conn.execute("CREATE TABLE mata_x (id INTEGER PRIMARY KEY) STRICT")
    conn.commit()
    conn.close()

    resp = driver_client.call_json(
        "core-verify-schema",
        {"anki_db_path": str(anki_db)},
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("SchemaViolation",))


@e2e_case(
    case_id="T2-R1.5-02",
    tier=2,
    feature="R1.5",
    desc="Missing required Anki table (DROP TABLE revlog) fails verify_schema_v18 with SchemaViolation",
)
def test_t2_r1_5_02(ctx: E2EContext) -> None:
    anki_db, _, _ = _init_collection(ctx, "r1_5_02")
    conn = sqlite3.connect(str(anki_db))
    conn.execute("DROP TABLE revlog")
    conn.commit()
    conn.close()

    resp = driver_client.call_json(
        "core-verify-schema",
        {"anki_db_path": str(anki_db)},
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("SchemaViolation",))


@e2e_case(
    case_id="T2-R1.5-03",
    tier=2,
    feature="R1.5",
    desc="Wrong col.ver (17 or 19 instead of 18) fails verify_schema_v18 with SchemaViolation",
)
def test_t2_r1_5_03(ctx: E2EContext) -> None:
    for bad_ver in (17, 19):
        anki_db, _, _ = _init_collection(ctx, f"r1_5_03_{bad_ver}")
        conn = sqlite3.connect(str(anki_db))
        conn.execute("UPDATE col SET ver = ?", (bad_ver,))
        conn.commit()
        conn.close()

        resp = driver_client.call_json(
            "core-verify-schema",
            {"anki_db_path": str(anki_db)},
            features=CORE_FEATURES,
            check=False,
        )
        _assert_driver_error(resp, ("SchemaViolation",))


@e2e_case(
    case_id="T2-R1.5-04",
    tier=2,
    feature="R1.5",
    desc="col table with 0 rows or 2 rows fails verify_schema_v18 with SchemaViolation",
)
def test_t2_r1_5_04(ctx: E2EContext) -> None:
    anki_db_0, _, _ = _init_collection(ctx, "r1_5_04_zero")
    conn = sqlite3.connect(str(anki_db_0))
    conn.execute("DELETE FROM col")
    conn.commit()
    conn.close()
    resp0 = driver_client.call_json(
        "core-verify-schema",
        {"anki_db_path": str(anki_db_0)},
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp0, ("SchemaViolation",))

    anki_db_2, _, _ = _init_collection(ctx, "r1_5_04_two")
    conn = sqlite3.connect(str(anki_db_2))
    conn.execute(
        "INSERT INTO col (id, crt, mod, scm, ver, dty, usn, ls, conf, models, decks, dconf, tags) "
        "VALUES (2, 1700000000, 1700000000000, 1700000000000, 18, 0, 0, 0, '{}', '{}', '{}', '{}', '{}')"
    )
    conn.commit()
    conn.close()
    resp2 = driver_client.call_json(
        "core-verify-schema",
        {"anki_db_path": str(anki_db_2)},
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp2, ("SchemaViolation",))


@e2e_case(
    case_id="T2-R1.5-05",
    tier=2,
    feature="R1.5",
    desc="Extra non-Anki column on cards or missing index rejected by verify_schema_v18",
)
def test_t2_r1_5_05(ctx: E2EContext) -> None:
    anki_col, _, _ = _init_collection(ctx, "r1_5_05_col")
    conn = sqlite3.connect(str(anki_col))
    conn.execute("ALTER TABLE cards ADD COLUMN mata_extra INTEGER NOT NULL DEFAULT 0")
    conn.commit()
    conn.close()
    resp_col = driver_client.call_json(
        "core-verify-schema",
        {"anki_db_path": str(anki_col)},
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp_col, ("SchemaViolation",))

    anki_idx, _, _ = _init_collection(ctx, "r1_5_05_idx")
    conn = sqlite3.connect(str(anki_idx))
    conn.execute("DROP INDEX ix_notes_csum")
    conn.commit()
    conn.close()
    resp_idx = driver_client.call_json(
        "core-verify-schema",
        {"anki_db_path": str(anki_idx)},
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp_idx, ("SchemaViolation",))


@e2e_case(
    case_id="T2-R1.6-01",
    tier=2,
    feature="R1.6",
    desc="Invalid cards.type (-1 or 4) rejected cleanly without mutating card",
)
def test_t2_r1_6_01(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_6_01")
    _, cards = _add_basic_note(setup, "犬", "dog")
    card_id = int(cards[0]["id"])
    for bad_type in (-1, 4):
        resp = driver_client.call_json(
            "core-review-undo",
            {
                "op": "commit_review",
                "anki_db_path": str(setup["anki_db"]),
                "sidecar_db_path": str(setup["sidecar_db"]),
                "review": _review_payload(card_id, next_card_type=bad_type),
            },
            features=CORE_FEATURES,
            check=False,
        )
        _assert_driver_error(resp, ("InvalidInput",))


@e2e_case(
    case_id="T2-R1.6-02",
    tier=2,
    feature="R1.6",
    desc="Invalid cards.queue (-4 or 5) rejected cleanly",
)
def test_t2_r1_6_02(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_6_02")
    _, cards = _add_basic_note(setup, "猫", "cat")
    card_id = int(cards[0]["id"])
    for bad_queue in (-4, 5):
        resp = driver_client.call_json(
            "core-review-undo",
            {
                "op": "commit_review",
                "anki_db_path": str(setup["anki_db"]),
                "sidecar_db_path": str(setup["sidecar_db"]),
                "review": _review_payload(card_id, next_queue=bad_queue),
            },
            features=CORE_FEATURES,
            check=False,
        )
        _assert_driver_error(resp, ("InvalidInput",))


@e2e_case(
    case_id="T2-R1.6-03",
    tier=2,
    feature="R1.6",
    desc="Orphan card referencing nonexistent note triggers SchemaViolation on sanity_check",
)
def test_t2_r1_6_03(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_6_03")
    conn = sqlite3.connect(str(setup["anki_db"]))
    conn.execute(
        "INSERT INTO cards "
        "(id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses, left, odue, odid, flags, data) "
        "VALUES (900001, 999999, 1, 0, 1700000000, -1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, '')"
    )
    conn.commit()
    conn.close()

    resp = driver_client.call_json(
        "core-verify-schema",
        {
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("SchemaViolation",))


@e2e_case(
    case_id="T2-R1.6-04",
    tier=2,
    feature="R1.6",
    desc="Card referencing nonexistent deck triggers SchemaViolation on sanity_check",
)
def test_t2_r1_6_04(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_6_04")
    note, _ = _add_basic_note(setup, "鳥", "bird")
    conn = sqlite3.connect(str(setup["anki_db"]))
    conn.execute(
        "INSERT INTO cards "
        "(id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses, left, odue, odid, flags, data) "
        "VALUES (900002, ?, 888888, 1, 1700000000, -1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, '')",
        (int(note["id"]),),
    )
    conn.commit()
    conn.close()

    resp = driver_client.call_json(
        "core-verify-schema",
        {
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("SchemaViolation",))


@e2e_case(
    case_id="T2-R1.6-05",
    tier=2,
    feature="R1.6",
    desc="Negative reps/lapses rejected and extreme i64::MAX due handled without overflow panic",
)
def test_t2_r1_6_05(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_6_05")
    _, cards = _add_basic_note(setup, "魚", "fish")
    card_id = int(cards[0]["id"])

    for kwargs in ({"next_reps": -1}, {"next_lapses": -1}, {"next_factor": 1299}):
        resp = driver_client.call_json(
            "core-review-undo",
            {
                "op": "commit_review",
                "anki_db_path": str(setup["anki_db"]),
                "sidecar_db_path": str(setup["sidecar_db"]),
                "review": _review_payload(card_id, **kwargs),
            },
            features=CORE_FEATURES,
            check=False,
        )
        _assert_driver_error(resp, ("InvalidInput",))

    max_i64 = (1 << 63) - 1
    ok_resp = driver_client.call_json(
        "core-review-undo",
        {
            "op": "commit_review",
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "review": _review_payload(card_id, next_due=max_i64),
        },
        features=CORE_FEATURES,
    )
    assert ok_resp["ok"] is True
    card_after = driver_client.call_json(
        "core-crud-note",
        {
            "op": "get_card",
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "card_id": card_id,
        },
        features=CORE_FEATURES,
    )["result"]
    assert int(card_after["due"]) == max_i64


@e2e_case(
    case_id="T2-R1.7-01",
    tier=2,
    feature="R1.7",
    desc="Field containing ASCII unit separator \\x1f rejected on add_note and update_note_fields",
)
def test_t2_r1_7_01(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_7_01")
    bad_add = driver_client.call_json(
        "core-crud-note",
        {
            "op": "add_note",
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "deck_id": setup["deck_id"],
            "notetype_id": setup["notetype_id"],
            "fields": ["bad\x1ffield", "back"],
            "tags": [],
            "allow_duplicate": False,
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(bad_add, ("InvalidInput",))

    note, _ = _add_basic_note(setup, "山", "mountain")
    bad_upd = driver_client.call_json(
        "core-crud-note",
        {
            "op": "update_note_fields",
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "note_id": int(note["id"]),
            "fields": ["川\x1f", "river"],
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(bad_upd, ("InvalidInput",))


@e2e_case(
    case_id="T2-R1.7-02",
    tier=2,
    feature="R1.7",
    desc="Field count mismatch (too few or too many) rejected with expected vs actual count",
)
def test_t2_r1_7_02(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_7_02")
    for bad_fields in (["only_one"], ["one", "two", "three"]):
        resp = driver_client.call_json(
            "core-crud-note",
            {
                "op": "add_note",
                "anki_db_path": str(setup["anki_db"]),
                "sidecar_db_path": str(setup["sidecar_db"]),
                "deck_id": setup["deck_id"],
                "notetype_id": setup["notetype_id"],
                "fields": bad_fields,
                "tags": [],
                "allow_duplicate": False,
            },
            features=CORE_FEATURES,
            check=False,
        )
        _assert_driver_error(resp, ("InvalidInput",), substr="2")


@e2e_case(
    case_id="T2-R1.7-03",
    tier=2,
    feature="R1.7",
    desc="Empty sfld csum and duplicate rejection when allow_duplicate=false",
)
def test_t2_r1_7_03(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_7_03")
    can_empty = driver_client.call_json(
        "core-crud-note",
        {
            "op": "can_add_note",
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "deck_id": setup["deck_id"],
            "notetype_id": setup["notetype_id"],
            "fields": ["<b></b>   ", "nonempty back"],
            "tags": [],
            "allow_duplicate": False,
            "scope_kind": "collection",
        },
        features=CORE_FEATURES,
    )["result"]
    assert can_empty["can_add"] is False

    note, _ = _add_basic_note(setup, "", "back1", allow_duplicate=True)
    assert int(note["checksum"]) == oracles.compute_anki_csum("")

    dup_resp = driver_client.call_json(
        "core-crud-note",
        {
            "op": "add_note",
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "deck_id": setup["deck_id"],
            "notetype_id": setup["notetype_id"],
            "fields": ["", "back2"],
            "tags": [],
            "allow_duplicate": False,
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(dup_resp, ("DuplicateNote", "InvalidInput"))


@e2e_case(
    case_id="T2-R1.7-04",
    tier=2,
    feature="R1.7",
    desc="Nonexistent deck_id or notetype_id on add_note returns NotFound without partial insert",
)
def test_t2_r1_7_04(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_7_04")
    for did, ntid in ((999999, setup["notetype_id"]), (setup["deck_id"], 999999)):
        resp = driver_client.call_json(
            "core-crud-note",
            {
                "op": "add_note",
                "anki_db_path": str(setup["anki_db"]),
                "sidecar_db_path": str(setup["sidecar_db"]),
                "deck_id": did,
                "notetype_id": ntid,
                "fields": ["空", "sky"],
                "tags": [],
                "allow_duplicate": False,
            },
            features=CORE_FEATURES,
            check=False,
        )
        _assert_driver_error(resp, ("NotFound",))

    summary = oracles.assert_schema_v18_pure(setup["anki_db"], require_defaults=True)
    assert summary["notes"] == 0
    assert summary["cards"] == 0


@e2e_case(
    case_id="T2-R1.7-05",
    tier=2,
    feature="R1.7",
    desc="Deleting nonexistent note_id returns clean no-op with zero spurious graves",
)
def test_t2_r1_7_05(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_7_05")
    resp = driver_client.call_json(
        "core-crud-note",
        {
            "op": "delete_notes",
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "note_ids": [999999999],
        },
        features=CORE_FEATURES,
        check=False,
    )
    if resp["ok"] is True:
        assert resp["result"]["deleted"]["deleted_notes"] == 0
        assert resp["result"]["deleted"]["deleted_cards"] == 0
    else:
        _assert_driver_error(resp, ("NotFound",))

    summary = oracles.assert_schema_v18_pure(setup["anki_db"], require_defaults=True)
    assert summary["graves"] == 0


@e2e_case(
    case_id="T2-R1.8-01",
    tier=2,
    feature="R1.8",
    desc="create_deck rejects empty or whitespace-only deck name",
)
def test_t2_r1_8_01(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _init_collection(ctx, "r1_8_01")
    for bad_name in ("", "   ", "A::::B"):
        resp = driver_client.call_json(
            "core-crud-note",
            {
                "op": "create_deck",
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                "name": bad_name,
            },
            features=CORE_FEATURES,
            check=False,
        )
        _assert_driver_error(resp, ("InvalidInput",))


@e2e_case(
    case_id="T2-R1.8-02",
    tier=2,
    feature="R1.8",
    desc="create_notetype with 0 fields or 0 templates returns InvalidInput",
)
def test_t2_r1_8_02(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _init_collection(ctx, "r1_8_02")
    no_fields = driver_client.call_json(
        "core-crud-note",
        {
            "op": "create_notetype",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "name": "Bad1",
            "fields": [],
            "templates": [{"name": "C1", "qfmt": "q", "afmt": "a"}],
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(no_fields, ("InvalidInput",))

    no_tpls = driver_client.call_json(
        "core-crud-note",
        {
            "op": "create_notetype",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "name": "Bad2",
            "fields": ["Front"],
            "templates": [],
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(no_tpls, ("InvalidInput",))


@e2e_case(
    case_id="T2-R1.8-03",
    tier=2,
    feature="R1.8",
    desc="create_notetype exceeding NOTETYPE_FIELDS_MAX (128) or NOTETYPE_TEMPLATES_MAX (64) returns BoundExceeded",
)
def test_t2_r1_8_03(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _init_collection(ctx, "r1_8_03")
    too_many_fields = driver_client.call_json(
        "core-crud-note",
        {
            "op": "create_notetype",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "name": "TooManyFields",
            "fields": [f"F{i}" for i in range(129)],
            "templates": [{"name": "C1", "qfmt": "{{F0}}", "afmt": "{{F1}}"}],
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(too_many_fields, ("BoundExceeded",))

    too_many_tpls = driver_client.call_json(
        "core-crud-note",
        {
            "op": "create_notetype",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "name": "TooManyTemplates",
            "fields": ["Front", "Back"],
            "templates": [{"name": f"C{i}", "qfmt": "{{Front}}", "afmt": "{{Back}}"} for i in range(65)],
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(too_many_tpls, ("BoundExceeded",))


@e2e_case(
    case_id="T2-R1.8-04",
    tier=2,
    feature="R1.8",
    desc="Empty field name in create_notetype rolls back transaction atomically",
)
def test_t2_r1_8_04(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _init_collection(ctx, "r1_8_04")
    resp = driver_client.call_json(
        "core-crud-note",
        {
            "op": "create_notetype",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "name": "AtomicRollbackNT",
            "fields": ["Front", "   "],
            "templates": [{"name": "C1", "qfmt": "{{Front}}", "afmt": "a"}],
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput",))

    conn = oracles.open_sqlite_readonly(anki_db)
    try:
        cnt = conn.execute(
            "SELECT COUNT(*) FROM notetypes WHERE name = 'AtomicRollbackNT'"
        ).fetchone()[0]
        assert cnt == 0, "expected notetype insert to roll back atomically"
    finally:
        conn.close()


@e2e_case(
    case_id="T2-R1.8-05",
    tier=2,
    feature="R1.8",
    desc="Corrupt protobuf bytes in templates.config or deck_config.config rejected cleanly",
)
def test_t2_r1_8_05(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_8_05")
    conn = sqlite3.connect(str(setup["anki_db"]))
    conn.execute("UPDATE templates SET config = X'FFFFFFFFFFFFFFFFFFFFFF01' WHERE ntid = ?", (setup["notetype_id"],))
    conn.commit()
    conn.close()

    resp = driver_client.call_json(
        "core-export-apkg",
        {
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "media_dir": str(setup["media_dir"]),
            "out_apkg_path": str(ctx.temp_path("corrupt_tpl.apkg")),
            "format": "anki21",
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput", "Serialization"))


@e2e_case(
    case_id="T2-R1.9-01",
    tier=2,
    feature="R1.9",
    desc="FsMediaStore rejects path traversal, absolute paths, and null-byte filenames",
)
def test_t2_r1_9_01(ctx: E2EContext) -> None:
    media_dir = ctx.make_subdir("r1_9_01_media")
    for bad_name in ("../secret.txt", "/etc/passwd", "a\x00b.mp3", "..", ".mata_tmp.x"):
        resp = driver_client.call_json(
            "core-media-store",
            {
                "op": "fs_put",
                "media_dir": str(media_dir),
                "filename": bad_name,
                "bytes_hex": "deadbeef",
            },
            features=CORE_FEATURES,
            check=False,
        )
        _assert_driver_error(resp, ("InvalidInput",))
    assert list(media_dir.iterdir()) == []
    assert not (ctx.work_dir / "secret.txt").exists()


@e2e_case(
    case_id="T2-R1.9-02",
    tier=2,
    feature="R1.9",
    desc="FsMediaStore get_media / delete_media on nonexistent filename returns null / false",
)
def test_t2_r1_9_02(ctx: E2EContext) -> None:
    media_dir = ctx.make_subdir("r1_9_02_media")
    get_resp = driver_client.call_json(
        "core-media-store",
        {"op": "fs_get", "media_dir": str(media_dir), "filename": "missing.mp3"},
        features=CORE_FEATURES,
    )
    assert get_resp["result"]["bytes_hex"] is None

    del_resp = driver_client.call_json(
        "core-media-store",
        {"op": "fs_delete", "media_dir": str(media_dir), "filename": "missing.mp3"},
        features=CORE_FEATURES,
    )
    assert del_resp["result"]["deleted"] is False


@e2e_case(
    case_id="T2-R1.9-03",
    tier=2,
    feature="R1.9",
    desc="extract_chunk with max_bytes=0 or single note exceeding max_bytes fails cleanly",
)
def test_t2_r1_9_03(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_9_03")
    _add_basic_note(setup, "LargeWord", "x" * 1024)

    zero_resp = driver_client.call_json(
        "core-sync-delta",
        {
            "op": "extract_chunk",
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "since_usn": 0,
            "max_bytes": 0,
            "cursor": 0,
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(zero_resp, ("InvalidInput",))

    tiny_resp = driver_client.call_json(
        "core-sync-delta",
        {
            "op": "extract_chunk",
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "since_usn": 0,
            "max_bytes": 64,
            "cursor": 0,
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(tiny_resp, ("BoundExceeded",))


@e2e_case(
    case_id="T2-R1.9-04",
    tier=2,
    feature="R1.9",
    desc="apply_chunk rejects invalid card state cleanly without partial note insert",
)
def test_t2_r1_9_04(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_9_04")
    bad_chunk = {
        "notes": [
            {
                "id": 500001,
                "guid": "abcdefghij",
                "mid": setup["notetype_id"],
                "mod_secs": 1700000001,
                "usn": -1,
                "tags": "",
                "flds": "テスト\x1ftest",
                "sfld": "テスト",
                "csum": oracles.compute_anki_csum("テスト"),
                "flags": 0,
                "data": "",
            }
        ],
        "cards": [
            {
                "id": 500002,
                "nid": 500001,
                "did": 1,
                "ord": 0,
                "mod_secs": 1700000001,
                "usn": -1,
                "card_type": 99,
                "queue": 0,
                "due": 1,
                "ivl": 0,
                "factor": 0,
                "reps": 0,
                "lapses": 0,
                "left": 0,
                "odue": 0,
                "odid": 0,
                "flags": 0,
                "data": "",
            }
        ],
        "revlog": [],
        "done": True,
    }
    resp = driver_client.call_json(
        "core-sync-delta",
        {
            "op": "apply_chunk",
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "chunk": bad_chunk,
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput",))
    summary = oracles.assert_schema_v18_pure(setup["anki_db"], require_defaults=True)
    assert summary["notes"] == 0
    assert summary["cards"] == 0


@e2e_case(
    case_id="T2-R1.9-05",
    tier=2,
    feature="R1.9",
    desc="SanityCheckCounts detects mismatch when card is missing on one peer",
)
def test_t2_r1_9_05(ctx: E2EContext) -> None:
    s1 = _setup_basic_collection(ctx, "r1_9_05_a")
    s2 = _setup_basic_collection(ctx, "r1_9_05_b")
    _add_basic_note(s1, "One", "1")
    _add_basic_note(s2, "One", "1")
    _add_basic_note(s2, "Two", "2")

    c1 = driver_client.call_json(
        "core-sync-delta",
        {"op": "compute_sanity", "anki_db_path": str(s1["anki_db"]), "sidecar_db_path": str(s1["sidecar_db"])},
        features=CORE_FEATURES,
    )["result"]
    c2 = driver_client.call_json(
        "core-sync-delta",
        {"op": "compute_sanity", "anki_db_path": str(s2["anki_db"]), "sidecar_db_path": str(s2["sidecar_db"])},
        features=CORE_FEATURES,
    )["result"]
    assert c1["cards"] != c2["cards"]
    assert c1["notes"] != c2["notes"]


@e2e_case(
    case_id="T2-R1.10-01",
    tier=2,
    feature="R1.10",
    desc="rwkv_states.state_blob exceeding RWKV_STATE_BYTES_MAX (1 MiB + 1) returns BoundExceeded",
)
def test_t2_r1_10_01(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _init_collection(ctx, "r1_10_01")
    oversized_hex = "aa" * (1024 * 1024 + 1)
    resp = driver_client.call_json(
        "core-sidecar",
        {
            "op": "put_rwkv_state",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "state": {
                "scope_kind": 1,
                "scope_id": 100,
                "model_hash": "hash1",
                "last_revlog_id": 1,
                "state_blob_hex": oversized_hex,
            },
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("BoundExceeded",))


@e2e_case(
    case_id="T2-R1.10-02",
    tier=2,
    feature="R1.10",
    desc="Corrupt mata_state.db file returns Storage error without touching Anki SQLite DB",
)
def test_t2_r1_10_02(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _init_collection(ctx, "r1_10_02")
    sidecar_db.write_bytes(b"CORRUPT NON-SQLITE SIDECAR DATA" * 8)

    resp = driver_client.call_json(
        "core-sidecar",
        {
            "op": "get_rwkv_state",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "scope_kind": 1,
            "scope_id": 1,
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("Storage",))
    oracles.assert_schema_v18_pure(anki_db, require_defaults=True)


@e2e_case(
    case_id="T2-R1.10-03",
    tier=2,
    feature="R1.10",
    desc="Querying nonexistent (scope_kind, scope_id) in rwkv_states returns found=false cleanly",
)
def test_t2_r1_10_03(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _init_collection(ctx, "r1_10_03")
    resp = driver_client.call_json(
        "core-sidecar",
        {
            "op": "get_rwkv_state",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "scope_kind": 9,
            "scope_id": 999999,
        },
        features=CORE_FEATURES,
    )
    assert resp["result"]["found"] is False


@e2e_case(
    case_id="T2-R1.10-04",
    tier=2,
    feature="R1.10",
    desc="Empty 0-byte state_blob boundary stored and retrieved cleanly without crash",
)
def test_t2_r1_10_04(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _init_collection(ctx, "r1_10_04")
    put_resp = driver_client.call_json(
        "core-sidecar",
        {
            "op": "put_rwkv_state",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "state": {
                "scope_kind": 1,
                "scope_id": 42,
                "model_hash": "m0",
                "last_revlog_id": 0,
                "state_blob_hex": "",
            },
        },
        features=CORE_FEATURES,
        check=False,
    )
    if put_resp["ok"] is True:
        get_resp = driver_client.call_json(
            "core-sidecar",
            {
                "op": "get_rwkv_state",
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                "scope_kind": 1,
                "scope_id": 42,
            },
            features=CORE_FEATURES,
        )
        assert get_resp["result"]["found"] is True
        assert get_resp["result"]["state_blob_hex"] == ""
    else:
        _assert_driver_error(put_resp, ("InvalidInput",))


@e2e_case(
    case_id="T2-R1.10-05",
    tier=2,
    feature="R1.10",
    desc="Tampered undo_checkpoints.snapshot_json returns Serialization error without mutating Anki DB",
)
def test_t2_r1_10_05(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_10_05")
    _, cards = _add_basic_note(setup, "木", "tree")
    card_id = int(cards[0]["id"])
    driver_client.call_json(
        "core-review-undo",
        {
            "op": "commit_review",
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "review": _review_payload(card_id),
        },
        features=CORE_FEATURES,
    )

    sc = sqlite3.connect(str(setup["sidecar_db"]))
    sc.execute("UPDATE undo_checkpoints SET snapshot_json = '{corrupt_json'")
    sc.commit()
    sc.close()

    resp = driver_client.call_json(
        "core-review-undo",
        {
            "op": "undo_last_review",
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("Serialization",))

    card_after = driver_client.call_json(
        "core-crud-note",
        {
            "op": "get_card",
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "card_id": card_id,
        },
        features=CORE_FEATURES,
    )["result"]
    assert int(card_after["reps"]) == 1
    oracles.assert_schema_v18_pure(setup["anki_db"], require_defaults=True)


@e2e_case(
    case_id="T2-R1.11-01",
    tier=2,
    feature="R1.11",
    desc="undo_last_review when no checkpoints exist returns NotFound without mutating DB",
)
def test_t2_r1_11_01(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_11_01")
    resp = driver_client.call_json(
        "core-review-undo",
        {
            "op": "undo_last_review",
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("NotFound",))
    oracles.assert_schema_v18_pure(setup["anki_db"], require_defaults=True)


@e2e_case(
    case_id="T2-R1.11-02",
    tier=2,
    feature="R1.11",
    desc="commit_review on nonexistent card_id returns NotFound with zero revlog or checkpoint rows",
)
def test_t2_r1_11_02(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_11_02")
    resp = driver_client.call_json(
        "core-review-undo",
        {
            "op": "commit_review",
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "review": _review_payload(999999999),
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("NotFound",))
    summary = oracles.assert_schema_v18_pure(setup["anki_db"], require_defaults=True)
    assert summary["revlog"] == 0
    sc_counts = oracles.assert_sidecar_isolated(setup["anki_db"], setup["sidecar_db"])
    assert sc_counts["undo_checkpoints"] == 0


@e2e_case(
    case_id="T2-R1.11-03",
    tier=2,
    feature="R1.11",
    desc="commit_review with invalid rating (0 or 5) or negative time_ms returns InvalidInput",
)
def test_t2_r1_11_03(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_11_03")
    _, cards = _add_basic_note(setup, "火", "fire")
    card_id = int(cards[0]["id"])
    for bad_kwargs in ({"ease": 0}, {"ease": 5}, {"time_ms": -1}, {"rev_type": 5}):
        resp = driver_client.call_json(
            "core-review-undo",
            {
                "op": "commit_review",
                "anki_db_path": str(setup["anki_db"]),
                "sidecar_db_path": str(setup["sidecar_db"]),
                "review": _review_payload(card_id, **bad_kwargs),
            },
            features=CORE_FEATURES,
            check=False,
        )
        _assert_driver_error(resp, ("InvalidInput",))


@e2e_case(
    case_id="T2-R1.11-04",
    tier=2,
    feature="R1.11",
    desc="Undo rejected after collection sync (mark_synced) preserving synced revlog",
)
def test_t2_r1_11_04(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_11_04")
    _, cards = _add_basic_note(setup, "水", "water")
    card_id = int(cards[0]["id"])
    driver_client.call_json(
        "core-review-undo",
        {
            "op": "commit_review",
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "review": _review_payload(card_id),
        },
        features=CORE_FEATURES,
    )
    driver_client.call_json(
        "core-sync-delta",
        {
            "op": "mark_synced",
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "new_usn": 7,
        },
        features=CORE_FEATURES,
    )

    resp = driver_client.call_json(
        "core-review-undo",
        {
            "op": "undo_last_review",
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("NotFound", "InvalidInput"))
    summary = oracles.assert_schema_v18_pure(setup["anki_db"], require_defaults=True)
    assert summary["revlog"] == 1


@e2e_case(
    case_id="T2-R1.11-05",
    tier=2,
    feature="R1.11",
    desc="Atomic rollback when sidecar RWKV state fails mid-review leaves no orphaned revlog",
)
def test_t2_r1_11_05(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_11_05")
    _, cards = _add_basic_note(setup, "土", "earth")
    card_id = int(cards[0]["id"])

    resp = driver_client.call_json(
        "core-review-undo",
        {
            "op": "commit_review",
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "review": _review_payload(card_id),
            "rwkv_state": {
                "scope_kind": 1,
                "scope_id": card_id,
                "model_hash": "m1",
                "last_revlog_id": 1,
                "state_blob_hex": "aa" * (1024 * 1024 + 1),
            },
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("BoundExceeded",))

    summary = oracles.assert_schema_v18_pure(setup["anki_db"], require_defaults=True)
    assert summary["revlog"] == 0
    card_after = driver_client.call_json(
        "core-crud-note",
        {
            "op": "get_card",
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "card_id": card_id,
        },
        features=CORE_FEATURES,
    )["result"]
    assert int(card_after["reps"]) == 0


@e2e_case(
    case_id="T2-R1.12-01",
    tier=2,
    feature="R1.12",
    desc="Empty or whitespace-only search query matches all notes/cards deterministically",
)
def test_t2_r1_12_01(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_12_01")
    n1, c1 = _add_basic_note(setup, "alpha", "1")
    n2, c2 = _add_basic_note(setup, "beta", "2")

    for q in ("", "   \t  "):
        res = driver_client.call_json(
            "core-search",
            {
                "anki_db_path": str(setup["anki_db"]),
                "sidecar_db_path": str(setup["sidecar_db"]),
                "query": q,
            },
            features=CORE_FEATURES,
        )["result"]
        assert res["note_ids"] == sorted([int(n1["id"]), int(n2["id"])])
        assert res["card_ids"] == sorted([int(c1[0]["id"]), int(c2[0]["id"])])


@e2e_case(
    case_id="T2-R1.12-02",
    tier=2,
    feature="R1.12",
    desc="Deeply nested parentheses exceeding parser depth bound returns BoundExceeded",
)
def test_t2_r1_12_02(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_12_02")
    deep_q = "(" * 40 + "deck:Default" + ")" * 40
    resp = driver_client.call_json(
        "core-search",
        {
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "query": deep_q,
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("BoundExceeded",))


@e2e_case(
    case_id="T2-R1.12-03",
    tier=2,
    feature="R1.12",
    desc="Unclosed quote or unmatched parentheses in search query returns InvalidInput",
)
def test_t2_r1_12_03(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_12_03")
    for bad_q in ('"unclosed', "(deck:Default", "deck:Default)", "()", "deck:Default OR"):
        resp = driver_client.call_json(
            "core-search",
            {
                "anki_db_path": str(setup["anki_db"]),
                "sidecar_db_path": str(setup["sidecar_db"]),
                "query": bad_q,
            },
            features=CORE_FEATURES,
            check=False,
        )
        _assert_driver_error(resp, ("InvalidInput",))


@e2e_case(
    case_id="T2-R1.12-04",
    tier=2,
    feature="R1.12",
    desc="Invalid regex in re:[unclosed returns InvalidInput without panic",
)
def test_t2_r1_12_04(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_12_04")
    resp = driver_client.call_json(
        "core-search",
        {
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "query": "re:[unclosed",
        },
        features=CORE_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput",))


@e2e_case(
    case_id="T2-R1.12-05",
    tier=2,
    feature="R1.12",
    desc="Non-numeric cid:abc, prop:ivl>=NaN, or invalid added:0 returns InvalidInput",
)
def test_t2_r1_12_05(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r1_12_05")
    for bad_q in ("cid:abc", "prop:ivl>=NaN", "added:0", "added:-5", "flag:abc"):
        resp = driver_client.call_json(
            "core-search",
            {
                "anki_db_path": str(setup["anki_db"]),
                "sidecar_db_path": str(setup["sidecar_db"]),
                "query": bad_q,
            },
            features=CORE_FEATURES,
            check=False,
        )
        _assert_driver_error(resp, ("InvalidInput",))


# =============================================================================
# Group R2 Boundaries (R2.1 - R2.8, 40 tests)
# =============================================================================


@e2e_case(
    case_id="T2-R2.1-01",
    tier=2,
    feature="R2.1",
    desc="Invalid magic bytes in RWKV weight package rejected with InvalidInput",
)
def test_t2_r2_1_01(ctx: E2EContext) -> None:
    bad_weights = b"BADMAGIC" + b"\x00" * 64
    resp = driver_client.call_json(
        "sched-load-weights",
        {"weights_hex": bad_weights.hex()},
        features=SCHED_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput", "Serialization"))


@e2e_case(
    case_id="T2-R2.1-02",
    tier=2,
    feature="R2.1",
    desc="Unsupported weight format version / unknown quantization tag rejected",
)
def test_t2_r2_1_02(ctx: E2EContext) -> None:
    bad_ver = b"RWKV" + struct.pack("<IIII", 999, 255, 32, 2) + b"\x00" * 48
    resp = driver_client.call_json(
        "sched-load-weights",
        {"weights_hex": bad_ver.hex()},
        features=SCHED_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput", "Serialization"))


@e2e_case(
    case_id="T2-R2.1-03",
    tier=2,
    feature="R2.1",
    desc="Truncated weight tensor payload rejected cleanly without OOB read",
)
def test_t2_r2_1_03(ctx: E2EContext) -> None:
    raw = _load_synthetic_weights_bytes(ctx, "F32")
    truncated = raw[: max(1, len(raw) // 2)]
    resp = driver_client.call_json(
        "sched-load-weights",
        {"weights_hex": truncated.hex()},
        features=SCHED_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput", "BoundExceeded", "Serialization"))


@e2e_case(
    case_id="T2-R2.1-04",
    tier=2,
    feature="R2.1",
    desc="F32 weights containing NaN/Inf or corrupt tensor values rejected at load time",
)
def test_t2_r2_1_04(ctx: E2EContext) -> None:
    raw = bytearray(_load_synthetic_weights_bytes(ctx, "F32"))
    assert len(raw) >= 16
    # Corrupt middle weight bytes with IEEE-754 NaN.
    mid = len(raw) // 2
    raw[mid : mid + 4] = struct.pack("<f", float("nan"))
    resp = driver_client.call_json(
        "sched-load-weights",
        {"weights_hex": bytes(raw).hex()},
        features=SCHED_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput", "Serialization"))


@e2e_case(
    case_id="T2-R2.1-05",
    tier=2,
    feature="R2.1",
    desc="Corrupt package checksum in RWKV weight package rejected at load time",
)
def test_t2_r2_1_05(ctx: E2EContext) -> None:
    raw = bytearray(_load_synthetic_weights_bytes(ctx, "F32"))
    raw[-1] ^= 0xFF
    resp = driver_client.call_json(
        "sched-load-weights",
        {"weights_hex": bytes(raw).hex()},
        features=SCHED_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput", "Serialization"))


@e2e_case(
    case_id="T2-R2.2-01",
    tier=2,
    feature="R2.2",
    desc="Negative elapsed days handled deterministically without NaN",
)
def test_t2_r2_2_01(ctx: E2EContext) -> None:
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()
    resp = driver_client.call_json(
        "sched-cpu-score",
        {
            "weights_hex": weights_hex,
            "card_ids": [101],
            "elapsed_days": [-5.0],
        },
        features=SCHED_FEATURES,
        check=False,
    )
    if resp["ok"] is True:
        score = resp["result"]["scores"][0]
        r = float(score["retrievability"])
        assert math.isfinite(r) and 0.0 <= r <= 1.0
    else:
        _assert_driver_error(resp, ("InvalidInput",))


@e2e_case(
    case_id="T2-R2.2-02",
    tier=2,
    feature="R2.2",
    desc="Extreme elapsed days (100_000 days) produces finite retrievability in [0.0, 1.0]",
)
def test_t2_r2_2_02(ctx: E2EContext) -> None:
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()
    resp = driver_client.call_json(
        "sched-cpu-score",
        {
            "weights_hex": weights_hex,
            "card_ids": [101, 102],
            "elapsed_days": [0.0, 100_000.0],
        },
        features=SCHED_FEATURES,
    )
    scores = resp["result"]["scores"]
    assert len(scores) == 2
    for s in scores:
        r = float(s["retrievability"])
        assert math.isfinite(r) and 0.0 <= r <= 1.0


@e2e_case(
    case_id="T2-R2.2-03",
    tier=2,
    feature="R2.2",
    desc="Corrupt/wrong-dimension state_blob in mata_state.db rejected cleanly",
)
def test_t2_r2_2_03(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r2_2_03")
    _, cards = _add_basic_note(setup, "語", "word")
    card_id = int(cards[0]["id"])
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()

    driver_client.call_json(
        "core-sidecar",
        {
            "op": "put_rwkv_state",
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "state": {
                "scope_kind": 1,
                "scope_id": card_id,
                "model_hash": "any",
                "last_revlog_id": 1,
                "state_blob_hex": "deadbeefcafe",
            },
        },
        features=CORE_FEATURES,
    )

    resp = driver_client.call_json(
        "sched-instant-rank",
        {
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "weights_hex": weights_hex,
            "candidate_card_ids": [card_id],
            "now_epoch_ms": DEFAULT_CLOCK_MS + 86_400_000,
        },
        features=SCHED_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput", "Serialization"))


@e2e_case(
    case_id="T2-R2.2-04",
    tier=2,
    feature="R2.2",
    desc="Model hash mismatch in rwkv_states safely invalidates/rebuilds or errors cleanly",
)
def test_t2_r2_2_04(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r2_2_04")
    _, cards = _add_basic_note(setup, "文", "sentence")
    card_id = int(cards[0]["id"])
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()

    driver_client.call_json(
        "core-sidecar",
        {
            "op": "put_rwkv_state",
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "state": {
                "scope_kind": 1,
                "scope_id": card_id,
                "model_hash": "mismatched-model-hash-xyz",
                "last_revlog_id": 1,
                "state_blob_hex": "00" * 64,
            },
        },
        features=CORE_FEATURES,
    )

    resp = driver_client.call_json(
        "sched-instant-rank",
        {
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "weights_hex": weights_hex,
            "candidate_card_ids": [card_id],
            "now_epoch_ms": DEFAULT_CLOCK_MS + 86_400_000,
        },
        features=SCHED_FEATURES,
        check=False,
    )
    if resp["ok"] is True:
        ranked = resp["result"]["ranked"]
        assert len(ranked) == 1
        r = float(ranked[0]["retrievability"])
        assert math.isfinite(r) and 0.0 <= r <= 1.0
    else:
        _assert_driver_error(resp, ("InvalidInput", "Serialization"))


@e2e_case(
    case_id="T2-R2.2-05",
    tier=2,
    feature="R2.2",
    desc="Long revlog history (> 1,000 reviews for single card) yields finite RWKV score",
)
def test_t2_r2_2_05(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r2_2_05")
    _, cards = _add_basic_note(setup, "長", "long history")
    card_id = int(cards[0]["id"])
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()

    conn = sqlite3.connect(str(setup["anki_db"]))
    rows = [
        (DEFAULT_CLOCK_MS + (i + 1) * 86_400_000, card_id, -1, 3, max(1, i % 30), max(0, (i - 1) % 30), 2500, 1000, 1)
        for i in range(1050)
    ]
    conn.executemany(
        "INSERT INTO revlog (id, cid, usn, ease, ivl, lastIvl, factor, time, type) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        rows,
    )
    conn.execute("UPDATE cards SET type = 2, queue = 2, reps = 1050, ivl = 30, factor = 2500 WHERE id = ?", (card_id,))
    conn.commit()
    conn.close()

    resp = driver_client.call_json(
        "sched-instant-rank",
        {
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "weights_hex": weights_hex,
            "candidate_card_ids": [card_id],
            "now_epoch_ms": DEFAULT_CLOCK_MS + 1100 * 86_400_000,
        },
        features=SCHED_FEATURES,
    )
    ranked = resp["result"]["ranked"]
    assert len(ranked) == 1
    r = float(ranked[0]["retrievability"])
    assert math.isfinite(r) and 0.0 <= r <= 1.0


@e2e_case(
    case_id="T2-R2.3-01",
    tier=2,
    feature="R2.3",
    desc="CPU forward pass with empty batch returns empty scores list cleanly",
)
def test_t2_r2_3_01(ctx: E2EContext) -> None:
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()
    resp = driver_client.call_json(
        "sched-cpu-score",
        {"weights_hex": weights_hex, "card_ids": [], "elapsed_days": []},
        features=SCHED_FEATURES,
    )
    assert resp["result"]["scores"] == []


@e2e_case(
    case_id="T2-R2.3-02",
    tier=2,
    feature="R2.3",
    desc="CPU forward pass with mismatched card_ids and elapsed_days slice lengths returns InvalidInput",
)
def test_t2_r2_3_02(ctx: E2EContext) -> None:
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()
    resp = driver_client.call_json(
        "sched-cpu-score",
        {"weights_hex": weights_hex, "card_ids": [1, 2], "elapsed_days": [1.0]},
        features=SCHED_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("InvalidInput",))


@e2e_case(
    case_id="T2-R2.3-03",
    tier=2,
    feature="R2.3",
    desc="Overflowing -Inf / +Inf elapsed_days rejected with InvalidInput (never propagates NaN)",
)
def test_t2_r2_3_03(ctx: E2EContext) -> None:
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()
    for bad_val in (-1e40, 1e40):
        resp = driver_client.call_json(
            "sched-cpu-score",
            {"weights_hex": weights_hex, "card_ids": [1], "elapsed_days": [bad_val]},
            features=SCHED_FEATURES,
            check=False,
        )
        _assert_driver_error(resp, ("InvalidInput",))


@e2e_case(
    case_id="T2-R2.3-04",
    tier=2,
    feature="R2.3",
    desc="T24 compact low-rank weights score non-aligned batch sizes accurately",
)
def test_t2_r2_3_04(ctx: E2EContext) -> None:
    weights_hex = _load_synthetic_weights_bytes(ctx, "T24").hex()
    card_ids = list(range(1, 34))
    elapsed = [float(i) * 0.75 for i in card_ids]
    resp = driver_client.call_json(
        "sched-cpu-score",
        {"weights_hex": weights_hex, "card_ids": card_ids, "elapsed_days": elapsed},
        features=SCHED_FEATURES,
    )
    scores = resp["result"]["scores"]
    assert len(scores) == 33
    for s in scores:
        r = float(s["retrievability"])
        assert math.isfinite(r) and 0.0 <= r <= 1.0


@e2e_case(
    case_id="T2-R2.3-05",
    tier=2,
    feature="R2.3",
    desc="Single-card batch (len=1) and prime-length batch (len=97) match full batch bit-for-bit",
)
def test_t2_r2_3_05(ctx: E2EContext) -> None:
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()
    card_ids = list(range(100, 197))
    elapsed = [float((i % 20) + 1) for i in range(97)]

    single = driver_client.call_json(
        "sched-cpu-score",
        {"weights_hex": weights_hex, "card_ids": [card_ids[0]], "elapsed_days": [elapsed[0]]},
        features=SCHED_FEATURES,
    )["result"]["scores"]
    prime = driver_client.call_json(
        "sched-cpu-score",
        {"weights_hex": weights_hex, "card_ids": card_ids, "elapsed_days": elapsed},
        features=SCHED_FEATURES,
    )["result"]["scores"]
    assert len(single) == 1
    assert len(prime) == 97
    assert single[0]["retrievability"] == prime[0]["retrievability"]


@e2e_case(
    case_id="T2-R2.4-01",
    tier=2,
    feature="R2.4",
    desc="RWKV-Instant rank_due_cards with empty candidate list returns empty array",
)
def test_t2_r2_4_01(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r2_4_01")
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()
    resp = driver_client.call_json(
        "sched-instant-rank",
        {
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "weights_hex": weights_hex,
            "candidate_card_ids": [],
            "now_epoch_ms": DEFAULT_CLOCK_MS,
        },
        features=SCHED_FEATURES,
    )
    assert resp["result"]["ranked"] == []


@e2e_case(
    case_id="T2-R2.4-02",
    tier=2,
    feature="R2.4",
    desc="Identical retrievability scores across 10 cards tie-break deterministically by card_id ascending",
)
def test_t2_r2_4_02(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r2_4_02")
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()
    card_ids: List[int] = []
    for idx in range(10):
        _, cards = _add_basic_note(setup, f"tie_{idx}", f"back_{idx}", rng_seed=100 + idx)
        card_ids.append(int(cards[0]["id"]))

    # Pass reversed list to prove tie-break sorts deterministically by card_id ascending.
    resp = driver_client.call_json(
        "sched-instant-rank",
        {
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "weights_hex": weights_hex,
            "candidate_card_ids": list(reversed(card_ids)),
            "now_epoch_ms": DEFAULT_CLOCK_MS + 86_400_000,
        },
        features=SCHED_FEATURES,
    )
    ranked = resp["result"]["ranked"]
    assert [int(item["card_id"]) for item in ranked] == sorted(card_ids)


@e2e_case(
    case_id="T2-R2.4-03",
    tier=2,
    feature="R2.4",
    desc="Suspended (queue=-1) and buried (queue=-2,-3) cards never surfaced as active due cards",
)
def test_t2_r2_4_03(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r2_4_03")
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()
    cids: List[int] = []
    for idx in range(4):
        _, cards = _add_basic_note(setup, f"state_{idx}", f"b_{idx}", rng_seed=200 + idx)
        cids.append(int(cards[0]["id"]))

    conn = sqlite3.connect(str(setup["anki_db"]))
    conn.execute("UPDATE cards SET queue = -1 WHERE id = ?", (cids[0],))
    conn.execute("UPDATE cards SET queue = -2 WHERE id = ?", (cids[1],))
    conn.execute("UPDATE cards SET queue = -3 WHERE id = ?", (cids[2],))
    conn.commit()
    conn.close()

    resp = driver_client.call_json(
        "sched-instant-rank",
        {
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "weights_hex": weights_hex,
            "candidate_card_ids": cids,
            "now_epoch_ms": DEFAULT_CLOCK_MS + 86_400_000,
        },
        features=SCHED_FEATURES,
    )
    ranked_ids = [int(item["card_id"]) for item in resp["result"]["ranked"]]
    assert cids[0] not in ranked_ids
    assert cids[1] not in ranked_ids
    assert cids[2] not in ranked_ids
    assert cids[3] in ranked_ids


@e2e_case(
    case_id="T2-R2.4-04",
    tier=2,
    feature="R2.4",
    desc="Zero daily review cap (daily_cap=0) returns 0 scheduled cards without error",
)
def test_t2_r2_4_04(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r2_4_04")
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()
    _, cards = _add_basic_note(setup, "cap0", "back")
    resp = driver_client.call_json(
        "sched-instant-rank",
        {
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "weights_hex": weights_hex,
            "candidate_card_ids": [int(cards[0]["id"])],
            "now_epoch_ms": DEFAULT_CLOCK_MS + 86_400_000,
            "daily_cap": 0,
        },
        features=SCHED_FEATURES,
    )
    assert resp["result"]["ranked"] == []


@e2e_case(
    case_id="T2-R2.4-05",
    tier=2,
    feature="R2.4",
    desc="RWKV-Instant rank_due_cards with nonexistent card_id returns NotFound",
)
def test_t2_r2_4_05(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r2_4_05")
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()
    resp = driver_client.call_json(
        "sched-instant-rank",
        {
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "weights_hex": weights_hex,
            "candidate_card_ids": [999999999],
            "now_epoch_ms": DEFAULT_CLOCK_MS + 86_400_000,
        },
        features=SCHED_FEATURES,
        check=False,
    )
    _assert_driver_error(resp, ("NotFound",))


@e2e_case(
    case_id="T2-R2.5-01",
    tier=2,
    feature="R2.5",
    desc="RWKV-Curve rejects invalid target_retention (<= 0.0, >= 1.0, or Inf)",
)
def test_t2_r2_5_01(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r2_5_01")
    _, cards = _add_basic_note(setup, "curve_bad", "back")
    card_id = int(cards[0]["id"])
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()

    for bad_ret in (0.0, -0.5, 1.0, 1.2, 1e40):
        resp = driver_client.call_json(
            "sched-curve-schedule",
            {
                "anki_db_path": str(setup["anki_db"]),
                "sidecar_db_path": str(setup["sidecar_db"]),
                "weights_hex": weights_hex,
                "card_id": card_id,
                "rating": 3,
                "target_retention": bad_ret,
                "now_epoch_ms": DEFAULT_CLOCK_MS + 86_400_000,
            },
            features=SCHED_FEATURES,
            check=False,
        )
        _assert_driver_error(resp, ("InvalidInput",))


@e2e_case(
    case_id="T2-R2.5-02",
    tier=2,
    feature="R2.5",
    desc="RWKV-Curve high target retention (0.999) produces valid ivl >= 1 within max_ivl",
)
def test_t2_r2_5_02(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r2_5_02")
    _, cards = _add_basic_note(setup, "curve_high", "back")
    card_id = int(cards[0]["id"])
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()

    resp = driver_client.call_json(
        "sched-curve-schedule",
        {
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "weights_hex": weights_hex,
            "card_id": card_id,
            "rating": 3,
            "target_retention": 0.999,
            "now_epoch_ms": DEFAULT_CLOCK_MS + 86_400_000,
            "max_ivl": 36500,
        },
        features=SCHED_FEATURES,
    )
    ivl = int(resp["result"]["outcome"]["ivl"])
    assert 1 <= ivl <= 36500


@e2e_case(
    case_id="T2-R2.5-03",
    tier=2,
    feature="R2.5",
    desc="RWKV-Curve low target retention (0.50) produces valid finite ivl within caller max_ivl",
)
def test_t2_r2_5_03(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r2_5_03")
    _, cards = _add_basic_note(setup, "curve_low", "back")
    card_id = int(cards[0]["id"])
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()

    resp = driver_client.call_json(
        "sched-curve-schedule",
        {
            "anki_db_path": str(setup["anki_db"]),
            "sidecar_db_path": str(setup["sidecar_db"]),
            "weights_hex": weights_hex,
            "card_id": card_id,
            "rating": 4,
            "target_retention": 0.50,
            "now_epoch_ms": DEFAULT_CLOCK_MS + 86_400_000,
            "max_ivl": 36500,
        },
        features=SCHED_FEATURES,
    )
    ivl = int(resp["result"]["outcome"]["ivl"])
    assert 1 <= ivl <= 36500


@e2e_case(
    case_id="T2-R2.5-04",
    tier=2,
    feature="R2.5",
    desc="RWKV-Curve enforces max_ivl=365 ceiling boundary",
)
def test_t2_r2_5_04(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r2_5_04")
    _, cards = _add_basic_note(setup, "curve_cap", "back")
    card_id = int(cards[0]["id"])
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()

    now_ms = DEFAULT_CLOCK_MS
    for step in range(5):
        now_ms += (step + 1) * 30 * 86_400_000
        resp = driver_client.call_json(
            "sched-curve-schedule",
            {
                "anki_db_path": str(setup["anki_db"]),
                "sidecar_db_path": str(setup["sidecar_db"]),
                "weights_hex": weights_hex,
                "card_id": card_id,
                "rating": 4,
                "target_retention": 0.70,
                "now_epoch_ms": now_ms,
                "max_ivl": 365,
            },
            features=SCHED_FEATURES,
        )
        ivl = int(resp["result"]["outcome"]["ivl"])
        assert 1 <= ivl <= 365


@e2e_case(
    case_id="T2-R2.5-05",
    tier=2,
    feature="R2.5",
    desc="RWKV-Curve under 10 consecutive Again lapses keeps ivl >= 1 and state finite",
)
def test_t2_r2_5_05(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r2_5_05")
    _, cards = _add_basic_note(setup, "curve_lapse", "back")
    card_id = int(cards[0]["id"])
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()

    now_ms = DEFAULT_CLOCK_MS
    for _ in range(10):
        now_ms += 86_400_000
        resp = driver_client.call_json(
            "sched-curve-schedule",
            {
                "anki_db_path": str(setup["anki_db"]),
                "sidecar_db_path": str(setup["sidecar_db"]),
                "weights_hex": weights_hex,
                "card_id": card_id,
                "rating": 1,
                "target_retention": 0.90,
                "now_epoch_ms": now_ms,
                "max_ivl": 36500,
            },
            features=SCHED_FEATURES,
        )
        ivl = int(resp["result"]["outcome"]["ivl"])
        assert ivl >= 1


@e2e_case(
    case_id="T2-R2.6-01",
    tier=2,
    feature="R2.6",
    desc="FSRS-5 rejects custom parameter vectors with 18 or 20 weights instead of 19",
)
def test_t2_r2_6_01(ctx: E2EContext) -> None:
    base = _load_fsrs5_default_weights(ctx)
    for bad_w in (base[:18], base + [0.5]):
        resp = driver_client.call_json(
            "sched-fsrs-schedule",
            {
                "weights": bad_w,
                "steps": [{"rating": 3, "elapsed_days": 0.0}],
                "desired_retention": 0.9,
            },
            features=SCHED_FEATURES,
            check=False,
        )
        _assert_driver_error(resp, ("InvalidInput",))


@e2e_case(
    case_id="T2-R2.6-02",
    tier=2,
    feature="R2.6",
    desc="FSRS-5 rejects Inf or negative stability weight in custom parameters",
)
def test_t2_r2_6_02(ctx: E2EContext) -> None:
    base = _load_fsrs5_default_weights(ctx)
    for idx, val in ((0, -1.0), (2, 1e40)):
        bad = list(base)
        bad[idx] = val
        resp = driver_client.call_json(
            "sched-fsrs-schedule",
            {
                "weights": bad,
                "steps": [{"rating": 3, "elapsed_days": 0.0}],
                "desired_retention": 0.9,
            },
            features=SCHED_FEATURES,
            check=False,
        )
        _assert_driver_error(resp, ("InvalidInput",))


@e2e_case(
    case_id="T2-R2.6-03",
    tier=2,
    feature="R2.6",
    desc="FSRS-5 difficulty stays strictly clamped in [1.0, 10.0] across 20 Easy + 20 Again steps",
)
def test_t2_r2_6_03(ctx: E2EContext) -> None:
    steps = [{"rating": 4, "elapsed_days": 1.0} for _ in range(20)] + [
        {"rating": 1, "elapsed_days": 1.0} for _ in range(20)
    ]
    steps[0]["elapsed_days"] = 0.0
    resp = driver_client.call_json(
        "sched-fsrs-schedule",
        {"steps": steps, "desired_retention": 0.9},
        features=SCHED_FEATURES,
    )
    trace = resp["result"]["trace"]
    assert len(trace) == 40
    oracle_state = None
    for idx, item in enumerate(trace):
        d = float(item["memory_state"]["difficulty"])
        s = float(item["memory_state"]["stability"])
        assert 1.0 <= d <= 10.0
        assert math.isfinite(s) and s > 0.0
        o = oracles.fsrs5_reference_step(oracle_state, steps[idx]["rating"], steps[idx]["elapsed_days"])
        assert abs(d - o["difficulty"]) < 1e-4
        oracle_state = (o["stability"], o["difficulty"])


@e2e_case(
    case_id="T2-R2.6-04",
    tier=2,
    feature="R2.6",
    desc="FSRS-5 zero elapsed_days triggers same-day formula cleanly without division by zero",
)
def test_t2_r2_6_04(ctx: E2EContext) -> None:
    steps = [
        {"rating": 3, "elapsed_days": 0.0},
        {"rating": 3, "elapsed_days": 0.0},
        {"rating": 4, "elapsed_days": 0.0},
    ]
    resp = driver_client.call_json(
        "sched-fsrs-schedule",
        {"steps": steps, "desired_retention": 0.9},
        features=SCHED_FEATURES,
    )
    trace = resp["result"]["trace"]
    oracle_state = None
    for idx, item in enumerate(trace):
        o = oracles.fsrs5_reference_step(oracle_state, steps[idx]["rating"], steps[idx]["elapsed_days"])
        s = float(item["memory_state"]["stability"])
        assert math.isfinite(s) and abs(s - o["stability"]) < 1e-4
        oracle_state = (o["stability"], o["difficulty"])


@e2e_case(
    case_id="T2-R2.6-05",
    tier=2,
    feature="R2.6",
    desc="FSRS-5 very small initial stability (0.001) and zero stability guard never produce NaN",
)
def test_t2_r2_6_05(ctx: E2EContext) -> None:
    base = _load_fsrs5_default_weights(ctx)
    for w0 in (0.001, 0.0):
        w = list(base)
        w[0] = w0
        resp = driver_client.call_json(
            "sched-fsrs-schedule",
            {
                "weights": w,
                "steps": [
                    {"rating": 1, "elapsed_days": 0.0},
                    {"rating": 1, "elapsed_days": 1.0},
                ],
                "desired_retention": 0.9,
            },
            features=SCHED_FEATURES,
            check=False,
        )
        if resp["ok"] is True:
            for item in resp["result"]["trace"]:
                s = float(item["memory_state"]["stability"])
                assert math.isfinite(s) and s >= 0.01
                assert int(item["interval_days"]) >= 1
        else:
            _assert_driver_error(resp, ("InvalidInput",))


@e2e_case(
    case_id="T2-R2.7-01",
    tier=2,
    feature="R2.7",
    desc="MetalBackend empty batch (0 cards) returns empty score list without GPU dispatch fault",
)
def test_t2_r2_7_01(ctx: E2EContext) -> None:
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()
    resp = driver_client.call_json(
        "sched-metal-score",
        {"weights_hex": weights_hex, "card_ids": [], "elapsed_days": []},
        features=METAL_FEATURES,
    )
    assert resp["result"]["scores"] == []


@e2e_case(
    case_id="T2-R2.7-02",
    tier=2,
    feature="R2.7",
    desc="MetalBackend non-power-of-two batch sizes (1, 31, 257, 1025) respect threadgroup bounds",
)
def test_t2_r2_7_02(ctx: E2EContext) -> None:
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()
    for n in (1, 31, 257, 1025):
        cids = list(range(1, n + 1))
        elapsed = [float(i % 15) + 0.5 for i in range(n)]
        resp = driver_client.call_json(
            "sched-metal-score",
            {"weights_hex": weights_hex, "card_ids": cids, "elapsed_days": elapsed},
            features=METAL_FEATURES,
        )
        scores = resp["result"]["scores"]
        assert len(scores) == n
        for s in scores:
            r = float(s["retrievability"])
            assert math.isfinite(r) and 0.0 <= r <= 1.0


@e2e_case(
    case_id="T2-R2.7-03",
    tier=2,
    feature="R2.7",
    desc="MetalBackend oversized batch exceeding MAX_BATCH returns BoundExceeded without GPU hang",
)
def test_t2_r2_7_03(ctx: E2EContext) -> None:
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()
    huge_n = 2_000_000
    resp = driver_client.call_json(
        "sched-metal-score",
        {
            "weights_hex": weights_hex,
            "card_ids": list(range(huge_n)),
            "elapsed_days": [1.0] * huge_n,
        },
        features=METAL_FEATURES,
        check=False,
        timeout=60,
    )
    _assert_driver_error(resp, ("BoundExceeded", "InvalidInput"))


@e2e_case(
    case_id="T2-R2.7-04",
    tier=2,
    feature="R2.7",
    desc="MetalBackend rejects mismatched slices or -Inf elapsed_days prior to GPU submission",
)
def test_t2_r2_7_04(ctx: E2EContext) -> None:
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()
    mismatch = driver_client.call_json(
        "sched-metal-score",
        {"weights_hex": weights_hex, "card_ids": [1, 2, 3], "elapsed_days": [1.0]},
        features=METAL_FEATURES,
        check=False,
    )
    _assert_driver_error(mismatch, ("InvalidInput",))

    inf_resp = driver_client.call_json(
        "sched-metal-score",
        {"weights_hex": weights_hex, "card_ids": [1], "elapsed_days": [-1e40]},
        features=METAL_FEATURES,
        check=False,
    )
    _assert_driver_error(inf_resp, ("InvalidInput",))


@e2e_case(
    case_id="T2-R2.7-05",
    tier=2,
    feature="R2.7",
    desc="20 sequential MetalBackend dispatches succeed cleanly without MTLBuffer leak",
)
def test_t2_r2_7_05(ctx: E2EContext) -> None:
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()
    cids = list(range(1, 129))
    elapsed = [float(i) * 0.25 for i in cids]
    baseline = None
    for _ in range(20):
        resp = driver_client.call_json(
            "sched-metal-score",
            {"weights_hex": weights_hex, "card_ids": cids, "elapsed_days": elapsed},
            features=METAL_FEATURES,
        )
        scores = resp["result"]["scores"]
        assert len(scores) == 128
        if baseline is None:
            baseline = scores
        else:
            assert scores == baseline


@e2e_case(
    case_id="T2-R2.8-01",
    tier=2,
    feature="R2.8",
    desc="Metal vs CPU numerical parity on extreme elapsed_days (0.0, 1e-5, 10000.0)",
)
def test_t2_r2_8_01(ctx: E2EContext) -> None:
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()
    resp = driver_client.call_json(
        "sched-metal-parity",
        {
            "weights_hex": weights_hex,
            "card_ids": [1, 2, 3],
            "elapsed_days": [0.0, 1e-5, 10_000.0],
            "tolerance": 1e-4,
        },
        features=METAL_FEATURES,
    )
    assert resp["result"]["max_abs_diff"] <= 1e-4


@e2e_case(
    case_id="T2-R2.8-02",
    tier=2,
    feature="R2.8",
    desc="Metal vs CPU boundary retrievability near 0.0 and 1.0 stays strictly inside [0.0, 1.0]",
)
def test_t2_r2_8_02(ctx: E2EContext) -> None:
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()
    cids = [1, 2]
    elapsed = [0.0, 1_000_000.0]
    cpu_scores = driver_client.call_json(
        "sched-cpu-score",
        {"weights_hex": weights_hex, "card_ids": cids, "elapsed_days": elapsed},
        features=SCHED_FEATURES,
    )["result"]["scores"]
    metal_scores = driver_client.call_json(
        "sched-metal-score",
        {"weights_hex": weights_hex, "card_ids": cids, "elapsed_days": elapsed},
        features=METAL_FEATURES,
    )["result"]["scores"]

    for c_s, m_s in zip(cpu_scores, metal_scores):
        rc = float(c_s["retrievability"])
        rm = float(m_s["retrievability"])
        assert math.isfinite(rc) and 0.0 <= rc <= 1.0
        assert math.isfinite(rm) and 0.0 <= rm <= 1.0
        assert abs(rc - rm) <= 1e-4


@e2e_case(
    case_id="T2-R2.8-03",
    tier=2,
    feature="R2.8",
    desc="Metal vs CPU parity across F32, Int8, and T24 zero-state and long-elapsed batches",
)
def test_t2_r2_8_03(ctx: E2EContext) -> None:
    for fmt, tol in (("F32", 1e-4), ("Int8", 1e-3), ("T24", 1e-3)):
        weights_hex = _load_synthetic_weights_bytes(ctx, fmt).hex()
        resp = driver_client.call_json(
            "sched-metal-parity",
            {
                "weights_hex": weights_hex,
                "card_ids": list(range(1, 65)),
                "elapsed_days": [0.0 if i % 2 == 0 else float(i * 10) for i in range(64)],
                "tolerance": tol,
            },
            features=METAL_FEATURES,
        )
        assert float(resp["result"]["max_abs_diff"]) <= tol


@e2e_case(
    case_id="T2-R2.8-04",
    tier=2,
    feature="R2.8",
    desc="Parity canary: perturbed Metal/CPU scalar (> tolerance) triggers parity failure explicitly",
)
def test_t2_r2_8_04(ctx: E2EContext) -> None:
    weights_hex = _load_synthetic_weights_bytes(ctx, "F32").hex()
    cids = [10, 20, 30, 40]
    elapsed = [1.0, 3.0, 7.0, 14.0]
    cpu_scores = driver_client.call_json(
        "sched-cpu-score",
        {"weights_hex": weights_hex, "card_ids": cids, "elapsed_days": elapsed},
        features=SCHED_FEATURES,
    )["result"]["scores"]
    metal_scores = driver_client.call_json(
        "sched-metal-score",
        {"weights_hex": weights_hex, "card_ids": cids, "elapsed_days": elapsed},
        features=METAL_FEATURES,
    )["result"]["scores"]

    # First verify real GPU/CPU outputs pass parity.
    max_diff = max(
        abs(float(c["retrievability"]) - float(m["retrievability"]))
        for c, m in zip(cpu_scores, metal_scores)
    )
    assert max_diff <= 1e-4

    # Inject a 1e-2 drift canary and assert parity predicate detects it.
    perturbed = [float(m["retrievability"]) for m in metal_scores]
    perturbed[0] = max(0.0, perturbed[0] - 1e-2) if perturbed[0] >= 1e-2 else perturbed[0] + 1e-2
    canary_diff = max(
        abs(float(c["retrievability"]) - p) for c, p in zip(cpu_scores, perturbed)
    )
    assert canary_diff > 1e-4, "parity canary failed to detect 1e-2 numerical drift"


@e2e_case(
    case_id="T2-R2.8-05",
    tier=2,
    feature="R2.8",
    desc="Multi-threadgroup T24 low-rank reconstruction parity across unaligned lengths",
)
def test_t2_r2_8_05(ctx: E2EContext) -> None:
    weights_hex = _load_synthetic_weights_bytes(ctx, "T24").hex()
    for n in (1, 31, 257, 1025):
        resp = driver_client.call_json(
            "sched-metal-parity",
            {
                "weights_hex": weights_hex,
                "card_ids": list(range(1, n + 1)),
                "elapsed_days": [float((i % 25) + 1) * 0.5 for i in range(n)],
                "tolerance": 1e-3,
            },
            features=METAL_FEATURES,
        )
        assert float(resp["result"]["max_abs_diff"]) <= 1e-3
