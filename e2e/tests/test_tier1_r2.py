"""Tier 1 E2E tests for R2.1-R2.8 (RWKV-Instant, Curve, FSRS-5 & Metal GPU, 40 tests)."""

from __future__ import annotations

import hashlib
import json
import math
from pathlib import Path
import random
import sqlite3
import struct
import zlib
from typing import Any, Dict, List, Tuple

from e2e.lib import driver_client, oracles
from e2e.lib.runner import E2EContext, e2e_case

CORE_FEATURES = ("core-api",)
SCHED_FEATURES = ("scheduler-api",)
METAL_FEATURES = ("scheduler-api", "metal-api")
DEFAULT_CLOCK_MS = 1_700_000_000_000


def _load_rwkv_spec(ctx: E2EContext) -> Dict[str, Any]:
    return json.loads((ctx.e2e_root / "fixtures" / "rwkv" / "rwkv_spec_vectors.json").read_text("utf-8"))


def _load_fsrs_vectors(ctx: E2EContext) -> Dict[str, Any]:
    return json.loads((ctx.e2e_root / "fixtures" / "rwkv" / "fsrs5_vectors.json").read_text("utf-8"))


def _build_synthetic_rwkv_package(
    fmt: str,
    *,
    d_model: int = 32,
    n_layer: int = 2,
    t24_rank: int = 2,
    seed: int = 2026,
) -> bytes:
    """Builds a deterministic synthetic JSchoreels/anki-rwkv binary weight package."""
    fmt_tag = {"F32": 0, "Int8": 1, "T24": 2}[fmt]
    rng = random.Random(seed)
    tensor_count = n_layer * 4 + 2
    tensor_buf = bytearray()

    for idx in range(tensor_count):
        rows = d_model
        cols = d_model if idx < n_layer * 4 else 2
        if fmt == "F32":
            vals = [rng.uniform(-0.25, 0.25) for _ in range(rows * cols)]
            tensor_buf.extend(struct.pack("<II", rows, cols))
            tensor_buf.extend(struct.pack(f"<{len(vals)}f", *vals))
        elif fmt == "Int8":
            scale = 0.01 + (idx % 5) * 0.002
            zp = 0
            qvals = [rng.randint(-120, 120) for _ in range(rows * cols)]
            tensor_buf.extend(struct.pack("<IIfi", rows, cols, scale, zp))
            tensor_buf.extend(struct.pack(f"<{len(qvals)}b", *qvals))
        else:
            rank = max(1, min(t24_rank, min(rows, cols)))
            a_vals = [rng.uniform(-0.2, 0.2) for _ in range(rows * rank)]
            b_vals = [rng.uniform(-0.2, 0.2) for _ in range(rank * cols)]
            tensor_buf.extend(struct.pack("<III", rows, cols, rank))
            tensor_buf.extend(struct.pack(f"<{len(a_vals)}f", *a_vals))
            tensor_buf.extend(struct.pack(f"<{len(b_vals)}f", *b_vals))

    header = struct.pack("<8sIIII", b"ANKIRWKV", 1, fmt_tag, d_model, n_layer)
    meta = struct.pack("<II", t24_rank, tensor_count)
    body = header + meta + bytes(tensor_buf)
    crc = zlib.crc32(body) & 0xFFFFFFFF
    return body + struct.pack("<I", crc)


def _write_weights(ctx: E2EContext, fmt: str, *, name: str = "weights", d_model: int = 32, n_layer: int = 2, t24_rank: int = 2, seed: int = 2026) -> Path:
    path = ctx.temp_path(f"{name}_{fmt.lower()}.bin")
    path.write_bytes(_build_synthetic_rwkv_package(fmt, d_model=d_model, n_layer=n_layer, t24_rank=t24_rank, seed=seed))
    return path


def _call_core(subcommand: str, payload: Dict[str, Any]) -> Dict[str, Any]:
    return driver_client.call_json(subcommand, payload, features=CORE_FEATURES, check=True)["result"]


def _call_sched(subcommand: str, payload: Dict[str, Any], *, metal: bool = False) -> Dict[str, Any]:
    feats = METAL_FEATURES if metal else SCHED_FEATURES
    return driver_client.call_json(subcommand, payload, features=feats, check=True)["result"]


