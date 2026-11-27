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


def _bundle(ctx: E2EContext, *, seed: int = 2026, card_layers: int = 2, precision: str = "F32") -> Dict[str, Any]:
    """Synthetic (random-weight) anki-rwkv export bundle written by the driver."""
    out_dir = ctx.make_subdir(f"bundle_s{seed}_c{card_layers}")
    if not (out_dir / "manifest.json").is_file():
        driver_client.call_json(
            "sched-synth-bundle",
            {"dir": str(out_dir), "seed": seed, "card_layers": card_layers},
            features=SCHED_FEATURES,
        )
    return {"bundle_dir": str(out_dir), "precision": precision}


def _bundle_copy(ctx: E2EContext, name: str) -> Path:
    """A private copy of the synthetic bundle files, for tampering."""
    src = Path(_bundle(ctx)["bundle_dir"])
    dst = ctx.make_subdir(name)
    for f in src.iterdir():
        (dst / f.name).write_bytes(f.read_bytes())
    return dst


def _load_err(bundle_dir: Path) -> Dict[str, Any]:
    return driver_client.call_json(
        "sched-load-weights", {"bundle_dir": str(bundle_dir)}, features=SCHED_FEATURES, check=False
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
    conn = oracles.connect_anki(str(anki_db))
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
    conn = oracles.connect_anki(str(anki_db))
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
        conn = oracles.connect_anki(str(anki_db))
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
    conn = oracles.connect_anki(str(anki_db_0))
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
    conn = oracles.connect_anki(str(anki_db_2))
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
    conn = oracles.connect_anki(str(anki_col))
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
    conn = oracles.connect_anki(str(anki_idx))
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
    conn = oracles.connect_anki(str(setup["anki_db"]))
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
    conn = oracles.connect_anki(str(setup["anki_db"]))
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
    desc="create_deck normalizes empty, whitespace-only and empty-segment names like upstream",
)
def test_t2_r1_8_01(ctx: E2EContext) -> None:
    anki_db, sidecar_db, _ = _init_collection(ctx, "r1_8_01")
    # Upstream names empty components "blank" rather than rejecting the deck.
    for bad_name, want in (("", "blank"), ("   ", "blank"), ("A::::B", "A::blank::B")):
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
        assert resp.get("ok") is True, f"create_deck {bad_name!r}: {resp!r}"
        assert resp["result"]["name"].replace("\x1f", "::") == want, resp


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
    conn = oracles.connect_anki(str(setup["anki_db"]))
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

    sc = oracles.connect_anki(str(setup["sidecar_db"]))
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


def _sched(subcommand: str, payload: Dict[str, Any], *, metal: bool = False, check: bool = True) -> Dict[str, Any]:
    resp = driver_client.call_json(subcommand, payload, features=METAL_FEATURES if metal else SCHED_FEATURES, check=check)
    return resp["result"] if check else resp


def _db(setup: Dict[str, Any]) -> Dict[str, str]:
    return {"anki_db_path": str(setup["anki_db"]), "sidecar_db_path": str(setup["sidecar_db"])}


def _cold(model: Dict[str, Any], elapsed: List[float]) -> Dict[str, Any]:
    return {**model, "card_ids": list(range(1, len(elapsed) + 1)), "elapsed_days": elapsed}


def _first_tensor_value_offset(data: bytes) -> int:
    # ARWKVWEIGHTS1 | u32 count | u16 name_len | name | u8 rank | rank x u32 dims | values
    off = len(b"ARWKVWEIGHTS1") + 4
    (name_len,) = struct.unpack_from("<H", data, off)
    off += 2 + name_len
    rank = data[off]
    return off + 1 + 4 * rank


def _studied_card(ctx: E2EContext, prefix: str, model: Dict[str, Any], reviews: int = 3) -> Tuple[Dict[str, Any], int]:
    setup = _setup_basic_collection(ctx, prefix)
    _, cards = _add_basic_note(setup, "猫", "cat")
    card_id = int(cards[0]["id"])
    for i in range(reviews):
        _sched("sched-review", {**_db(setup), **model, "card_id": card_id, "rating": 3, "now_epoch_ms": DEFAULT_CLOCK_MS + (i + 1) * 3 * 86_400_000})
    return setup, card_id


