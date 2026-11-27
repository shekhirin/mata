"""Tier 1 E2E tests for R2.1-R2.8 (RWKV-Instant, Curve, FSRS-5 & Metal GPU, 40 tests)."""

from __future__ import annotations

import hashlib
import json
import math
import os
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

from e2e.lib import driver_client, oracles
from e2e.lib.runner import E2EContext, e2e_case

CORE_FEATURES = ("core-api",)
SCHED_FEATURES = ("scheduler-api",)
METAL_FEATURES = ("scheduler-api", "metal-api")
DEFAULT_CLOCK_MS = 1_700_000_000_000


def _load_fsrs_vectors(ctx: E2EContext) -> Dict[str, Any]:
    return json.loads((ctx.e2e_root / "fixtures" / "rwkv" / "fsrs5_vectors.json").read_text("utf-8"))


def _bundle(ctx: E2EContext, *, seed: int = 2026, card_layers: int = 2, precision: str = "F32") -> Dict[str, Any]:
    """Synthetic (random-weight) anki-rwkv export bundle written by the driver."""
    out_dir = ctx.make_subdir(f"bundle_s{seed}_c{card_layers}")
    if not (out_dir / "manifest.json").is_file():
        _call_sched("sched-synth-bundle", {"dir": str(out_dir), "seed": seed, "card_layers": card_layers})
    return {"bundle_dir": str(out_dir), "precision": precision}


def _reference_model(name: str, precision: str = "F32") -> Optional[Dict[str, Any]]:
    """A real release bundle from an anki-rwkv checkout (MATA_RWKV_REFERENCE_DIR, else
    ~/projects/oss/anki-rwkv); None when unavailable so the case can skip."""
    root = os.environ.get("MATA_RWKV_REFERENCE_DIR") or os.path.expanduser("~/projects/oss/anki-rwkv")
    d = Path(root) / "qt" / "aqt" / "rwkv_inference" / name
    if not (d / "manifest.json").is_file():
        print(f"SKIP: reference model {name} not found (set MATA_RWKV_REFERENCE_DIR)")
        return None
    return {"bundle_dir": str(d), "precision": precision}


def _call_sched_err(subcommand: str, payload: Dict[str, Any], *, metal: bool = False) -> Dict[str, Any]:
    feats = METAL_FEATURES if metal else SCHED_FEATURES
    res = driver_client.call_json(subcommand, payload, features=feats, check=False)
    assert res["ok"] is False, f"expected {subcommand} to fail, got {res!r}"
    return res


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


def _db(anki_db: Path, sidecar_db: Path) -> Dict[str, str]:
    return {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)}


def _review(anki_db: Path, sidecar_db: Path, model: Dict[str, Any], card_id: int, rating: int, now_ms: int, *, mode: str = "RwkvCurve", **policy: Any) -> Dict[str, Any]:
    payload = {**_db(anki_db, sidecar_db), **model, "card_id": card_id, "rating": rating, "now_epoch_ms": now_ms, "mode": mode, "duration_ms": 3000}
    payload.update(policy)
    return _call_sched("sched-review", payload)


def _rank(anki_db: Path, sidecar_db: Path, model: Dict[str, Any], cids: List[int], now_ms: int, **extra: Any) -> Dict[str, Any]:
    payload = {**_db(anki_db, sidecar_db), **model, "candidate_card_ids": cids, "now_epoch_ms": now_ms}
    payload.update(extra)
    return _call_sched("sched-instant-rank", payload, metal=extra.get("backend") == "metal")


def _assert_prob(value: float) -> None:
    assert math.isfinite(value) and 0.0 <= value <= 1.0, value


# ---------------------------------------------------------------------------
# R2.1 JSchoreels/anki-rwkv export bundle loader
# ---------------------------------------------------------------------------