def _seed_collection_with_cards(
    ctx: E2EContext,
    num_cards: int,
    *,
    with_revlog: bool = True,
    deck_name: str = "Japanese::RWKV",
) -> Tuple[Path, Path, List[int]]:
    anki_db = ctx.temp_path("collection.anki2")
    sidecar_db = ctx.temp_path("mata_state.db")
    _call_core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "clock_ms": DEFAULT_CLOCK_MS})
    deck = _call_core("core-crud-note", {"op": "create_deck", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "name": deck_name, "clock_ms": DEFAULT_CLOCK_MS})
    nt = _call_core(
        "core-crud-note",
        {
            "op": "create_notetype",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "name": "Basic",
            "fields": ["Front", "Back"],
            "templates": [{"name": "Card 1", "qfmt": "{{Front}}", "afmt": "{{Back}}"}],
            "clock_ms": DEFAULT_CLOCK_MS,
        },
    )
    card_ids: List[int] = []
    for i in range(num_cards):
        added = _call_core(
            "core-crud-note",
            {
                "op": "add_note",
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                "deck_id": deck["id"],
                "notetype_id": nt["id"],
                "fields": [f"word_{i}", f"def_{i}"],
                "tags": ["rwkv"],
                "allow_duplicate": True,
                "clock_ms": DEFAULT_CLOCK_MS + i * 10,
                "rng_seed": 2000 + i,
            },
        )
        cid = int(added["cards"][0]["id"])
        card_ids.append(cid)
        if with_revlog:
            _call_core(
                "core-review-undo",
                {
                    "op": "commit_review",
                    "anki_db_path": str(anki_db),
                    "sidecar_db_path": str(sidecar_db),
                    "review": {
                        "card_id": cid,
                        "now_epoch_ms": DEFAULT_CLOCK_MS + (i + 1) * 86_400_000,
                        "ease": (i % 4) + 1,
                        "rev_type": 1,
                        "time_ms": 1500 + (i * 50) % 2000,
                        "next_card_type": 2,
                        "next_queue": 2,
                        "next_due": i + 1,
                        "next_ivl": max(1, (i % 7) + 1),
                        "next_factor": 2500,
                        "next_reps": 1 + (i % 3),
                        "next_lapses": 1 if i % 4 == 0 else 0,
                        "next_left": 0,
                    },
                    "rwkv_state": None,
                    "clock_ms": DEFAULT_CLOCK_MS + (i + 1) * 86_400_000,
                },
            )
    return anki_db, sidecar_db, card_ids


# ---------------------------------------------------------------------------
# R2.1 JSchoreels/anki-rwkv weight loader
# ---------------------------------------------------------------------------


@e2e_case("T1-R2.1-01", 1, "R2.1", "Load synthetic F32 JSchoreels/anki-rwkv weight package")
def test_r2_1_load_f32_weights(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "F32")
    res = _call_sched("sched-load-weights", {"weights_path": str(w_path)})
    assert res["format"] == "F32"
    assert res["d_model"] == 32
    assert res["n_layer"] == 2


@e2e_case("T1-R2.1-02", 1, "R2.1", "Load synthetic Int8 weight package with scale/zero-point")
def test_r2_1_load_int8_weights(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "Int8")
    res = _call_sched("sched-load-weights", {"weights_path": str(w_path)})
    assert res["format"] == "Int8"
    assert res["d_model"] == 32
    assert res["n_layer"] == 2


@e2e_case("T1-R2.1-03", 1, "R2.1", "Load synthetic T24 rank-2/rank-4 compact weight package")
def test_r2_1_load_t24_weights(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "T24", t24_rank=4)
    res = _call_sched("sched-load-weights", {"weights_path": str(w_path)})
    assert res["format"] == "T24"
    assert res["d_model"] == 32


@e2e_case("T1-R2.1-04", 1, "R2.1", "Weight package metadata & model hash determinism")
def test_r2_1_weight_model_hash_determinism(ctx: E2EContext) -> None:
    raw_hex = _build_synthetic_rwkv_package("F32", seed=99).hex()
    r1 = _call_sched("sched-load-weights", {"weights_hex": raw_hex})
    r2 = _call_sched("sched-load-weights", {"weights_hex": raw_hex})
    assert r1 == r2
    assert r1["model_hash"]


@e2e_case("T1-R2.1-05", 1, "R2.1", "Load Tiny/Small/Big synthetic dimension configs")
def test_r2_1_load_tiny_small_big_configs(ctx: E2EContext) -> None:
    spec = _load_rwkv_spec(ctx)
    for cfg in spec["model_configs"]:
        w_path = _write_weights(
            ctx,
            "F32",
            name=cfg["name"],
            d_model=cfg["d_model"],
            n_layer=cfg["n_layer"],
            t24_rank=cfg["t24_rank"],
        )
        res = _call_sched("sched-load-weights", {"weights_path": str(w_path)})
        assert res["d_model"] == cfg["d_model"]
        assert res["n_layer"] == cfg["n_layer"]


# ---------------------------------------------------------------------------
# R2.2 RWKV input features & sidecar state
# ---------------------------------------------------------------------------