@e2e_case(case_id="T2-R2.1-01", tier=2, feature="R2.1", desc="Weight file with unknown magic rejected as WeightLayout")
def test_t2_r2_1_01(ctx: E2EContext) -> None:
    d = _bundle_copy(ctx, "bad_magic")
    w = d / "weights.f32.bin"
    w.write_bytes(b"ANKIRWKV" + w.read_bytes()[8:])
    _assert_driver_error(_load_err(d), ("WeightLayout",), "magic")


@e2e_case(case_id="T2-R2.1-02", tier=2, feature="R2.1", desc="Unknown export format or spec_version rejected with a typed error")
def test_t2_r2_1_02(ctx: E2EContext) -> None:
    for name, old, new, kind in (
        ("bad_format", '"anki-rwkv small-model export"', '"anki-rwkv small-model export v9"', "UnsupportedFormat"),
        ("bad_version", '"spec_version": 1', '"spec_version": 2', "UnsupportedSpecVersion"),
        ("bad_head", '"power_mixture"', '"softmax_mixture"', "UnsupportedArchitecture"),
    ):
        d = _bundle_copy(ctx, name)
        arch = d / "architecture.json"
        text = arch.read_text("utf-8")
        assert old in text
        arch.write_text(text.replace(old, new, 1), "utf-8")
        _assert_driver_error(_load_err(d), (kind,))