@e2e_case("T1-R2.1-01", 1, "R2.1", "Load an anki-rwkv small-model export bundle (weights.f32.bin)")
def test_r2_1_load_f32_bundle(ctx: E2EContext) -> None:
    res = _call_sched("sched-load-weights", _bundle(ctx))
    assert res["precision"] == "F32"
    assert res["architecture"] == "w64"
    assert res["module_layers"] == [2, 4, 1, 3, 3]
    assert res["parameters"] > 300_000


@e2e_case("T1-R2.1-02", 1, "R2.1", "Load the per-row Int8 weight file of the same bundle")
def test_r2_1_load_int8_bundle(ctx: E2EContext) -> None:
    f32 = _call_sched("sched-load-weights", _bundle(ctx))
    int8 = _call_sched("sched-load-weights", _bundle(ctx, precision="Int8"))
    assert int8["precision"] == "Int8"
    assert int8["parameters"] == f32["parameters"]
    assert int8["module_layers"] == f32["module_layers"]
    assert int8["model_hash"] != f32["model_hash"]


@e2e_case("T1-R2.1-03", 1, "R2.1", "Load a Tiny-family bundle (one card layer)")
def test_r2_1_load_tiny_bundle(ctx: E2EContext) -> None:
    res = _call_sched("sched-load-weights", _bundle(ctx, card_layers=1))
    assert res["architecture"] == "w64-c1"
    assert res["module_layers"] == [1, 4, 1, 3, 3]


@e2e_case("T1-R2.1-04", 1, "R2.1", "Model hash is the weight file SHA-256 and deterministic")
def test_r2_1_model_hash_determinism(ctx: E2EContext) -> None:
    model = _bundle(ctx, seed=99)
    r1 = _call_sched("sched-load-weights", model)
    r2 = _call_sched("sched-load-weights", model)
    assert r1 == r2
    weights = Path(model["bundle_dir"]) / "weights.f32.bin"
    assert r1["model_hash"] == hashlib.sha256(weights.read_bytes()).hexdigest()
    other = _call_sched("sched-load-weights", _bundle(ctx, seed=100))
    assert other["model_hash"] != r1["model_hash"]


@e2e_case("T1-R2.1-05", 1, "R2.1", "Real Small/Tiny release bundles load; the Big model is rejected")
def test_r2_1_release_bundles(ctx: E2EContext) -> None:
    sm98 = _reference_model("sm98")
    if sm98 is None:
        return
    for name, layers in (("sm98", [2, 4, 1, 3, 3]), ("sm92", [2, 4, 1, 3, 3]), ("sm101", [1, 4, 1, 3, 3]), ("sm106", [1, 4, 1, 3, 3])):
        for precision in ("F32", "Int8"):
            model = _reference_model(name, precision)
            assert model is not None
            res = _call_sched("sched-load-weights", model)
            assert res["module_layers"] == layers
            manifest = json.loads((Path(model["bundle_dir"]) / "manifest.json").read_text("utf-8"))
            assert res["parameters"] == manifest["parameters"]
    big = _reference_model("sm99")
    if big is not None:
        err = _call_sched_err("sched-load-weights", big)
        assert err["error_kind"] == "UnsupportedArchitecture"


# ---------------------------------------------------------------------------
# R2.2 RWKV input features & sidecar state
# ---------------------------------------------------------------------------


@e2e_case("T1-R2.2-01", 1, "R2.2", "92-value feature vector built from the card's revlog history")
def test_r2_2_features_from_history(ctx: E2EContext) -> None:
    model = _bundle(ctx)
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 1, with_revlog=False)
    t = DEFAULT_CLOCK_MS
    for idx, grade in enumerate((3, 3, 4, 1)):
        t += (idx + 1) * 86_400_000
        _review(anki_db, sidecar_db, model, cids[0], grade, t)
    res = _call_sched("sched-sync", {**_db(anki_db, sidecar_db), **model, "now_epoch_ms": t + 86_400_000, "card_ids": cids})
    card = res["cards"][0]
    assert len(card["features"]) == 92 and all(math.isfinite(v) for v in card["features"])
    assert card["has_state"] is True and card["elapsed_days"] == 1
    assert res["reviews"] == 4