@e2e_case("T1-R2.2-01", 1, "R2.2", "Encode RWKV input feature vector (IL, FIL, G, SR, AT)")
def test_r2_2_encode_input_features_from_history(ctx: E2EContext) -> None:
    spec = _load_rwkv_spec(ctx)
    hist = spec["sample_review_histories"][0]
    w_path = _write_weights(ctx, "F32")
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 1, with_revlog=False)
    cid = cids[0]
    t_ms = DEFAULT_CLOCK_MS
    for idx, ev in enumerate(hist["events"]):
        t_ms += int(max(1.0, ev["il"]) * 86_400_000)
        _call_sched(
            "sched-curve-schedule",
            {
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                "weights_path": str(w_path),
                "card_id": cid,
                "rating": ev["grade"],
                "target_retention": 0.9,
                "now_epoch_ms": t_ms,
            },
        )
    ranked = _call_sched(
        "sched-instant-rank",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "weights_path": str(w_path),
            "candidate_card_ids": [cid],
            "now_epoch_ms": t_ms + 86_400_000,
        },
    )
    assert len(ranked["ranked"]) == 1
    r = ranked["ranked"][0]["retrievability"]
    assert math.isfinite(r) and 0.0 <= r <= 1.0


@e2e_case("T1-R2.2-02", 1, "R2.2", "Scope embeddings (global/deck/notetype) applied deterministically")
def test_r2_2_scope_embeddings_deterministic(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "F32")
    anki_a, sc_a, cids_a = _seed_collection_with_cards(ctx, 1, deck_name="ScopeDeckAlpha")
    anki_b, sc_b, cids_b = _seed_collection_with_cards(ctx, 1, deck_name="ScopeDeckBeta::Sub")
    # Distinct scope_ids in different collections/decks yield deterministic reproducible scores.
    r_a1 = _call_sched("sched-instant-rank", {"anki_db_path": str(anki_a), "sidecar_db_path": str(sc_a), "weights_path": str(w_path), "candidate_card_ids": cids_a, "now_epoch_ms": DEFAULT_CLOCK_MS + 5 * 86_400_000})
    r_a2 = _call_sched("sched-instant-rank", {"anki_db_path": str(anki_a), "sidecar_db_path": str(sc_a), "weights_path": str(w_path), "candidate_card_ids": cids_a, "now_epoch_ms": DEFAULT_CLOCK_MS + 5 * 86_400_000})
    r_b = _call_sched("sched-instant-rank", {"anki_db_path": str(anki_b), "sidecar_db_path": str(sc_b), "weights_path": str(w_path), "candidate_card_ids": cids_b, "now_epoch_ms": DEFAULT_CLOCK_MS + 5 * 86_400_000})
    assert r_a1["ranked"] == r_a2["ranked"]
    assert 0.0 <= r_b["ranked"][0]["retrievability"] <= 1.0


@e2e_case("T1-R2.2-03", 1, "R2.2", "Persist & resume RWKV recurrent state via SidecarStore")
def test_r2_2_persist_and_resume_sidecar_state(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "F32")
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 1, with_revlog=False)
    cid = cids[0]
    for step in range(4):
        _call_sched(
            "sched-curve-schedule",
            {
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                "weights_path": str(w_path),
                "card_id": cid,
                "rating": 3,
                "target_retention": 0.9,
                "now_epoch_ms": DEFAULT_CLOCK_MS + (step + 1) * 86_400_000,
            },
        )
    sc_state = _call_core("core-sidecar", {"op": "get_rwkv_state", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "scope_kind": 2, "scope_id": cid})
    assert sc_state["found"] is True
    assert len(sc_state["state_blob_hex"]) > 0
    r_resumed = _call_sched(
        "sched-instant-rank",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "weights_path": str(w_path),
            "candidate_card_ids": [cid],
            "now_epoch_ms": DEFAULT_CLOCK_MS + 6 * 86_400_000,
        },
    )
    assert math.isfinite(r_resumed["ranked"][0]["retrievability"])


@e2e_case("T1-R2.2-04", 1, "R2.2", "First-review (FIL initialization) cold-start state handling")
def test_r2_2_cold_start_first_review(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "F32")
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 1, with_revlog=False)
    ranked = _call_sched(
        "sched-instant-rank",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "weights_path": str(w_path),
            "candidate_card_ids": cids,
            "now_epoch_ms": DEFAULT_CLOCK_MS,
        },
    )
    r = ranked["ranked"][0]["retrievability"]
    assert math.isfinite(r) and 0.0 <= r <= 1.0