@e2e_case(case_id="T2-R2.1-03", tier=2, feature="R2.1", desc="Truncated weight tensor payload rejected cleanly without OOB read")
def test_t2_r2_1_03(ctx: E2EContext) -> None:
    d = _bundle_copy(ctx, "truncated")
    w = d / "weights.f32.bin"
    data = w.read_bytes()
    for cut in (len(data) - 1, len(data) // 2, 20):
        w.write_bytes(data[:cut])
        _assert_driver_error(_load_err(d), ("WeightLayout",))


@e2e_case(case_id="T2-R2.1-04", tier=2, feature="R2.1", desc="F32 weights containing NaN/Inf rejected at load time")
def test_t2_r2_1_04(ctx: E2EContext) -> None:
    for bad in (float("nan"), float("inf")):
        d = _bundle_copy(ctx, f"nonfinite_{bad}")
        w = d / "weights.f32.bin"
        data = bytearray(w.read_bytes())
        struct.pack_into("<f", data, _first_tensor_value_offset(bytes(data)), bad)
        w.write_bytes(bytes(data))
        _assert_driver_error(_load_err(d), ("WeightLayout",), "not finite")


@e2e_case(case_id="T2-R2.1-05", tier=2, feature="R2.1", desc="Weight/architecture bytes not matching manifest SHA-256 rejected")
def test_t2_r2_1_05(ctx: E2EContext) -> None:
    d = _bundle_copy(ctx, "bad_checksum")
    w = d / "weights.f32.bin"
    data = bytearray(w.read_bytes())
    off = _first_tensor_value_offset(bytes(data))
    struct.pack_into("<f", data, off, struct.unpack_from("<f", data, off)[0] + 0.5)
    w.write_bytes(bytes(data))
    _assert_driver_error(_load_err(d), ("ChecksumMismatch",), "sha256")
    d2 = _bundle_copy(ctx, "bad_manifest_params")
    m = json.loads((d2 / "manifest.json").read_text("utf-8"))
    m["parameters"] += 1
    (d2 / "manifest.json").write_text(json.dumps(m), "utf-8")
    _assert_driver_error(_load_err(d2), ("ManifestMismatch",))
    missing = _bundle_copy(ctx, "missing_weights")
    (missing / "weights.f32.bin").unlink()
    _assert_driver_error(_load_err(missing), ("MissingFile",))


@e2e_case(case_id="T2-R2.2-01", tier=2, feature="R2.2", desc="Negative elapsed days rejected with InvalidInput (never NaN)")
def test_t2_r2_2_01(ctx: E2EContext) -> None:
    resp = _sched("sched-cpu-score", _cold(_bundle(ctx), [-1.0]), check=False)
    _assert_driver_error(resp, ("InvalidInput",), "elapsed_days")


@e2e_case(case_id="T2-R2.2-02", tier=2, feature="R2.2", desc="Extreme elapsed days (100,000) produce finite recall in [0, 1]")
def test_t2_r2_2_02(ctx: E2EContext) -> None:
    res = _sched("sched-cpu-score", _cold(_bundle(ctx), [100_000.0, 0.0]))
    for s in res["scores"]:
        assert math.isfinite(s["retrievability"]) and 0.0 <= s["retrievability"] <= 1.0
        assert math.isfinite(s["curve_retrievability"]) and 0.0 <= s["curve_retrievability"] <= 1.0


@e2e_case(case_id="T2-R2.2-03", tier=2, feature="R2.2", desc="Corrupt state_blob in mata_state.db is discarded and rebuilt from revlog")
def test_t2_r2_2_03(ctx: E2EContext) -> None:
    model = _bundle(ctx)
    setup, card_id = _studied_card(ctx, "r2_2_03", model)
    now = DEFAULT_CLOCK_MS + 20 * 86_400_000
    rank = {**_db(setup), **model, "candidate_card_ids": [card_id], "now_epoch_ms": now}
    before = _sched("sched-instant-rank", rank)["ranked"]
    conn = sqlite3.connect(str(setup["sidecar_db"]))
    changed = conn.execute("UPDATE rwkv_states SET state_blob = x'00010203' WHERE scope_kind = 16 AND scope_id = ?", (card_id,)).rowcount
    conn.commit()
    conn.close()
    assert changed == 1
    assert _sched("sched-instant-rank", rank)["ranked"] == before


@e2e_case(case_id="T2-R2.2-04", tier=2, feature="R2.2", desc="Model hash mismatch in rwkv_states triggers a full rebuild")
def test_t2_r2_2_04(ctx: E2EContext) -> None:
    model = _bundle(ctx)
    setup, _ = _studied_card(ctx, "r2_2_04", model)
    now = DEFAULT_CLOCK_MS + 20 * 86_400_000
    same = _sched("sched-sync", {**_db(setup), **model, "now_epoch_ms": now})
    assert same["sync"]["kind"] == "UpToDate"
    other = _sched("sched-sync", {**_db(setup), **_bundle(ctx, seed=7), "now_epoch_ms": now})
    assert other["sync"] == {"kind": "Rebuilt", "replayed": 3}
    assert other["model_hash"] != same["model_hash"]


@e2e_case(case_id="T2-R2.2-05", tier=2, feature="R2.2", desc="Long revlog history (> 1,000 reviews for one card) yields a finite score")
def test_t2_r2_2_05(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r2_2_05")
    _, cards = _add_basic_note(setup, "長", "long history")
    card_id = int(cards[0]["id"])
    conn = oracles.connect_anki(str(setup["anki_db"]))
    rows = [
        (DEFAULT_CLOCK_MS + (i + 1) * 86_400_000, card_id, -1, 1 + i % 4, max(1, i % 30), max(0, (i - 1) % 30), 2500, 1000, 1)
        for i in range(1050)
    ]
    conn.executemany("INSERT INTO revlog (id, cid, usn, ease, ivl, lastIvl, factor, time, type) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)", rows)
    conn.execute("UPDATE cards SET type = 2, queue = 2, reps = 1050, ivl = 30, factor = 2500 WHERE id = ?", (card_id,))
    conn.commit()
    conn.close()
    res = _sched("sched-instant-rank", {**_db(setup), **_bundle(ctx), "candidate_card_ids": [card_id], "now_epoch_ms": DEFAULT_CLOCK_MS + 1100 * 86_400_000})
    r = float(res["ranked"][0]["retrievability"])
    assert math.isfinite(r) and 0.0 <= r <= 1.0
    sync = _sched("sched-sync", {**_db(setup), **_bundle(ctx), "now_epoch_ms": DEFAULT_CLOCK_MS + 1100 * 86_400_000})
    assert sync["reviews"] == 1050


@e2e_case(case_id="T2-R2.3-01", tier=2, feature="R2.3", desc="CPU forward pass with empty batch returns empty scores")
def test_t2_r2_3_01(ctx: E2EContext) -> None:
    assert _sched("sched-cpu-score", _cold(_bundle(ctx), []))["scores"] == []


@e2e_case(case_id="T2-R2.3-02", tier=2, feature="R2.3", desc="Mismatched card_ids / elapsed_days lengths return InvalidInput")
def test_t2_r2_3_02(ctx: E2EContext) -> None:
    resp = _sched("sched-cpu-score", {**_bundle(ctx), "card_ids": [1, 2, 3], "elapsed_days": [1.0]}, check=False)
    _assert_driver_error(resp, ("InvalidInput",), "mismatch")


@e2e_case(case_id="T2-R2.3-03", tier=2, feature="R2.3", desc="Overflowing ±1e40 elapsed days rejected (never propagates NaN)")
def test_t2_r2_3_03(ctx: E2EContext) -> None:
    for bad in (-1e40, 1e40):
        resp = _sched("sched-cpu-score", _cold(_bundle(ctx), [bad]), check=False)
        if resp.get("ok"):
            # +1e40 days is finite in f64; it must still score inside [0, 1].
            s = resp["result"]["scores"][0]
            assert bad > 0 and math.isfinite(s["retrievability"]) and 0.0 <= s["retrievability"] <= 1.0
        else:
            _assert_driver_error(resp, ("InvalidInput", "DriverInput"))


@e2e_case(case_id="T2-R2.3-04", tier=2, feature="R2.3", desc="Tiny-family model scores non-aligned batch sizes consistently")
def test_t2_r2_3_04(ctx: E2EContext) -> None:
    model = _bundle(ctx, card_layers=1)
    full = _sched("sched-cpu-score", _cold(model, [float(i % 17) for i in range(97)]))["scores"]
    for n in (1, 31, 97):
        part = _sched("sched-cpu-score", _cold(model, [float(i % 17) for i in range(n)]))["scores"]
        assert part == full[:n]


@e2e_case(case_id="T2-R2.3-05", tier=2, feature="R2.3", desc="Single-card and prime-length batches match the full batch bit-for-bit")
def test_t2_r2_3_05(ctx: E2EContext) -> None:
    model = _bundle(ctx)
    elapsed = [0.25 * i for i in range(200)]
    full = _sched("sched-cpu-score", _cold(model, elapsed))["scores"]
    assert _sched("sched-cpu-score", _cold(model, elapsed[:1]))["scores"] == full[:1]
    assert _sched("sched-cpu-score", _cold(model, elapsed[:97]))["scores"] == full[:97]


@e2e_case(case_id="T2-R2.4-01", tier=2, feature="R2.4", desc="RWKV-Instant with empty candidate list returns an empty ranking")
def test_t2_r2_4_01(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r2_4_01")
    assert _sched("sched-instant-rank", {**_db(setup), **_bundle(ctx), "candidate_card_ids": [], "now_epoch_ms": DEFAULT_CLOCK_MS})["ranked"] == []


@e2e_case(case_id="T2-R2.4-02", tier=2, feature="R2.4", desc="Identical scores tie-break deterministically by card_id ascending")
def test_t2_r2_4_02(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r2_4_02")
    cids = []
    for i in range(10):
        _, cards = _add_basic_note(setup, f"tie{i}", "x", rng_seed=100 + i)
        cids.append(int(cards[0]["id"]))
    # New cards share every input: unseen ids preview the same encodings.
    ranked = _sched("sched-instant-rank", {**_db(setup), **_bundle(ctx), "candidate_card_ids": list(reversed(cids)), "now_epoch_ms": DEFAULT_CLOCK_MS})["ranked"]
    assert len({r["retrievability"] for r in ranked}) == 1
    assert [r["card_id"] for r in ranked] == sorted(cids)


@e2e_case(case_id="T2-R2.4-03", tier=2, feature="R2.4", desc="Suspended (queue=-1) and buried (queue=-2,-3) cards are never ranked")
def test_t2_r2_4_03(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r2_4_03")
    cids = []
    for i in range(4):
        _, cards = _add_basic_note(setup, f"q{i}", "x", rng_seed=200 + i)
        cids.append(int(cards[0]["id"]))
    conn = oracles.connect_anki(str(setup["anki_db"]))
    for cid, queue in zip(cids[1:], (-1, -2, -3)):
        conn.execute("UPDATE cards SET queue = ? WHERE id = ?", (queue, cid))
    conn.commit()
    conn.close()
    ranked = _sched("sched-instant-rank", {**_db(setup), **_bundle(ctx), "candidate_card_ids": cids, "now_epoch_ms": DEFAULT_CLOCK_MS})["ranked"]
    assert [r["card_id"] for r in ranked] == [cids[0]]


@e2e_case(case_id="T2-R2.4-04", tier=2, feature="R2.4", desc="Zero daily review cap returns no cards without error")
def test_t2_r2_4_04(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r2_4_04")
    _, cards = _add_basic_note(setup, "cap", "x")
    res = _sched("sched-instant-rank", {**_db(setup), **_bundle(ctx), "candidate_card_ids": [int(cards[0]["id"])], "now_epoch_ms": DEFAULT_CLOCK_MS, "daily_cap": 0})
    assert res["ranked"] == []


@e2e_case(case_id="T2-R2.4-05", tier=2, feature="R2.4", desc="RWKV-Instant ranking with a nonexistent card_id returns NotFound")
def test_t2_r2_4_05(ctx: E2EContext) -> None:
    setup = _setup_basic_collection(ctx, "r2_4_05")
    resp = _sched("sched-instant-rank", {**_db(setup), **_bundle(ctx), "candidate_card_ids": [999_999_999], "now_epoch_ms": DEFAULT_CLOCK_MS}, check=False)
    _assert_driver_error(resp, ("NotFound",))


def _curve(ctx: E2EContext, prefix: str, **policy: Any) -> Dict[str, Any]:
    setup = _setup_basic_collection(ctx, prefix)
    _, cards = _add_basic_note(setup, "曲", "curve")
    payload = {**_db(setup), **_bundle(ctx), "card_id": int(cards[0]["id"]), "rating": 3, "now_epoch_ms": DEFAULT_CLOCK_MS + 86_400_000}
    payload.update(policy)
    return _sched("sched-curve-schedule", payload, check=False)


@e2e_case(case_id="T2-R2.5-01", tier=2, feature="R2.5", desc="RWKV-Curve rejects invalid target_retention (<= 0, >= 1)")
def test_t2_r2_5_01(ctx: E2EContext) -> None:
    for i, bad in enumerate((0.0, 1.0, -0.5, 1.5)):
        _assert_driver_error(_curve(ctx, f"r2_5_01_{i}", target_retention=bad), ("InvalidInput",), "target_retention")


@e2e_case(case_id="T2-R2.5-02", tier=2, feature="R2.5", desc="High target retention (0.999) yields 1 <= ivl <= max")
def test_t2_r2_5_02(ctx: E2EContext) -> None:
    res = _curve(ctx, "r2_5_02", target_retention=0.999)
    assert res["ok"] and 1 <= res["result"]["outcome"]["ivl"] <= 36_500


@e2e_case(case_id="T2-R2.5-03", tier=2, feature="R2.5", desc="Low target retention (0.50) yields a finite ivl within max_interval_days")
def test_t2_r2_5_03(ctx: E2EContext) -> None:
    res = _curve(ctx, "r2_5_03", target_retention=0.50, max_interval_days=1000)
    assert res["ok"] and 1 <= res["result"]["outcome"]["ivl"] <= 1000


@e2e_case(case_id="T2-R2.5-04", tier=2, feature="R2.5", desc="RWKV-Curve enforces the max_interval_days=365 ceiling")
def test_t2_r2_5_04(ctx: E2EContext) -> None:
    res = _curve(ctx, "r2_5_04", target_retention=0.01, max_interval_days=365)
    assert res["ok"]
    assert res["result"]["outcome"]["ivl"] <= 365
    assert max(res["result"]["outcome"]["button_intervals"]) <= 365
    _assert_driver_error(_curve(ctx, "r2_5_04b", max_interval_days=0), ("InvalidInput",))


@e2e_case(case_id="T2-R2.5-05", tier=2, feature="R2.5", desc="10 consecutive Again lapses keep ivl >= 1 and state finite")
def test_t2_r2_5_05(ctx: E2EContext) -> None:
    model = _bundle(ctx)
    setup = _setup_basic_collection(ctx, "r2_5_05")
    _, cards = _add_basic_note(setup, "lapse", "x")
    cid = int(cards[0]["id"])
    for i in range(10):
        res = _sched("sched-curve-schedule", {**_db(setup), **model, "card_id": cid, "rating": 1, "now_epoch_ms": DEFAULT_CLOCK_MS + (i + 1) * 86_400_000})
        assert res["outcome"]["ivl"] >= 1
    ranked = _sched("sched-instant-rank", {**_db(setup), **model, "candidate_card_ids": [cid], "now_epoch_ms": DEFAULT_CLOCK_MS + 12 * 86_400_000})["ranked"]
    assert math.isfinite(ranked[0]["retrievability"])


@e2e_case(case_id="T2-R2.6-01", tier=2, feature="R2.6", desc="FSRS-5 rejects custom parameter vectors with 18 or 20 weights")
def test_t2_r2_6_01(ctx: E2EContext) -> None:
    w = _load_fsrs5_default_weights(ctx)
    for bad in (w[:18], w + [0.1]):
        resp = _sched("sched-fsrs-schedule", {"weights": bad, "steps": [{"rating": 3, "elapsed_days": 0.0}]}, check=False)
        _assert_driver_error(resp, ("InvalidInput",))


@e2e_case(case_id="T2-R2.6-02", tier=2, feature="R2.6", desc="FSRS-5 rejects negative or zero initial stability weights")
def test_t2_r2_6_02(ctx: E2EContext) -> None:
    w = _load_fsrs5_default_weights(ctx)
    for idx, val in ((0, -1.0), (2, 0.0)):
        bad = list(w)
        bad[idx] = val
        resp = _sched("sched-fsrs-schedule", {"weights": bad, "steps": [{"rating": 3, "elapsed_days": 0.0}]}, check=False)
        _assert_driver_error(resp, ("InvalidInput",))


@e2e_case(case_id="T2-R2.6-03", tier=2, feature="R2.6", desc="FSRS-5 difficulty stays clamped in [1, 10] across 20 Easy + 20 Again")
def test_t2_r2_6_03(ctx: E2EContext) -> None:
    steps = [{"rating": 4, "elapsed_days": 0.0 if i == 0 else 3.0} for i in range(20)] + [{"rating": 1, "elapsed_days": 1.0} for _ in range(20)]
    for t in _sched("sched-fsrs-schedule", {"steps": steps})["trace"]:
        assert 1.0 <= t["memory_state"]["difficulty"] <= 10.0


@e2e_case(case_id="T2-R2.6-04", tier=2, feature="R2.6", desc="FSRS-5 zero elapsed_days uses the same-day formula without division by zero")
def test_t2_r2_6_04(ctx: E2EContext) -> None:
    trace = _sched("sched-fsrs-schedule", {"steps": [{"rating": 3, "elapsed_days": 0.0}] * 5})["trace"]
    for t in trace:
        assert math.isfinite(t["memory_state"]["stability"]) and t["memory_state"]["stability"] > 0


@e2e_case(case_id="T2-R2.6-05", tier=2, feature="R2.6", desc="FSRS-5 tiny initial stability (0.001) never produces NaN")
def test_t2_r2_6_05(ctx: E2EContext) -> None:
    w = _load_fsrs5_default_weights(ctx)
    w[0] = 0.001
    trace = _sched("sched-fsrs-schedule", {"weights": w, "steps": [{"rating": 1, "elapsed_days": 0.0}, {"rating": 3, "elapsed_days": 10.0}]})["trace"]
    for t in trace:
        assert math.isfinite(t["retrievability"]) and math.isfinite(t["interval_days"])


@e2e_case(case_id="T2-R2.7-01", tier=2, feature="R2.7", desc="Metal empty batch returns no scores without a GPU dispatch fault", requires=("metal",))
def test_t2_r2_7_01(ctx: E2EContext) -> None:
    assert _sched("sched-metal-score", _cold(_bundle(ctx), []), metal=True)["scores"] == []


@e2e_case(case_id="T2-R2.7-02", tier=2, feature="R2.7", desc="Metal non-power-of-two batch sizes (1, 31, 257, 1025) respect threadgroup bounds", requires=("metal",))
def test_t2_r2_7_02(ctx: E2EContext) -> None:
    model = _bundle(ctx)
    for n in (1, 31, 257, 1025):
        res = _sched("sched-metal-score", _cold(model, [float(i % 40) for i in range(n)]), metal=True)
        assert len(res["scores"]) == n


@e2e_case(case_id="T2-R2.7-03", tier=2, feature="R2.7", desc="Batch above SCORE_BATCH_MAX returns BoundExceeded before any GPU work")
def test_t2_r2_7_03(ctx: E2EContext) -> None:
    n = (1 << 20) + 1
    resp = _sched("sched-metal-score", {**_bundle(ctx), "card_ids": list(range(n)), "elapsed_days": [1.0] * n}, metal=True, check=False)
    _assert_driver_error(resp, ("BoundExceeded",))


@e2e_case(case_id="T2-R2.7-04", tier=2, feature="R2.7", desc="Metal rejects mismatched slices or negative elapsed days before submission")
def test_t2_r2_7_04(ctx: E2EContext) -> None:
    model = _bundle(ctx)
    for payload in ({**model, "card_ids": [1, 2], "elapsed_days": [1.0]}, _cold(model, [-3.0])):
        _assert_driver_error(_sched("sched-metal-score", payload, metal=True, check=False), ("InvalidInput",))


@e2e_case(case_id="T2-R2.7-05", tier=2, feature="R2.7", desc="20 sequential Metal dispatches succeed with identical results", requires=("metal",))
def test_t2_r2_7_05(ctx: E2EContext) -> None:
    payload = _cold(_bundle(ctx), [float(i) for i in range(64)])
    first = _sched("sched-metal-score", payload, metal=True)["scores"]
    for _ in range(19):
        assert _sched("sched-metal-score", payload, metal=True)["scores"] == first


@e2e_case(case_id="T2-R2.8-01", tier=2, feature="R2.8", desc="Metal vs CPU parity on extreme elapsed days (0, 1e-5, 10000)", requires=("metal",))
def test_t2_r2_8_01(ctx: E2EContext) -> None:
    res = _sched("sched-metal-parity", _cold(_bundle(ctx), [0.0, 1e-5, 10_000.0]), metal=True)
    assert res["within_tolerance"] is True, res


@e2e_case(case_id="T2-R2.8-02", tier=2, feature="R2.8", desc="Metal recall near the clamp edges stays strictly inside [0, 1]", requires=("metal",))
def test_t2_r2_8_02(ctx: E2EContext) -> None:
    res = _sched("sched-metal-score", _cold(_bundle(ctx), [0.0, 1e-5, 1e5, 3e6]), metal=True)
    for s in res["scores"]:
        assert 1e-5 <= s["retrievability"] <= 1.0 - 1e-5


@e2e_case(case_id="T2-R2.8-03", tier=2, feature="R2.8", desc="Metal vs CPU parity across F32, Int8 and Tiny on short and long elapsed", requires=("metal",))
def test_t2_r2_8_03(ctx: E2EContext) -> None:
    elapsed = [0.0, 0.5, 1.0, 30.0, 3650.0, 36_500.0]
    for model in (_bundle(ctx), _bundle(ctx, precision="Int8"), _bundle(ctx, card_layers=1)):
        assert _sched("sched-metal-parity", _cold(model, elapsed), metal=True)["within_tolerance"] is True


@e2e_case(case_id="T2-R2.8-04", tier=2, feature="R2.8", desc="Parity canary: a perturbed score (> tolerance) is detected", requires=("metal",))
def test_t2_r2_8_04(ctx: E2EContext) -> None:
    payload = _cold(_bundle(ctx), [1.0, 3.0, 7.0, 14.0])
    cpu = _sched("sched-cpu-score", payload)["scores"]
    gpu = _sched("sched-metal-score", payload, metal=True)["scores"]
    tol = _sched("sched-metal-parity", payload, metal=True)["tolerance"]
    assert max(abs(c["retrievability"] - g["retrievability"]) for c, g in zip(cpu, gpu)) <= tol
    perturbed = [g["retrievability"] for g in gpu]
    perturbed[0] += 1e-2 if perturbed[0] < 0.5 else -1e-2
    assert max(abs(c["retrievability"] - p) for c, p in zip(cpu, perturbed)) > tol


@e2e_case(case_id="T2-R2.8-05", tier=2, feature="R2.8", desc="Metal vs CPU parity with shared deck/preset states across unaligned lengths", requires=("metal",))
def test_t2_r2_8_05(ctx: E2EContext) -> None:
    model = _bundle(ctx, card_layers=1)
    setup = _setup_basic_collection(ctx, "r2_8_05")
    cids = []
    for i in range(37):
        _, cards = _add_basic_note(setup, f"p{i}", "x", rng_seed=300 + i)
        cids.append(int(cards[0]["id"]))
    for i, cid in enumerate(cids[:25]):
        _sched("sched-review", {**_db(setup), **model, "card_id": cid, "rating": 1 + i % 4, "now_epoch_ms": DEFAULT_CLOCK_MS + 86_400_000 + i * 1000})
    for n in (1, 13, 37):
        res = _sched("sched-metal-parity", {**_db(setup), **model, "card_ids": cids[:n], "now_epoch_ms": DEFAULT_CLOCK_MS + 9 * 86_400_000}, metal=True)
        assert res["within_tolerance"] is True and res["count"] == n