@e2e_case("T1-R2.2-02", 1, "R2.2", "Deck/note/preset id encodings make features scope-specific and deterministic")
def test_r2_2_scope_encodings(ctx: E2EContext) -> None:
    model = _bundle(ctx)
    a_db, a_sc, a_ids = _seed_collection_with_cards(ctx, 2, deck_name="ScopeDeckAlpha")
    now = DEFAULT_CLOCK_MS + 5 * 86_400_000
    r1 = _call_sched("sched-sync", {**_db(a_db, a_sc), **model, "now_epoch_ms": now, "card_ids": a_ids})
    r2 = _call_sched("sched-sync", {**_db(a_db, a_sc), **model, "now_epoch_ms": now, "card_ids": a_ids})
    assert r1["cards"] == r2["cards"]
    # Same deck/preset, different card and note: the id-encoding block (inputs 24..63) differs.
    f0, f1 = r1["cards"][0]["features"], r1["cards"][1]["features"]
    assert f0[24:48] != f1[24:48]
    assert f0[48:64] == f1[48:64]


@e2e_case("T1-R2.2-03", 1, "R2.2", "Persist & resume RWKV state via SidecarStore without replay")
def test_r2_2_persist_and_resume(ctx: E2EContext) -> None:
    model = _bundle(ctx)
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 1, with_revlog=False)
    for step in range(4):
        _review(anki_db, sidecar_db, model, cids[0], 3, DEFAULT_CLOCK_MS + (step + 1) * 86_400_000)
    state = _call_core("core-sidecar", {"op": "get_rwkv_state", **_db(anki_db, sidecar_db), "scope_kind": 16, "scope_id": cids[0]})
    assert state["found"] is True and len(state["state_blob_hex"]) > 0
    res = _call_sched("sched-sync", {**_db(anki_db, sidecar_db), **model, "now_epoch_ms": DEFAULT_CLOCK_MS + 6 * 86_400_000})
    assert res["sync"] == {"kind": "UpToDate", "replayed": 0}
    assert res["reviews"] == 4


@e2e_case("T1-R2.2-04", 1, "R2.2", "Cold-start card (no history) scores from empty stream states")
def test_r2_2_cold_start(ctx: E2EContext) -> None:
    model = _bundle(ctx)
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 1, with_revlog=False)
    sync = _call_sched("sched-sync", {**_db(anki_db, sidecar_db), **model, "now_epoch_ms": DEFAULT_CLOCK_MS, "card_ids": cids})
    assert sync["cards"][0]["has_state"] is False and sync["cards"][0]["elapsed_days"] is None
    ranked = _rank(anki_db, sidecar_db, model, cids, DEFAULT_CLOCK_MS)
    _assert_prob(ranked["ranked"][0]["retrievability"])


@e2e_case("T1-R2.2-05", 1, "R2.2", "Replay 100 cards' revlog and score them in one batch")
def test_r2_2_batch_100_cards(ctx: E2EContext) -> None:
    model = _bundle(ctx)
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 100, with_revlog=True)
    ranked = _rank(anki_db, sidecar_db, model, cids, DEFAULT_CLOCK_MS + 120 * 86_400_000)
    assert len(ranked["ranked"]) == 100
    for item in ranked["ranked"]:
        _assert_prob(item["retrievability"])


# ---------------------------------------------------------------------------
# R2.3 Pure-Rust CPU forward pass
# ---------------------------------------------------------------------------


def _cold(model: Dict[str, Any], n: int = 10) -> Dict[str, Any]:
    return {**model, "card_ids": list(range(1, n + 1)), "elapsed_days": [float(i) for i in range(1, n + 1)]}