@e2e_case("T1-R2.2-05", 1, "R2.2", "Batch feature extraction for 100 cards from revlog")
def test_r2_2_batch_100_cards_revlog(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "F32")
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 100, with_revlog=True)
    ranked = _call_sched(
        "sched-instant-rank",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "weights_path": str(w_path),
            "candidate_card_ids": cids,
            "now_epoch_ms": DEFAULT_CLOCK_MS + 120 * 86_400_000,
        },
    )
    assert len(ranked["ranked"]) == 100
    assert all(0.0 <= item["retrievability"] <= 1.0 for item in ranked["ranked"])


# ---------------------------------------------------------------------------
# R2.3 Pure-Rust CPU RWKV forward pass
# ---------------------------------------------------------------------------


@e2e_case("T1-R2.3-01", 1, "R2.3", "Pure-Rust CPU forward pass with F32 weights")
def test_r2_3_cpu_forward_f32(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "F32")
    res = _call_sched(
        "sched-cpu-score",
        {
            "weights_path": str(w_path),
            "card_ids": list(range(1, 11)),
            "elapsed_days": [float(i) for i in range(1, 11)],
        },
    )
    assert res["backend"] == "cpu"
    assert len(res["scores"]) == 10
    assert all(math.isfinite(s["retrievability"]) and 0.0 <= s["retrievability"] <= 1.0 for s in res["scores"])


@e2e_case("T1-R2.3-02", 1, "R2.3", "Pure-Rust CPU forward pass with Int8 weights")
def test_r2_3_cpu_forward_int8(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "Int8")
    res = _call_sched(
        "sched-cpu-score",
        {
            "weights_path": str(w_path),
            "card_ids": list(range(1, 11)),
            "elapsed_days": [float(i) for i in range(1, 11)],
        },
    )
    assert len(res["scores"]) == 10
    assert all(0.0 <= s["retrievability"] <= 1.0 for s in res["scores"])


@e2e_case("T1-R2.3-03", 1, "R2.3", "Pure-Rust CPU forward pass with T24 weights")
def test_r2_3_cpu_forward_t24(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "T24", t24_rank=4)
    res = _call_sched(
        "sched-cpu-score",
        {
            "weights_path": str(w_path),
            "card_ids": list(range(1, 11)),
            "elapsed_days": [float(i) for i in range(1, 11)],
        },
    )
    assert len(res["scores"]) == 10
    assert all(0.0 <= s["retrievability"] <= 1.0 for s in res["scores"])


@e2e_case("T1-R2.3-04", 1, "R2.3", "CPU time-mixing + channel-mixing recurrent step monotonicity")
def test_r2_3_cpu_elapsed_monotonicity(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "F32")
    res = _call_sched(
        "sched-cpu-score",
        {
            "weights_path": str(w_path),
            "card_ids": [101, 101, 101],
            "elapsed_days": [1.0, 7.0, 30.0],
        },
    )
    r1, r7, r30 = [s["retrievability"] for s in res["scores"]]
    assert r1 >= r7 >= r30


@e2e_case("T1-R2.3-05", 1, "R2.3", "Deterministic replay across independent CPU backend instances")
def test_r2_3_cpu_deterministic_replay(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "F32", seed=555)
    payload = {"weights_path": str(w_path), "card_ids": [1, 2, 3, 4, 5], "elapsed_days": [0.5, 2.0, 5.0, 14.0, 45.0]}
    run1 = _call_sched("sched-cpu-score", payload)
    run2 = _call_sched("sched-cpu-score", payload)
    assert run1["scores"] == run2["scores"]


# ---------------------------------------------------------------------------
# R2.4 RWKV-Instant scheduler (default)
# ---------------------------------------------------------------------------


@e2e_case("T1-R2.4-01", 1, "R2.4", "RwkvInstantScheduler is SchedulingMode::default()")
def test_r2_4_instant_is_default_mode(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "F32")
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 3)
    res = _call_sched(
        "sched-instant-rank",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "weights_path": str(w_path),
            "candidate_card_ids": cids,
            "now_epoch_ms": DEFAULT_CLOCK_MS + 10 * 86_400_000,
        },
    )
    assert res["mode"] == "RwkvInstant"


@e2e_case("T1-R2.4-02", 1, "R2.4", "Lowest-R dynamic queue ranking across mixed cards")
def test_r2_4_lowest_r_dynamic_ranking(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "F32")
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 20)
    res = _call_sched(
        "sched-instant-rank",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "weights_path": str(w_path),
            "candidate_card_ids": cids,
            "now_epoch_ms": DEFAULT_CLOCK_MS + 30 * 86_400_000,
        },
    )
    ranked = res["ranked"]
    assert len(ranked) == 20
    for i in range(len(ranked) - 1):
        assert ranked[i]["retrievability"] <= ranked[i + 1]["retrievability"]


@e2e_case("T1-R2.4-03", 1, "R2.4", "Shadow FSRS cards.due/cards.ivl sync-hygiene update")
def test_r2_4_shadow_fsrs_sync_hygiene(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "F32")
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 1, with_revlog=False)
    cid = cids[0]
    _call_sched(
        "sched-instant-rank",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "weights_path": str(w_path),
            "candidate_card_ids": [cid],
            "now_epoch_ms": DEFAULT_CLOCK_MS + 86_400_000,
        },
    )
    # Shadow FSRS interval/due via FsrsScheduler + commit_review updates cards.due/cards.ivl.
    fsrs = _call_sched("sched-fsrs-schedule", {"steps": [{"rating": 3, "elapsed_days": 0.0}]})
    ivl = int(round(fsrs["trace"][0]["interval_days"]))
    _call_core(
        "core-review-undo",
        {
            "op": "commit_review",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "review": {
                "card_id": cid,
                "now_epoch_ms": DEFAULT_CLOCK_MS + 86_400_000,
                "ease": 3,
                "rev_type": 0,
                "time_ms": 1500,
                "next_card_type": 2,
                "next_queue": 2,
                "next_due": 1 + ivl,
                "next_ivl": ivl,
                "next_factor": 2500,
                "next_reps": 1,
                "next_lapses": 0,
                "next_left": 0,
            },
            "rwkv_state": None,
        },
    )
    conn = oracles.open_sqlite_readonly(anki_db)
    try:
        queue, due, db_ivl = conn.execute("SELECT queue, due, ivl FROM cards WHERE id = ?", (cid,)).fetchone()
    finally:
        conn.close()
    assert queue == 2 and db_ivl >= 1 and due >= 1


@e2e_case("T1-R2.4-04", 1, "R2.4", "RWKV-Instant daily review cap triage")
def test_r2_4_daily_cap_triage(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "F32")
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 50)
    capped = _call_sched(
        "sched-instant-rank",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "weights_path": str(w_path),
            "candidate_card_ids": cids,
            "now_epoch_ms": DEFAULT_CLOCK_MS + 60 * 86_400_000,
            "daily_cap": 10,
        },
    )
    full = _call_sched(
        "sched-instant-rank",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "weights_path": str(w_path),
            "candidate_card_ids": cids,
            "now_epoch_ms": DEFAULT_CLOCK_MS + 60 * 86_400_000,
        },
    )
    assert len(capped["ranked"]) == 10
    assert capped["ranked"] == full["ranked"][:10]


@e2e_case("T1-R2.4-05", 1, "R2.4", "Re-ranking updates dynamically as clock advances")
def test_r2_4_reranking_as_clock_advances(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "F32")
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 10)
    t1 = DEFAULT_CLOCK_MS + 15 * 86_400_000
    t2 = t1 + 3 * 86_400_000
    r1 = _call_sched("sched-instant-rank", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "weights_path": str(w_path), "candidate_card_ids": cids, "now_epoch_ms": t1})
    r2 = _call_sched("sched-instant-rank", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "weights_path": str(w_path), "candidate_card_ids": cids, "now_epoch_ms": t2})
    avg_r1 = sum(x["retrievability"] for x in r1["ranked"]) / len(r1["ranked"])
    avg_r2 = sum(x["retrievability"] for x in r2["ranked"]) / len(r2["ranked"])
    assert avg_r2 <= avg_r1


# ---------------------------------------------------------------------------
# R2.5 RWKV-Curve scheduler
# ---------------------------------------------------------------------------


@e2e_case("T1-R2.5-01", 1, "R2.5", "RwkvCurveScheduler mode & two-head curve evaluation")
def test_r2_5_curve_mode_and_evaluation(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "F32")
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 1, with_revlog=False)
    res = _call_sched(
        "sched-curve-schedule",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "weights_path": str(w_path),
            "card_id": cids[0],
            "rating": 3,
            "target_retention": 0.9,
            "now_epoch_ms": DEFAULT_CLOCK_MS + 86_400_000,
        },
    )
    assert res["mode"] == "RwkvCurve"
    assert res["outcome"]["ivl"] >= 1


@e2e_case("T1-R2.5-02", 1, "R2.5", "Target retention (0.90 vs 0.80) changes ivl monotonically")
def test_r2_5_target_retention_monotonicity(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "F32")
    a_db, a_sc, a_cids = _seed_collection_with_cards(ctx, 1, with_revlog=False)
    b_db = ctx.temp_path("collection_b.anki2")
    b_sc = ctx.temp_path("mata_state_b.db")
    b_db.write_bytes(a_db.read_bytes())
    b_sc.write_bytes(a_sc.read_bytes())

    r90 = _call_sched("sched-curve-schedule", {"anki_db_path": str(a_db), "sidecar_db_path": str(a_sc), "weights_path": str(w_path), "card_id": a_cids[0], "rating": 3, "target_retention": 0.90, "now_epoch_ms": DEFAULT_CLOCK_MS + 86_400_000})
    r80 = _call_sched("sched-curve-schedule", {"anki_db_path": str(b_db), "sidecar_db_path": str(b_sc), "weights_path": str(w_path), "card_id": a_cids[0], "rating": 3, "target_retention": 0.80, "now_epoch_ms": DEFAULT_CLOCK_MS + 86_400_000})
    assert r90["outcome"]["ivl"] <= r80["outcome"]["ivl"]