@e2e_case("T1-R2.3-01", 1, "R2.3", "CPU forward pass with F32 weights (instant + curve heads)")
def test_r2_3_cpu_f32(ctx: E2EContext) -> None:
    res = _call_sched("sched-cpu-score", _cold(_bundle(ctx)))
    assert res["backend"] == "cpu" and len(res["scores"]) == 10
    for s in res["scores"]:
        _assert_prob(s["retrievability"])
        _assert_prob(s["curve_retrievability"])
        assert abs(sum(s["button_probabilities"]) - 1.0) < 1e-5


@e2e_case("T1-R2.3-02", 1, "R2.3", "CPU forward pass with Int8 weights")
def test_r2_3_cpu_int8(ctx: E2EContext) -> None:
    res = _call_sched("sched-cpu-score", _cold(_bundle(ctx, precision="Int8")))
    assert len(res["scores"]) == 10
    for s in res["scores"]:
        _assert_prob(s["retrievability"])


@e2e_case("T1-R2.3-03", 1, "R2.3", "CPU forward pass with a Tiny-family model")
def test_r2_3_cpu_tiny(ctx: E2EContext) -> None:
    res = _call_sched("sched-cpu-score", _cold(_bundle(ctx, card_layers=1)))
    assert len(res["scores"]) == 10
    for s in res["scores"]:
        _assert_prob(s["retrievability"])


@e2e_case("T1-R2.3-04", 1, "R2.3", "Trained SM98: recall after a Good answer falls as time passes")
def test_r2_3_trained_recall_decays(ctx: E2EContext) -> None:
    model = _reference_model("sm98")
    if model is None:
        return
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 1, with_revlog=False)
    _review(anki_db, sidecar_db, model, cids[0], 3, DEFAULT_CLOCK_MS + 86_400_000, mode="RwkvInstant")
    rs = [
        _rank(anki_db, sidecar_db, model, cids, DEFAULT_CLOCK_MS + (1 + d) * 86_400_000)["ranked"][0]["retrievability"]
        for d in (1, 7, 30)
    ]
    assert rs[0] >= rs[1] >= rs[2], rs


@e2e_case("T1-R2.3-05", 1, "R2.3", "Deterministic results across independent CPU runs")
def test_r2_3_cpu_deterministic(ctx: E2EContext) -> None:
    payload = {**_bundle(ctx, seed=555), "card_ids": [1, 2, 3, 4, 5], "elapsed_days": [0.5, 2.0, 5.0, 14.0, 45.0]}
    assert _call_sched("sched-cpu-score", payload)["scores"] == _call_sched("sched-cpu-score", payload)["scores"]


# ---------------------------------------------------------------------------
# R2.4 RWKV-Instant scheduler (default)
# ---------------------------------------------------------------------------


@e2e_case("T1-R2.4-01", 1, "R2.4", "RWKV-Instant is SchedulingMode::default()")
def test_r2_4_instant_is_default(ctx: E2EContext) -> None:
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 3)
    res = _rank(anki_db, sidecar_db, _bundle(ctx), cids, DEFAULT_CLOCK_MS + 10 * 86_400_000)
    assert res["mode"] == "RwkvInstant" and res["default_mode"] == "RwkvInstant"


@e2e_case("T1-R2.4-02", 1, "R2.4", "Lowest-R dynamic queue ranking across mixed cards")
def test_r2_4_lowest_r_ranking(ctx: E2EContext) -> None:
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 20)
    ranked = _rank(anki_db, sidecar_db, _bundle(ctx), cids, DEFAULT_CLOCK_MS + 30 * 86_400_000)["ranked"]
    assert len(ranked) == 20
    for a, b in zip(ranked, ranked[1:]):
        assert (a["retrievability"], a["card_id"]) <= (b["retrievability"], b["card_id"])


@e2e_case("T1-R2.4-03", 1, "R2.4", "Instant answer writes shadow FSRS cards.due/cards.ivl")
def test_r2_4_shadow_fsrs(ctx: E2EContext) -> None:
    model = _bundle(ctx)
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 1, with_revlog=False)
    res = _review(anki_db, sidecar_db, model, cids[0], 3, DEFAULT_CLOCK_MS + 86_400_000, mode="RwkvInstant")
    fsrs = _call_sched("sched-fsrs-schedule", {"steps": [{"rating": 3, "elapsed_days": 0.0}]})
    expected_ivl = int(round(fsrs["trace"][0]["interval_days"]))
    assert res["outcome"]["ivl"] == expected_ivl
    conn = oracles.open_sqlite_readonly(anki_db)
    try:
        queue, due, db_ivl = conn.execute("SELECT queue, due, ivl FROM cards WHERE id = ?", (cids[0],)).fetchone()
    finally:
        conn.close()
    assert queue == 2 and db_ivl == expected_ivl and due == res["today"] + expected_ivl


@e2e_case("T1-R2.4-04", 1, "R2.4", "RWKV-Instant daily review cap triage")
def test_r2_4_daily_cap(ctx: E2EContext) -> None:
    model = _bundle(ctx)
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 50)
    now = DEFAULT_CLOCK_MS + 60 * 86_400_000
    capped = _rank(anki_db, sidecar_db, model, cids, now, daily_cap=10)
    full = _rank(anki_db, sidecar_db, model, cids, now)
    assert len(capped["ranked"]) == 10 and capped["ranked"] == full["ranked"][:10]


@e2e_case("T1-R2.4-05", 1, "R2.4", "Scores move as the clock advances (falling R on a trained model)")
def test_r2_4_reranking_clock(ctx: E2EContext) -> None:
    model = _bundle(ctx)
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 10)
    t1 = DEFAULT_CLOCK_MS + 15 * 86_400_000
    t2 = t1 + 3 * 86_400_000
    r1 = {x["card_id"]: x["retrievability"] for x in _rank(anki_db, sidecar_db, model, cids, t1)["ranked"]}
    r2 = {x["card_id"]: x["retrievability"] for x in _rank(anki_db, sidecar_db, model, cids, t2)["ranked"]}
    assert r1 != r2
    trained = _reference_model("sm98")
    if trained is not None:
        a1 = [x["retrievability"] for x in _rank(anki_db, sidecar_db, trained, cids, t1)["ranked"]]
        a2 = [x["retrievability"] for x in _rank(anki_db, sidecar_db, trained, cids, t2)["ranked"]]
        assert sum(a2) / len(a2) <= sum(a1) / len(a1)


# ---------------------------------------------------------------------------
# R2.5 RWKV-Curve scheduler
# ---------------------------------------------------------------------------


@e2e_case("T1-R2.5-01", 1, "R2.5", "RWKV-Curve answer schedules from the power-mixture curve head")
def test_r2_5_curve_mode(ctx: E2EContext) -> None:
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 1, with_revlog=False)
    res = _call_sched("sched-curve-schedule", {**_db(anki_db, sidecar_db), **_bundle(ctx), "card_id": cids[0], "rating": 3, "target_retention": 0.9, "now_epoch_ms": DEFAULT_CLOCK_MS + 86_400_000})
    assert res["mode"] == "RwkvCurve"
    assert res["outcome"]["ivl"] >= 1 and len(res["outcome"]["button_intervals"]) == 4


@e2e_case("T1-R2.5-02", 1, "R2.5", "Lower target retention never shortens the interval")
def test_r2_5_target_retention(ctx: E2EContext) -> None:
    model = _bundle(ctx)
    a_db, a_sc, cids = _seed_collection_with_cards(ctx, 1, with_revlog=False)
    b_db, b_sc = ctx.temp_path("collection_b.anki2"), ctx.temp_path("mata_state_b.db")
    b_db.write_bytes(a_db.read_bytes())
    b_sc.write_bytes(a_sc.read_bytes())
    now = DEFAULT_CLOCK_MS + 86_400_000
    r90 = _review(a_db, a_sc, model, cids[0], 3, now, target_retention=0.90)
    r80 = _review(b_db, b_sc, model, cids[0], 3, now, target_retention=0.80)
    assert r90["outcome"]["ivl"] <= r80["outcome"]["ivl"]