@e2e_case("T1-R2.5-03", 1, "R2.5", "cards.due and cards.ivl computed from curve target retention")
def test_r2_5_cards_due_and_ivl_updated(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "F32")
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 1, with_revlog=False)
    now_ms = DEFAULT_CLOCK_MS + 2 * 86_400_000
    res = _call_sched(
        "sched-curve-schedule",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "weights_path": str(w_path),
            "card_id": cids[0],
            "rating": 3,
            "target_retention": 0.9,
            "now_epoch_ms": now_ms,
        },
    )
    ivl = res["outcome"]["ivl"]
    assert ivl >= 1
    conn = oracles.open_sqlite_readonly(anki_db)
    try:
        crt = conn.execute("SELECT crt FROM col WHERE id = 1").fetchone()[0]
        due, db_ivl = conn.execute("SELECT due, ivl FROM cards WHERE id = ?", (cids[0],)).fetchone()
    finally:
        conn.close()
    today_day = ((now_ms // 1000) - crt) // 86_400
    assert db_ivl == ivl
    assert due == today_day + ivl


@e2e_case("T1-R2.5-04", 1, "R2.5", "Rating ordering (Again <= Hard <= Good <= Easy)")
def test_r2_5_rating_ordering(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "F32")
    base_db, base_sc, cids = _seed_collection_with_cards(ctx, 1, with_revlog=False)
    ivls = []
    for rating in (1, 2, 3, 4):
        c_db = ctx.temp_path(f"col_r{rating}.anki2")
        c_sc = ctx.temp_path(f"sc_r{rating}.db")
        c_db.write_bytes(base_db.read_bytes())
        c_sc.write_bytes(base_sc.read_bytes())
        out = _call_sched(
            "sched-curve-schedule",
            {
                "anki_db_path": str(c_db),
                "sidecar_db_path": str(c_sc),
                "weights_path": str(w_path),
                "card_id": cids[0],
                "rating": rating,
                "target_retention": 0.9,
                "now_epoch_ms": DEFAULT_CLOCK_MS + 86_400_000,
            },
        )
        ivls.append(out["outcome"]["ivl"])
    assert ivls[0] <= ivls[1] <= ivls[2] <= ivls[3]


@e2e_case("T1-R2.5-05", 1, "R2.5", "RWKV-Curve persists updated recurrent state to SidecarStore")
def test_r2_5_curve_persists_sidecar_state(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "F32")
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 1, with_revlog=False)
    _call_sched(
        "sched-curve-schedule",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "weights_path": str(w_path),
            "card_id": cids[0],
            "rating": 3,
            "target_retention": 0.9,
            "now_epoch_ms": DEFAULT_CLOCK_MS + 86_400_000,
        },
    )
    sc = oracles.assert_sidecar_isolated(anki_db, sidecar_db)
    assert sc["rwkv_states"] >= 1


# ---------------------------------------------------------------------------
# R2.6 FSRS-5 fallback scheduler
# ---------------------------------------------------------------------------


@e2e_case("T1-R2.6-01", 1, "R2.6", "FSRS-5 default 19 parameters match upstream vector")
def test_r2_6_fsrs5_default_weights(ctx: E2EContext) -> None:
    vectors = _load_fsrs_vectors(ctx)
    res = _call_sched("sched-fsrs-schedule", {"steps": []})
    actual = res["default_weights"]
    assert len(actual) == 19
    for a, b in zip(actual, vectors["default_weights"]):
        assert abs(a - b) < 1e-5


@e2e_case("T1-R2.6-02", 1, "R2.6", "FSRS-5 initial stability S0(G) & difficulty D0(G)")
def test_r2_6_fsrs5_init_s0_d0(ctx: E2EContext) -> None:
    vectors = _load_fsrs_vectors(ctx)
    tol = vectors["tolerance"]
    for rating_str, expected in vectors["init_by_rating"].items():
        res = _call_sched("sched-fsrs-schedule", {"steps": [{"rating": int(rating_str), "elapsed_days": 0.0}]})
        step = res["trace"][0]
        ms = step["memory_state"]
        assert abs(ms["stability"] - expected["stability"]) <= tol
        assert abs(ms["difficulty"] - expected["difficulty"]) <= tol
        assert abs(step["interval_days"] - expected["interval_days"]) <= tol