@e2e_case("T1-R2.5-03", 1, "R2.5", "cards.due and cards.ivl written from the curve interval")
def test_r2_5_due_and_ivl(ctx: E2EContext) -> None:
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 1, with_revlog=False)
    res = _review(anki_db, sidecar_db, _bundle(ctx), cids[0], 3, DEFAULT_CLOCK_MS + 2 * 86_400_000)
    ivl = res["outcome"]["ivl"]
    conn = oracles.open_sqlite_readonly(anki_db)
    try:
        due, db_ivl = conn.execute("SELECT due, ivl FROM cards WHERE id = ?", (cids[0],)).fetchone()
    finally:
        conn.close()
    assert db_ivl == ivl >= 1 and due == res["today"] + ivl


@e2e_case("T1-R2.5-04", 1, "R2.5", "Button intervals ordered (Again <= Hard <= Good <= Easy)")
def test_r2_5_rating_ordering(ctx: E2EContext) -> None:
    model = _bundle(ctx)
    base_db, base_sc, cids = _seed_collection_with_cards(ctx, 1, with_revlog=False)
    ivls = []
    for rating in (1, 2, 3, 4):
        c_db, c_sc = ctx.temp_path(f"col_r{rating}.anki2"), ctx.temp_path(f"sc_r{rating}.db")
        c_db.write_bytes(base_db.read_bytes())
        c_sc.write_bytes(base_sc.read_bytes())
        out = _review(c_db, c_sc, model, cids[0], rating, DEFAULT_CLOCK_MS + 86_400_000)
        ivls.append(out["outcome"]["ivl"])
        assert out["outcome"]["button_intervals"][rating - 1] == out["outcome"]["ivl"]
    assert ivls == sorted(ivls)


@e2e_case("T1-R2.5-05", 1, "R2.5", "RWKV-Curve persists every stream's state to SidecarStore")
def test_r2_5_persists_state(ctx: E2EContext) -> None:
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 1, with_revlog=False)
    _review(anki_db, sidecar_db, _bundle(ctx), cids[0], 3, DEFAULT_CLOCK_MS + 86_400_000)
    sc = oracles.assert_sidecar_isolated(anki_db, sidecar_db)
    # card, deck, note, preset and the collection-wide record.
    assert sc["rwkv_states"] >= 5


# ---------------------------------------------------------------------------
# R2.6 FSRS-5 fallback scheduler
# ---------------------------------------------------------------------------


@e2e_case("T1-R2.6-01", 1, "R2.6", "FSRS-5 default 19 parameters match upstream vector")
def test_r2_6_fsrs5_default_weights(ctx: E2EContext) -> None:
    vectors = _load_fsrs_vectors(ctx)
    actual = _call_sched("sched-fsrs-schedule", {"steps": []})["default_weights"]
    assert len(actual) == 19
    for a, b in zip(actual, vectors["default_weights"]):
        assert abs(a - b) < 1e-5


@e2e_case("T1-R2.6-02", 1, "R2.6", "FSRS-5 initial stability S0(G) & difficulty D0(G)")
def test_r2_6_fsrs5_init(ctx: E2EContext) -> None:
    vectors = _load_fsrs_vectors(ctx)
    tol = vectors["tolerance"]
    for rating_str, expected in vectors["init_by_rating"].items():
        step = _call_sched("sched-fsrs-schedule", {"steps": [{"rating": int(rating_str), "elapsed_days": 0.0}]})["trace"][0]
        assert abs(step["memory_state"]["stability"] - expected["stability"]) <= tol
        assert abs(step["memory_state"]["difficulty"] - expected["difficulty"]) <= tol
        assert abs(step["interval_days"] - expected["interval_days"]) <= tol