@e2e_case("T1-R2.6-03", 1, "R2.6", "FSRS-5 power-law forgetting curve R(t, S)")
def test_r2_6_fsrs5_forgetting_curve_identity(ctx: E2EContext) -> None:
    vectors = _load_fsrs_vectors(ctx)
    ident = vectors["forgetting_curve_identity"]
    # Step 1 with Good gives stability ~3.173; querying after elapsed == stability gives R == 0.90.
    s0 = vectors["default_weights"][2]
    res = _call_sched(
        "sched-fsrs-schedule",
        {
            "steps": [
                {"rating": 3, "elapsed_days": 0.0},
                {"rating": 3, "elapsed_days": s0},
            ]
        },
    )
    assert abs(res["trace"][1]["retrievability"] - ident["expected_retrievability"]) <= vectors["tolerance"]


@e2e_case("T1-R2.6-04", 1, "R2.6", "FSRS-5 recall (G >= 2) & lapse (G = 1) stability update")
def test_r2_6_fsrs5_recall_and_lapse_sequence(ctx: E2EContext) -> None:
    vectors = _load_fsrs_vectors(ctx)
    tol = vectors["tolerance"]
    steps_in = [{"rating": s["rating"], "elapsed_days": s["elapsed_days"]} for s in vectors["review_sequence"][:4]]
    res = _call_sched("sched-fsrs-schedule", {"steps": steps_in})
    for actual, expected in zip(res["trace"], vectors["review_sequence"][:4]):
        ms = actual["memory_state"]
        assert abs(ms["stability"] - expected["expected_stability"]) <= tol
        assert abs(ms["difficulty"] - expected["expected_difficulty"]) <= tol
        assert abs(actual["retrievability"] - expected["expected_retrievability"]) <= tol
        assert abs(actual["interval_days"] - expected["expected_interval_days"]) <= tol


@e2e_case("T1-R2.6-05", 1, "R2.6", "FSRS-5 same-day review (t = 0) equation")
def test_r2_6_fsrs5_same_day_equation(ctx: E2EContext) -> None:
    vectors = _load_fsrs_vectors(ctx)
    tol = vectors["tolerance"]
    steps_in = [{"rating": s["rating"], "elapsed_days": s["elapsed_days"]} for s in vectors["review_sequence"]]
    res = _call_sched("sched-fsrs-schedule", {"steps": steps_in})
    last_actual = res["trace"][-1]
    last_expected = vectors["review_sequence"][-1]
    assert abs(last_actual["memory_state"]["stability"] - last_expected["expected_stability"]) <= tol
    assert abs(last_actual["interval_days"] - last_expected["expected_interval_days"]) <= tol


# ---------------------------------------------------------------------------
# R2.7 Apple Metal GPU ComputeBackend
# ---------------------------------------------------------------------------


@e2e_case("T1-R2.7-01", 1, "R2.7", "Runtime .metal shader compilation (MTLDevice::makeLibraryWithSource)")
def test_r2_7_metal_runtime_shader_compilation(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "F32")
    res = _call_sched(
        "sched-metal-score",
        {"weights_path": str(w_path), "card_ids": [1, 2, 3, 4], "elapsed_days": [1.0, 2.0, 3.0, 4.0]},
        metal=True,
    )
    assert res["backend"] == "metal"
    assert len(res["scores"]) == 4


@e2e_case("T1-R2.7-02", 1, "R2.7", "MTLStorageModeShared buffer upload & batch scoring (F32)")
def test_r2_7_metal_batch_f32(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "F32")
    cids = list(range(1, 257))
    elapsed = [float((i % 30) + 1) for i in cids]
    res = _call_sched("sched-metal-score", {"weights_path": str(w_path), "card_ids": cids, "elapsed_days": elapsed}, metal=True)
    assert len(res["scores"]) == 256
    assert all(math.isfinite(s["retrievability"]) and 0.0 <= s["retrievability"] <= 1.0 for s in res["scores"])


@e2e_case("T1-R2.7-03", 1, "R2.7", "MetalBackend batch scoring with Int8 weights")
def test_r2_7_metal_batch_int8(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "Int8")
    cids = list(range(1, 257))
    elapsed = [float((i % 20) + 1) for i in cids]
    res = _call_sched("sched-metal-score", {"weights_path": str(w_path), "card_ids": cids, "elapsed_days": elapsed}, metal=True)
    assert len(res["scores"]) == 256
    assert all(math.isfinite(s["retrievability"]) and 0.0 <= s["retrievability"] <= 1.0 for s in res["scores"])


@e2e_case("T1-R2.7-04", 1, "R2.7", "MetalBackend batch scoring with T24 weights")
def test_r2_7_metal_batch_t24(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "T24", t24_rank=4)
    cids = list(range(1, 257))
    elapsed = [float((i % 15) + 1) for i in cids]
    res = _call_sched("sched-metal-score", {"weights_path": str(w_path), "card_ids": cids, "elapsed_days": elapsed}, metal=True)
    assert len(res["scores"]) == 256
    assert all(math.isfinite(s["retrievability"]) and 0.0 <= s["retrievability"] <= 1.0 for s in res["scores"])


@e2e_case("T1-R2.7-05", 1, "R2.7", "Large 10,000-card RWKV-Instant GPU scoring batch")
def test_r2_7_metal_10k_batch(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "F32")
    cids = list(range(1, 10_001))
    elapsed = [float((i % 60) + 1) * 0.5 for i in cids]
    res = _call_sched("sched-metal-score", {"weights_path": str(w_path), "card_ids": cids, "elapsed_days": elapsed}, metal=True)
    assert len(res["scores"]) == 10_000
    assert all(math.isfinite(s["retrievability"]) and 0.0 <= s["retrievability"] <= 1.0 for s in res["scores"])


# ---------------------------------------------------------------------------
# R2.8 Metal vs CPU numerical parity tests
# ---------------------------------------------------------------------------


@e2e_case("T1-R2.8-01", 1, "R2.8", "Metal vs CPU parity - RWKV-Instant + F32 (1,000 cards)")
def test_r2_8_parity_instant_f32(ctx: E2EContext) -> None:
    tol = _load_rwkv_spec(ctx)["tolerances"]["F32"]
    w_path = _write_weights(ctx, "F32")
    cids = list(range(1, 1001))
    elapsed = [float((i % 50) + 1) for i in cids]
    res = _call_sched("sched-metal-parity", {"weights_path": str(w_path), "card_ids": cids, "elapsed_days": elapsed, "mode": "instant"}, metal=True)
    assert res["max_abs_diff"] <= tol


@e2e_case("T1-R2.8-02", 1, "R2.8", "Metal vs CPU parity - RWKV-Instant + Int8 (1,000 cards)")
def test_r2_8_parity_instant_int8(ctx: E2EContext) -> None:
    tol = _load_rwkv_spec(ctx)["tolerances"]["Int8"]
    w_path = _write_weights(ctx, "Int8")
    cids = list(range(1, 1001))
    elapsed = [float((i % 50) + 1) for i in cids]
    res = _call_sched("sched-metal-parity", {"weights_path": str(w_path), "card_ids": cids, "elapsed_days": elapsed, "mode": "instant"}, metal=True)
    assert res["max_abs_diff"] <= tol


@e2e_case("T1-R2.8-03", 1, "R2.8", "Metal vs CPU parity - RWKV-Instant + T24 (1,000 cards)")
def test_r2_8_parity_instant_t24(ctx: E2EContext) -> None:
    tol = _load_rwkv_spec(ctx)["tolerances"]["T24"]
    w_path = _write_weights(ctx, "T24", t24_rank=4)
    cids = list(range(1, 1001))
    elapsed = [float((i % 50) + 1) for i in cids]
    res = _call_sched("sched-metal-parity", {"weights_path": str(w_path), "card_ids": cids, "elapsed_days": elapsed, "mode": "instant"}, metal=True)
    assert res["max_abs_diff"] <= tol


@e2e_case("T1-R2.8-04", 1, "R2.8", "Metal vs CPU parity - RWKV-Curve across F32/Int8/T24")
def test_r2_8_parity_curve_all_formats(ctx: E2EContext) -> None:
    tols = _load_rwkv_spec(ctx)["tolerances"]
    cids = list(range(1, 257))
    elapsed = [float((i % 30) + 1) for i in cids]
    for fmt in ("F32", "Int8", "T24"):
        w_path = _write_weights(ctx, fmt, name=f"curve_{fmt}", t24_rank=4)
        res = _call_sched("sched-metal-parity", {"weights_path": str(w_path), "card_ids": cids, "elapsed_days": elapsed, "mode": "curve"}, metal=True)
        assert res["max_abs_diff"] <= tols[fmt]


@e2e_case("T1-R2.8-05", 1, "R2.8", "MetalBackend determinism across repeated dispatches")
def test_r2_8_metal_determinism_repeated(ctx: E2EContext) -> None:
    w_path = _write_weights(ctx, "F32")
    payload = {"weights_path": str(w_path), "card_ids": list(range(1, 1001)), "elapsed_days": [float((i % 40) + 1) for i in range(1, 1001)]}
    first = _call_sched("sched-metal-score", payload, metal=True)["scores"]
    for _ in range(4):
        nxt = _call_sched("sched-metal-score", payload, metal=True)["scores"]
        assert nxt == first