@e2e_case("T1-R2.6-03", 1, "R2.6", "FSRS-5 power-law forgetting curve R(t, S)")
def test_r2_6_fsrs5_curve(ctx: E2EContext) -> None:
    vectors = _load_fsrs_vectors(ctx)
    s0 = vectors["default_weights"][2]
    res = _call_sched("sched-fsrs-schedule", {"steps": [{"rating": 3, "elapsed_days": 0.0}, {"rating": 3, "elapsed_days": s0}]})
    assert abs(res["trace"][1]["retrievability"] - vectors["forgetting_curve_identity"]["expected_retrievability"]) <= vectors["tolerance"]


@e2e_case("T1-R2.6-04", 1, "R2.6", "FSRS-5 recall (G >= 2) & lapse (G = 1) stability update")
def test_r2_6_fsrs5_sequence(ctx: E2EContext) -> None:
    vectors = _load_fsrs_vectors(ctx)
    tol = vectors["tolerance"]
    steps = [{"rating": s["rating"], "elapsed_days": s["elapsed_days"]} for s in vectors["review_sequence"][:4]]
    for actual, expected in zip(_call_sched("sched-fsrs-schedule", {"steps": steps})["trace"], vectors["review_sequence"][:4]):
        assert abs(actual["memory_state"]["stability"] - expected["expected_stability"]) <= tol
        assert abs(actual["memory_state"]["difficulty"] - expected["expected_difficulty"]) <= tol
        assert abs(actual["retrievability"] - expected["expected_retrievability"]) <= tol
        assert abs(actual["interval_days"] - expected["expected_interval_days"]) <= tol


@e2e_case("T1-R2.6-05", 1, "R2.6", "FSRS-5 same-day review (t = 0) equation and FSRS-mode answer")
def test_r2_6_fsrs5_same_day(ctx: E2EContext) -> None:
    vectors = _load_fsrs_vectors(ctx)
    tol = vectors["tolerance"]
    steps = [{"rating": s["rating"], "elapsed_days": s["elapsed_days"]} for s in vectors["review_sequence"]]
    last = _call_sched("sched-fsrs-schedule", {"steps": steps})["trace"][-1]
    expected = vectors["review_sequence"][-1]
    assert abs(last["memory_state"]["stability"] - expected["expected_stability"]) <= tol
    assert abs(last["interval_days"] - expected["expected_interval_days"]) <= tol
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 1, with_revlog=False)
    res = _call_sched("sched-review", {**_db(anki_db, sidecar_db), "mode": "Fsrs", "card_id": cids[0], "rating": 3, "now_epoch_ms": DEFAULT_CLOCK_MS + 86_400_000})
    assert res["mode"] == "Fsrs" and res["outcome"]["ivl"] >= 1


# ---------------------------------------------------------------------------
# R2.7 Apple Metal GPU ComputeBackend
# ---------------------------------------------------------------------------


@e2e_case("T1-R2.7-01", 1, "R2.7", "Runtime .metal shader compilation (newLibraryWithSource:)", requires=("metal",))
def test_r2_7_metal_compiles(ctx: E2EContext) -> None:
    res = _call_sched("sched-metal-score", _cold(_bundle(ctx), 4), metal=True)
    assert res["backend"] == "metal" and len(res["scores"]) == 4


@e2e_case("T1-R2.7-02", 1, "R2.7", "Shared-storage buffers & batch scoring (F32)", requires=("metal",))
def test_r2_7_metal_f32(ctx: E2EContext) -> None:
    res = _call_sched("sched-metal-score", _cold(_bundle(ctx), 256), metal=True)
    assert len(res["scores"]) == 256
    for s in res["scores"]:
        _assert_prob(s["retrievability"])


@e2e_case("T1-R2.7-03", 1, "R2.7", "Metal batch scoring with Int8 weights", requires=("metal",))
def test_r2_7_metal_int8(ctx: E2EContext) -> None:
    res = _call_sched("sched-metal-score", _cold(_bundle(ctx, precision="Int8"), 256), metal=True)
    assert len(res["scores"]) == 256
    for s in res["scores"]:
        _assert_prob(s["retrievability"])


@e2e_case("T1-R2.7-04", 1, "R2.7", "Metal ranks a collection with recurrent history (RWKV-Instant backend)", requires=("metal",))
def test_r2_7_metal_collection(ctx: E2EContext) -> None:
    model = _bundle(ctx)
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 40)
    now = DEFAULT_CLOCK_MS + 50 * 86_400_000
    gpu = _rank(anki_db, sidecar_db, model, cids, now, backend="metal")
    cpu = _rank(anki_db, sidecar_db, model, cids, now)
    assert gpu["backend"] == "metal" and len(gpu["ranked"]) == 40
    cpu_r = {x["card_id"]: x["retrievability"] for x in cpu["ranked"]}
    for item in gpu["ranked"]:
        assert abs(item["retrievability"] - cpu_r[item["card_id"]]) <= 1e-5


@e2e_case("T1-R2.7-05", 1, "R2.7", "Large 10,000-card RWKV-Instant GPU scoring batch", requires=("metal",))
def test_r2_7_metal_10k(ctx: E2EContext) -> None:
    payload = {**_bundle(ctx), "card_ids": list(range(1, 10_001)), "elapsed_days": [float((i % 60) + 1) * 0.5 for i in range(1, 10_001)]}
    res = _call_sched("sched-metal-score", payload, metal=True)
    assert len(res["scores"]) == 10_000
    for s in res["scores"]:
        _assert_prob(s["retrievability"])


# ---------------------------------------------------------------------------
# R2.8 Metal vs CPU numerical parity
# ---------------------------------------------------------------------------


def _parity(payload: Dict[str, Any]) -> Dict[str, Any]:
    res = _call_sched("sched-metal-parity", payload, metal=True)
    assert res["within_tolerance"] is True, res
    assert res["tolerance"] <= 1e-5
    return res


@e2e_case("T1-R2.8-01", 1, "R2.8", "Metal vs CPU parity - F32 (1,000 cold cards)", requires=("metal",))
def test_r2_8_parity_f32(ctx: E2EContext) -> None:
    assert _parity(_cold(_bundle(ctx), 1000))["count"] == 1000


@e2e_case("T1-R2.8-02", 1, "R2.8", "Metal vs CPU parity - Int8 (1,000 cold cards)", requires=("metal",))
def test_r2_8_parity_int8(ctx: E2EContext) -> None:
    _parity(_cold(_bundle(ctx, precision="Int8"), 1000))


@e2e_case("T1-R2.8-03", 1, "R2.8", "Metal vs CPU parity - Tiny family", requires=("metal",))
def test_r2_8_parity_tiny(ctx: E2EContext) -> None:
    _parity(_cold(_bundle(ctx, card_layers=1), 500))


@e2e_case("T1-R2.8-04", 1, "R2.8", "Metal vs CPU parity with recurrent state (instant + curve heads)", requires=("metal",))
def test_r2_8_parity_with_state(ctx: E2EContext) -> None:
    anki_db, sidecar_db, cids = _seed_collection_with_cards(ctx, 60)
    for precision in ("F32", "Int8"):
        _parity({**_db(anki_db, sidecar_db), **_bundle(ctx, precision=precision), "card_ids": cids, "now_epoch_ms": DEFAULT_CLOCK_MS + 70 * 86_400_000})
    trained = _reference_model("sm92")
    if trained is not None:
        _parity({**_db(anki_db, sidecar_db), **trained, "card_ids": cids, "now_epoch_ms": DEFAULT_CLOCK_MS + 70 * 86_400_000})


@e2e_case("T1-R2.8-05", 1, "R2.8", "MetalBackend determinism across repeated dispatches", requires=("metal",))
def test_r2_8_metal_determinism(ctx: E2EContext) -> None:
    payload = _cold(_bundle(ctx), 1000)
    first = _call_sched("sched-metal-score", payload, metal=True)["scores"]
    for _ in range(3):
        assert _call_sched("sched-metal-score", payload, metal=True)["scores"] == first
