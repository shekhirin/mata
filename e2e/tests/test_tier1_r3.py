"""Tier 1 E2E tests for R3.1-R3.9 (AnkiConnect v5/v6 + Yomitan + Hoshi Reader, 45 tests)."""

from __future__ import annotations

import base64
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
from pathlib import Path
from typing import Any, Dict, List, Optional

from e2e.lib import driver_client, fixtures, http_client, oracles, process
from e2e.lib.runner import E2EContext, e2e_case


def _server(ctx: E2EContext, *, user: str = "alice") -> process.MataServerHandle:
    return process.MataServerHandle(
        ctx.make_subdir("data"),
        ctx.make_subdir("logs"),
        enable_ankiconnect=True,
        ankiconnect_user=user,
    )


def _ac_ok(port: int, action: str, params: Optional[Dict[str, Any]] = None, *, version: int = 6, origin: Optional[str] = None) -> Any:
    st, _, body = http_client.ankiconnect_post("127.0.0.1", port, action, params, version=version, origin=origin)
    return oracles.assert_ankiconnect_ok(st, body)


def _ac_err(port: int, action: str, params: Optional[Dict[str, Any]] = None, *, substr: Optional[str] = None) -> str:
    st, _, body = http_client.ankiconnect_post("127.0.0.1", port, action, params)
    return oracles.assert_ankiconnect_error(st, body, expected_substr=substr)


def _ensure_models(ctx: E2EContext, srv: process.MataServerHandle, notetypes: List[Dict[str, Any]], *, user: str = "alice") -> None:
    port = srv.ankiconnect_port
    assert port is not None
    existing = set(_ac_ok(port, "modelNames", {}))
    missing = [nt for nt in notetypes if nt["name"] not in existing]
    if not missing:
        return

    still_missing: List[Dict[str, Any]] = []
    for nt in missing:
        st, _, body = http_client.ankiconnect_post(
            "127.0.0.1",
            port,
            "createModel",
            {
                "modelName": nt["name"],
                "inOrderFields": nt["fields"],
                "cardTemplates": [
                    {"Name": tpl["name"], "Front": tpl["qfmt"], "Back": tpl["afmt"]}
                    for tpl in nt["templates"]
                ],
            },
        )
        if not (st == 200 and isinstance(body, dict) and body.get("error") is None):
            still_missing.append(nt)

    if still_missing:
        db_path = ctx.temp_path("seed_models.sqlite")
        db_bytes = fixtures.build_schema_v18_sqlite_bytes(
            db_path,
            seed=3001,
            notetypes=notetypes,
            notes=[],
        )
        sync = http_client.SyncHttpClient(
            "127.0.0.1",
            srv.sync_port,
            compress_fn=driver_client.zstd_compress,
            decompress_fn=driver_client.zstd_decompress,
        )
        srv.ensure_user(user, "secret")
        hk_st, _ = sync.host_key(user, "secret")
        assert hk_st == 200
        up_st, _ = sync.upload(db_bytes)
        assert up_st == 200


# ---------------------------------------------------------------------------
# R3.1 AnkiConnect axum server & CORS/PNA
# ---------------------------------------------------------------------------


@e2e_case("T1-R3.1-01", 1, "R3.1", "POST / returns HTTP 200 {result, error: null}")
def test_r3_1_post_returns_http_200_envelope(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        st, hdrs, body = http_client.ankiconnect_post("127.0.0.1", srv.ankiconnect_port, "version", {})
        assert st == 200
        lower = {k.lower(): v for k, v in hdrs.items()}
        assert "application/json" in lower.get("content-type", "")
        assert body == {"result": 6, "error": None}


@e2e_case("T1-R3.1-02", 1, "R3.1", "OPTIONS / CORS preflight + Access-Control-Allow-Private-Network: true")
def test_r3_1_options_cors_pna(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        origin = "chrome-extension://yomitan"
        st, hdrs, _ = http_client.ankiconnect_options("127.0.0.1", srv.ankiconnect_port, origin=origin, request_pna=True)
        assert st in (200, 204)
        oracles.assert_cors_pna_headers(hdrs, expected_origin=origin)


@e2e_case("T1-R3.1-03", 1, "R3.1", "CORS headers included on POST / responses")
def test_r3_1_cors_headers_on_post(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        origin = "app://hoshi-reader"
        st, hdrs, body = http_client.ankiconnect_post("127.0.0.1", srv.ankiconnect_port, "version", {}, origin=origin)
        assert oracles.assert_ankiconnect_ok(st, body) == 6
        lower = {k.lower(): v for k, v in hdrs.items()}
        assert lower.get("access-control-allow-origin") in ("*", origin)


@e2e_case("T1-R3.1-04", 1, "R3.1", "Dedicated owning worker handles concurrent HTTP requests safely")
def test_r3_1_concurrent_requests_owning_worker(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        port = srv.ankiconnect_port
        assert port is not None
        _ensure_models(ctx, srv, [fixtures.default_basic_notetype()])

        def worker(idx: int) -> int:
            nid = _ac_ok(
                port,
                "addNote",
                {
                    "note": {
                        "deckName": "Default",
                        "modelName": "Basic",
                        "fields": {"Front": f"conc_{idx}", "Back": f"ans_{idx}"},
                    }
                },
            )
            info = _ac_ok(port, "notesInfo", {"notes": [nid]})
            assert len(info) == 1
            return int(nid)

        with ThreadPoolExecutor(max_workers=8) as pool:
            ids = list(pool.map(worker, range(16)))
        assert len(set(ids)) == 16


@e2e_case("T1-R3.1-05", 1, "R3.1", "Configurable bind address (--ankiconnect-bind) serves requests")
def test_r3_1_configurable_bind_address(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        assert srv.ankiconnect_port is not None and srv.ankiconnect_port > 0
        assert _ac_ok(srv.ankiconnect_port, "version", {}) == 6


# ---------------------------------------------------------------------------
# R3.2 version & requestPermission
# ---------------------------------------------------------------------------


@e2e_case("T1-R3.2-01", 1, "R3.2", "version action with version: 6")
def test_r3_2_version_6(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        assert _ac_ok(srv.ankiconnect_port, "version", {}, version=6) == 6


@e2e_case("T1-R3.2-02", 1, "R3.2", "version action with version: 5 compatibility")
def test_r3_2_version_5_compat(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        res = _ac_ok(srv.ankiconnect_port, "version", {}, version=5)
        assert isinstance(res, int) and res >= 5


@e2e_case("T1-R3.2-03", 1, "R3.2", "requestPermission from allowed origin")
def test_r3_2_request_permission_granted(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        res = _ac_ok(srv.ankiconnect_port, "requestPermission", origin="chrome-extension://yomitan")
        assert res["permission"] == "granted"
        assert res["requireApikey"] is False
        assert res["version"] == 6


@e2e_case("T1-R3.2-04", 1, "R3.2", "requestPermission without params field")
def test_r3_2_request_permission_no_params(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        st, _, body = http_client.ankiconnect_post("127.0.0.1", srv.ankiconnect_port, "requestPermission", None)
        res = oracles.assert_ankiconnect_ok(st, body)
        assert res["permission"] == "granted"


@e2e_case("T1-R3.2-05", 1, "R3.2", "version omitted params or params: {}")
def test_r3_2_version_omitted_or_empty_params(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        assert _ac_ok(srv.ankiconnect_port, "version", None) == 6
        assert _ac_ok(srv.ankiconnect_port, "version", {}) == 6


# ---------------------------------------------------------------------------
# R3.3 Deck actions
# ---------------------------------------------------------------------------


@e2e_case("T1-R3.3-01", 1, "R3.3", "deckNames lists default + created decks")
def test_r3_3_deck_names(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        port = srv.ankiconnect_port
        _ac_ok(port, "createDeck", {"deck": "Alpha"})
        _ac_ok(port, "createDeck", {"deck": "Beta"})
        names = _ac_ok(port, "deckNames", {})
        assert "Default" in names and "Alpha" in names and "Beta" in names


@e2e_case("T1-R3.3-02", 1, "R3.3", "deckNamesAndIds returns {name: id} map")
def test_r3_3_deck_names_and_ids(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        port = srv.ankiconnect_port
        did1 = _ac_ok(port, "createDeck", {"deck": "DeckOne"})
        did2 = _ac_ok(port, "createDeck", {"deck": "DeckTwo"})
        mapping = _ac_ok(port, "deckNamesAndIds", {})
        assert mapping["Default"] == 1
        assert mapping["DeckOne"] == did1
        assert mapping["DeckTwo"] == did2


@e2e_case("T1-R3.3-03", 1, "R3.3", "createDeck creates single top-level deck")
def test_r3_3_create_deck_single(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        port = srv.ankiconnect_port
        did = _ac_ok(port, "createDeck", {"deck": "Japanese"})
        assert isinstance(did, int) and did > 1
        assert "Japanese" in _ac_ok(port, "deckNames", {})


@e2e_case("T1-R3.3-04", 1, "R3.3", "createDeck creates nested Parent::Child::Sub hierarchy")
def test_r3_3_create_deck_nested_hierarchy(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        port = srv.ankiconnect_port
        did = _ac_ok(port, "createDeck", {"deck": "Japanese::Mining::Lapis"})
        assert isinstance(did, int)
        names = _ac_ok(port, "deckNames", {})
        assert "Japanese::Mining::Lapis" in names


@e2e_case("T1-R3.3-05", 1, "R3.3", "createDeck is idempotent on existing deck name")
def test_r3_3_create_deck_idempotent(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        port = srv.ankiconnect_port
        d1 = _ac_ok(port, "createDeck", {"deck": "Japanese"})
        d2 = _ac_ok(port, "createDeck", {"deck": "Japanese"})
        assert d1 == d2
        names = _ac_ok(port, "deckNames", {})
        assert names.count("Japanese") == 1


# ---------------------------------------------------------------------------
# R3.4 Model actions
# ---------------------------------------------------------------------------


@e2e_case("T1-R3.4-01", 1, "R3.4", "modelNames returns all notetype names")
def test_r3_4_model_names(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        _ensure_models(ctx, srv, [fixtures.default_basic_notetype(), fixtures.default_cloze_notetype(), fixtures.default_lapis_notetype()])
        names = _ac_ok(srv.ankiconnect_port, "modelNames", {})
        for expected in ("Basic", "Cloze", "Lapis"):
            assert expected in names


@e2e_case("T1-R3.4-02", 1, "R3.4", "modelNamesAndIds returns {modelName: id} map")
def test_r3_4_model_names_and_ids(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        _ensure_models(ctx, srv, [fixtures.default_lapis_notetype()])
        mapping = _ac_ok(srv.ankiconnect_port, "modelNamesAndIds", {})
        assert isinstance(mapping["Lapis"], int) and mapping["Lapis"] > 0


@e2e_case("T1-R3.4-03", 1, "R3.4", "modelFieldNames returns ordered fields for Lapis")
def test_r3_4_model_field_names_lapis(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        lapis = fixtures.default_lapis_notetype()
        _ensure_models(ctx, srv, [lapis])
        fields = _ac_ok(srv.ankiconnect_port, "modelFieldNames", {"modelName": "Lapis"})
        assert fields == lapis["fields"]


@e2e_case("T1-R3.4-04", 1, "R3.4", "modelFieldNames preserves UTF-8 field names")
def test_r3_4_model_field_names_utf8(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        utf8_nt = {
            "id": 1700000009001,
            "name": "日本語モデル",
            "fields": ["単語", "読み方", "意味"],
            "templates": [{"name": "カード1", "qfmt": "{{単語}}", "afmt": "{{読み方}}<br>{{意味}}"}],
        }
        _ensure_models(ctx, srv, [utf8_nt])
        fields = _ac_ok(srv.ankiconnect_port, "modelFieldNames", {"modelName": "日本語モデル"})
        assert fields == ["単語", "読み方", "意味"]


@e2e_case("T1-R3.4-05", 1, "R3.4", "modelNames & modelFieldNames after .apkg import")
def test_r3_4_models_after_apkg_import(ctx: E2EContext) -> None:
    kaishi = fixtures.default_kaishi_notetype()
    apkg_bytes = fixtures.build_apkg_bytes(
        ctx.work_dir,
        fmt="anki21b",
        seed=3405,
        zstd_compressor=driver_client.zstd_compress,
        decks=[(1, "Default"), (1700000000101, "Kaishi 1.5k")],
        notetypes=[kaishi],
        notes=[{"deck_id": 1700000000101, "notetype_id": kaishi["id"], "fields": n["fields"], "tags": n["tags"]} for n in fixtures.sample_japanese_notes("kaishi")],
    )
    apkg_path = ctx.temp_path("kaishi.apkg")
    apkg_path.write_bytes(apkg_bytes)

    with _server(ctx) as srv:
        st, _, body = http_client.ankiconnect_post("127.0.0.1", srv.ankiconnect_port, "importPackage", {"path": str(apkg_path)})
        if not (st == 200 and isinstance(body, dict) and body.get("error") is None):
            # Import via core-api + upload via Sync v11 if importPackage is not exposed.
            anki_db = ctx.temp_path("imp.anki2")
            sidecar_db = ctx.temp_path("imp_sc.db")
            media_dir = ctx.make_subdir("imp_media")
            driver_client.call_json(
                "core-import-apkg",
                {"apkg_path": str(apkg_path), "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "media_dir": str(media_dir)},
                features=("core-api",),
            )
            sync = http_client.SyncHttpClient("127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress)
            srv.ensure_user("alice", "secret")
            sync.host_key("alice", "secret")
            sync.upload(anki_db.read_bytes())

        names = _ac_ok(srv.ankiconnect_port, "modelNames", {})
        assert "Kaishi 1.5k" in names
        fields = _ac_ok(srv.ankiconnect_port, "modelFieldNames", {"modelName": "Kaishi 1.5k"})
        assert fields == kaishi["fields"]


# ---------------------------------------------------------------------------
# R3.5 Note creation & preflight actions
# ---------------------------------------------------------------------------


@e2e_case("T1-R3.5-01", 1, "R3.5", "addNote creates note + cards & returns note_id")
def test_r3_5_add_note(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        _ensure_models(ctx, srv, [fixtures.default_basic_notetype()])
        port = srv.ankiconnect_port
        _ac_ok(port, "createDeck", {"deck": "Mining"})
        nid = _ac_ok(
            port,
            "addNote",
            {"note": {"deckName": "Mining", "modelName": "Basic", "fields": {"Front": "猫", "Back": "cat"}, "tags": ["animal"]}},
        )
        assert isinstance(nid, int) and nid > 0
        info = _ac_ok(port, "notesInfo", {"notes": [nid]})
        assert info[0]["noteId"] == nid
        assert len(info[0]["cards"]) == 1


@e2e_case("T1-R3.5-02", 1, "R3.5", "addNote accepts partial fields map (omitted fields default to '')")
def test_r3_5_add_note_partial_fields(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        _ensure_models(ctx, srv, [fixtures.default_lapis_notetype()])
        nid = _ac_ok(
            srv.ankiconnect_port,
            "addNote",
            {
                "note": {
                    "deckName": "Default",
                    "modelName": "Lapis",
                    "fields": {"Expression": "桜", "Sentence": "桜が咲く。", "Glossary": "cherry blossom"},
                }
            },
        )
        info = _ac_ok(srv.ankiconnect_port, "notesInfo", {"notes": [nid]})[0]
        assert info["fields"]["Expression"]["value"] == "桜"
        assert info["fields"]["ExpressionReading"]["value"] == ""
        assert info["fields"]["Glossary"]["value"] == "cherry blossom"


@e2e_case("T1-R3.5-03", 1, "R3.5", "addNotes batch inserts multiple notes")
def test_r3_5_add_notes_batch(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        _ensure_models(ctx, srv, [fixtures.default_basic_notetype()])
        notes = [
            {"deckName": "Default", "modelName": "Basic", "fields": {"Front": "山", "Back": "mountain"}},
            {"deckName": "Default", "modelName": "Basic", "fields": {"Front": "川", "Back": "river"}},
            {"deckName": "Default", "modelName": "Basic", "fields": {"Front": "山", "Back": "dup"}},
        ]
        res = _ac_ok(srv.ankiconnect_port, "addNotes", {"notes": notes})
        assert len(res) == 3
        assert isinstance(res[0], int) and isinstance(res[1], int)
        assert res[2] is None


@e2e_case("T1-R3.5-04", 1, "R3.5", "canAddNotes returns boolean array")
def test_r3_5_can_add_notes(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        _ensure_models(ctx, srv, [fixtures.default_basic_notetype()])
        _ac_ok(srv.ankiconnect_port, "addNote", {"note": {"deckName": "Default", "modelName": "Basic", "fields": {"Front": "海", "Back": "sea"}}})
        res = _ac_ok(
            srv.ankiconnect_port,
            "canAddNotes",
            {
                "notes": [
                    {"deckName": "Default", "modelName": "Basic", "fields": {"Front": "空", "Back": "sky"}},
                    {"deckName": "Default", "modelName": "Basic", "fields": {"Front": "海", "Back": "sea"}},
                    {"deckName": "Default", "modelName": "Basic", "fields": {"Front": "森", "Back": "forest"}},
                ]
            },
        )
        assert res == [True, False, True]


@e2e_case("T1-R3.5-05", 1, "R3.5", "canAddNotesWithErrorDetail returns per-note error detail")
def test_r3_5_can_add_notes_with_error_detail(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        _ensure_models(ctx, srv, [fixtures.default_basic_notetype()])
        _ac_ok(srv.ankiconnect_port, "addNote", {"note": {"deckName": "Default", "modelName": "Basic", "fields": {"Front": "風", "Back": "wind"}}})
        res = _ac_ok(
            srv.ankiconnect_port,
            "canAddNotesWithErrorDetail",
            {
                "notes": [
                    {"deckName": "Default", "modelName": "Basic", "fields": {"Front": "火", "Back": "fire"}},
                    {"deckName": "Default", "modelName": "Basic", "fields": {"Front": "風", "Back": "wind"}},
                ]
            },
        )
        assert res[0] == {"canAdd": True}
        assert res[1]["canAdd"] is False
        assert isinstance(res[1]["error"], str) and len(res[1]["error"]) > 0


# ---------------------------------------------------------------------------
# R3.6 Duplicate-detection semantics
# ---------------------------------------------------------------------------


@e2e_case("T1-R3.6-01", 1, "R3.6", "allowDuplicate: true allows identical first field")
def test_r3_6_allow_duplicate_true(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        _ensure_models(ctx, srv, [fixtures.default_basic_notetype()])
        note_payload = {
            "deckName": "Default",
            "modelName": "Basic",
            "fields": {"Front": "食べる", "Back": "eat"},
            "options": {"allowDuplicate": True},
        }
        id1 = _ac_ok(srv.ankiconnect_port, "addNote", {"note": note_payload})
        id2 = _ac_ok(srv.ankiconnect_port, "addNote", {"note": note_payload})
        assert id1 != id2


@e2e_case("T1-R3.6-02", 1, "R3.6", "duplicateScope: deck allows same word in different deck")
def test_r3_6_duplicate_scope_deck_allows_other_deck(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        _ensure_models(ctx, srv, [fixtures.default_basic_notetype()])
        port = srv.ankiconnect_port
        _ac_ok(port, "createDeck", {"deck": "DeckA"})
        _ac_ok(port, "createDeck", {"deck": "DeckB"})
        _ac_ok(port, "addNote", {"note": {"deckName": "DeckA", "modelName": "Basic", "fields": {"Front": "食べる", "Back": "eat"}}})
        cand = {
            "deckName": "DeckB",
            "modelName": "Basic",
            "fields": {"Front": "食べる", "Back": "eat"},
            "options": {"allowDuplicate": False, "duplicateScope": "deck"},
        }
        assert _ac_ok(port, "canAddNotes", {"notes": [cand]}) == [True]
        assert isinstance(_ac_ok(port, "addNote", {"note": cand}), int)


@e2e_case("T1-R3.6-03", 1, "R3.6", "duplicateScope: collection rejects same word across decks")
def test_r3_6_duplicate_scope_collection_rejects(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        _ensure_models(ctx, srv, [fixtures.default_basic_notetype()])
        port = srv.ankiconnect_port
        _ac_ok(port, "createDeck", {"deck": "DeckA"})
        _ac_ok(port, "createDeck", {"deck": "DeckB"})
        _ac_ok(port, "addNote", {"note": {"deckName": "DeckA", "modelName": "Basic", "fields": {"Front": "食べる", "Back": "eat"}}})
        cand = {
            "deckName": "DeckB",
            "modelName": "Basic",
            "fields": {"Front": "食べる", "Back": "eat"},
            "options": {"allowDuplicate": False, "duplicateScope": "collection"},
        }
        assert _ac_ok(port, "canAddNotes", {"notes": [cand]}) == [False]
        _ac_err(port, "addNote", {"note": cand}, substr="duplicate")


@e2e_case("T1-R3.6-04", 1, "R3.6", "duplicateScopeOptions.checkChildren: true vs false")
def test_r3_6_check_children_true_vs_false(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        _ensure_models(ctx, srv, [fixtures.default_basic_notetype()])
        port = srv.ankiconnect_port
        _ac_ok(port, "createDeck", {"deck": "Parent::Child"})
        _ac_ok(port, "addNote", {"note": {"deckName": "Parent::Child", "modelName": "Basic", "fields": {"Front": "食べる", "Back": "eat"}}})
        check_true = {
            "deckName": "Parent",
            "modelName": "Basic",
            "fields": {"Front": "食べる", "Back": "eat"},
            "options": {"allowDuplicate": False, "duplicateScope": "deck", "duplicateScopeOptions": {"checkChildren": True}},
        }
        check_false = {
            "deckName": "Parent",
            "modelName": "Basic",
            "fields": {"Front": "食べる", "Back": "eat"},
            "options": {"allowDuplicate": False, "duplicateScope": "deck", "duplicateScopeOptions": {"checkChildren": False}},
        }
        assert _ac_ok(port, "canAddNotes", {"notes": [check_true, check_false]}) == [False, True]


@e2e_case("T1-R3.6-05", 1, "R3.6", "duplicateScopeOptions.checkAllModels: true vs false + deckName override")
def test_r3_6_check_all_models_and_deck_override(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        model_a = {"id": 1700000010001, "name": "ModelA", "fields": ["Front", "Back"], "templates": [{"name": "C1", "qfmt": "{{Front}}", "afmt": "{{Back}}"}]}
        model_b = {"id": 1700000010002, "name": "ModelB", "fields": ["Front", "Back"], "templates": [{"name": "C1", "qfmt": "{{Front}}", "afmt": "{{Back}}"}]}
        _ensure_models(ctx, srv, [model_a, model_b])
        port = srv.ankiconnect_port
        _ac_ok(port, "createDeck", {"deck": "Other"})
        _ac_ok(port, "addNote", {"note": {"deckName": "Other", "modelName": "ModelA", "fields": {"Front": "食べる", "Back": "eat"}}})

        all_models_true = {
            "deckName": "Default",
            "modelName": "ModelB",
            "fields": {"Front": "食べる", "Back": "eat"},
            "options": {"allowDuplicate": False, "duplicateScope": "deck", "duplicateScopeOptions": {"deckName": "Other", "checkAllModels": True}},
        }
        all_models_false = {
            "deckName": "Default",
            "modelName": "ModelB",
            "fields": {"Front": "食べる", "Back": "eat"},
            "options": {"allowDuplicate": False, "duplicateScope": "deck", "duplicateScopeOptions": {"deckName": "Other", "checkAllModels": False}},
        }
        assert _ac_ok(port, "canAddNotes", {"notes": [all_models_true, all_models_false]}) == [False, True]


# ---------------------------------------------------------------------------
# R3.7 Note/card query & update actions
# ---------------------------------------------------------------------------


@e2e_case("T1-R3.7-01", 1, "R3.7", "findNotes & findCards with Anki search syntax")
def test_r3_7_find_notes_and_cards(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        _ensure_models(ctx, srv, [fixtures.default_basic_notetype()])
        port = srv.ankiconnect_port
        _ac_ok(port, "createDeck", {"deck": "Japanese"})
        nid = _ac_ok(port, "addNote", {"note": {"deckName": "Japanese", "modelName": "Basic", "fields": {"Front": "春", "Back": "spring"}, "tags": ["yomitan"]}})
        _ac_ok(port, "addNote", {"note": {"deckName": "Default", "modelName": "Basic", "fields": {"Front": "冬", "Back": "winter"}, "tags": ["other"]}})
        nids = _ac_ok(port, "findNotes", {"query": "deck:Japanese tag:yomitan"})
        cids = _ac_ok(port, "findCards", {"query": "deck:Japanese tag:yomitan"})
        assert nids == [nid]
        assert len(cids) == 1


@e2e_case("T1-R3.7-02", 1, "R3.7", "notesInfo returns full note metadata & card IDs")
def test_r3_7_notes_info(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        _ensure_models(ctx, srv, [fixtures.default_basic_notetype()])
        port = srv.ankiconnect_port
        nid1 = _ac_ok(port, "addNote", {"note": {"deckName": "Default", "modelName": "Basic", "fields": {"Front": "夏", "Back": "summer"}, "tags": ["season"]}})
        nid2 = _ac_ok(port, "addNote", {"note": {"deckName": "Default", "modelName": "Basic", "fields": {"Front": "秋", "Back": "autumn"}, "tags": ["season"]}})
        infos = _ac_ok(port, "notesInfo", {"notes": [nid1, nid2]})
        assert len(infos) == 2
        assert infos[0]["noteId"] == nid1
        assert infos[0]["modelName"] == "Basic"
        assert infos[0]["tags"] == ["season"]
        assert infos[0]["fields"]["Front"] == {"value": "夏", "order": 0}
        assert infos[0]["fields"]["Back"] == {"value": "summer", "order": 1}
        assert len(infos[0]["cards"]) == 1


@e2e_case("T1-R3.7-03", 1, "R3.7", "cardsInfo returns rendered question/answer + scheduling fields")
def test_r3_7_cards_info(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        _ensure_models(ctx, srv, [fixtures.default_basic_notetype()])
        port = srv.ankiconnect_port
        nid = _ac_ok(port, "addNote", {"note": {"deckName": "Default", "modelName": "Basic", "fields": {"Front": "光", "Back": "light"}}})
        cids = _ac_ok(port, "findCards", {"query": f"nid:{nid}"})
        infos = _ac_ok(port, "cardsInfo", {"cards": cids})
        assert len(infos) == 1
        c = infos[0]
        assert c["cardId"] == cids[0]
        assert c["note"] == nid
        assert c["deckName"] == "Default"
        assert c["modelName"] == "Basic"
        assert "光" in c["question"] and "light" in c["answer"]
        for key in ("interval", "factor", "reps", "lapses"):
            assert key in c


@e2e_case("T1-R3.7-04", 1, "R3.7", "updateNoteFields updates existing note fields & csum")
def test_r3_7_update_note_fields(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        _ensure_models(ctx, srv, [fixtures.default_basic_notetype()])
        port = srv.ankiconnect_port
        nid = _ac_ok(port, "addNote", {"note": {"deckName": "Default", "modelName": "Basic", "fields": {"Front": "食べる", "Back": "eat"}}})
        res = _ac_ok(port, "updateNoteFields", {"note": {"id": nid, "fields": {"Front": "飲む"}}})
        assert res is None
        info = _ac_ok(port, "notesInfo", {"notes": [nid]})[0]
        assert info["fields"]["Front"]["value"] == "飲む"
        assert info["fields"]["Back"]["value"] == "eat"


@e2e_case("T1-R3.7-05", 1, "R3.7", "addTags, removeTags, getTags lifecycle")
def test_r3_7_tags_lifecycle(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        _ensure_models(ctx, srv, [fixtures.default_basic_notetype()])
        port = srv.ankiconnect_port
        nid = _ac_ok(port, "addNote", {"note": {"deckName": "Default", "modelName": "Basic", "fields": {"Front": "水", "Back": "water"}}})
        assert _ac_ok(port, "addTags", {"notes": [nid], "tags": "audio mining"}) is None
        assert _ac_ok(port, "removeTags", {"notes": [nid], "tags": "mining"}) is None
        info = _ac_ok(port, "notesInfo", {"notes": [nid]})
        assert info[0]["tags"] == ["audio"]
        # Real AnkiConnect's getTags lists registered tags, which removal does not prune.
        tags = _ac_ok(port, "getTags", {})
        assert "audio" in tags and "mining" in tags


# ---------------------------------------------------------------------------
# R3.8 Media handling actions
# ---------------------------------------------------------------------------


@e2e_case("T1-R3.8-01", 1, "R3.8", "storeMediaFile (base64 data) + retrieveMediaFile")
def test_r3_8_store_and_retrieve_media(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        port = srv.ankiconnect_port
        raw = b"\x89PNG\r\n\x1a\npng-payload-test"
        b64 = base64.b64encode(raw).decode("ascii")
        fname = _ac_ok(port, "storeMediaFile", {"filename": "pic_1.png", "data": b64})
        assert fname == "pic_1.png"
        got_b64 = _ac_ok(port, "retrieveMediaFile", {"filename": "pic_1.png"})
        assert base64.b64decode(got_b64) == raw


@e2e_case("T1-R3.8-02", 1, "R3.8", "getMediaFilesNames with wildcard pattern & deleteMediaFile")
def test_r3_8_get_media_files_names_and_delete(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        port = srv.ankiconnect_port
        _ac_ok(port, "storeMediaFile", {"filename": "yomitan_a.mp3", "data": base64.b64encode(b"mp3a").decode("ascii")})
        _ac_ok(port, "storeMediaFile", {"filename": "yomitan_b.png", "data": base64.b64encode(b"pngb").decode("ascii")})
        assert _ac_ok(port, "deleteMediaFile", {"filename": "yomitan_b.png"}) is None
        names = _ac_ok(port, "getMediaFilesNames", {"pattern": "yomitan_*.mp3"})
        assert names == ["yomitan_a.mp3"]
        assert _ac_ok(port, "retrieveMediaFile", {"filename": "yomitan_b.png"}) is False


@e2e_case("T1-R3.8-03", 1, "R3.8", "addNote with audio & picture attachments")
def test_r3_8_add_note_audio_picture_attachments(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        _ensure_models(ctx, srv, [fixtures.default_lapis_notetype()])
        port = srv.ankiconnect_port
        audio_raw = b"ID3\x03\x00audio-clip"
        pic_raw = b"\x89PNG\r\n\x1a\npicture-clip"
        nid = _ac_ok(
            port,
            "addNote",
            {
                "note": {
                    "deckName": "Default",
                    "modelName": "Lapis",
                    "fields": {"Expression": "雨", "Glossary": "rain"},
                    "audio": [{"data": base64.b64encode(audio_raw).decode("ascii"), "filename": "ame.mp3", "fields": ["WordAudio"]}],
                    "picture": [{"data": base64.b64encode(pic_raw).decode("ascii"), "filename": "ame.png", "fields": ["Picture"]}],
                }
            },
        )
        info = _ac_ok(port, "notesInfo", {"notes": [nid]})[0]
        assert "[sound:ame.mp3]" in info["fields"]["WordAudio"]["value"]
        assert "ame.png" in info["fields"]["Picture"]["value"]
        assert base64.b64decode(_ac_ok(port, "retrieveMediaFile", {"filename": "ame.mp3"})) == audio_raw
        assert base64.b64decode(_ac_ok(port, "retrieveMediaFile", {"filename": "ame.png"})) == pic_raw


@e2e_case("T1-R3.8-04", 1, "R3.8", "skipHash MD5 deduplication skips placeholder media")
def test_r3_8_skip_hash_md5_dedup(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        port = srv.ankiconnect_port
        placeholder = b"silent-placeholder-audio"
        md5_hex = hashlib.md5(placeholder).hexdigest()
        b64 = base64.b64encode(placeholder).decode("ascii")
        _ac_ok(port, "storeMediaFile", {"filename": "skipped_placeholder.mp3", "data": b64, "skipHash": md5_hex})
        assert "skipped_placeholder.mp3" not in _ac_ok(port, "getMediaFilesNames", {"pattern": "skipped_*"})


@e2e_case("T1-R3.8-05", 1, "R3.8", "_-prefixed media filename GC protection")
def test_r3_8_underscore_media_gc_protection(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        port = srv.ankiconnect_port
        font_bytes = b"wOF2-test-font-bytes"
        _ac_ok(port, "storeMediaFile", {"filename": "_yomitan_font.woff2", "data": base64.b64encode(font_bytes).decode("ascii")})
        assert "_yomitan_font.woff2" in _ac_ok(port, "getMediaFilesNames", {"pattern": "_yomitan_*"})
        got = _ac_ok(port, "retrieveMediaFile", {"filename": "_yomitan_font.woff2"})
        assert base64.b64decode(got) == font_bytes


# ---------------------------------------------------------------------------
# R3.9 multi, UI stubs & offline diff tests
# ---------------------------------------------------------------------------


@e2e_case("T1-R3.9-01", 1, "R3.9", "multi sequential batching (createDeck -> storeMediaFile -> addNote)")
def test_r3_9_multi_sequential_batching(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        _ensure_models(ctx, srv, [fixtures.default_basic_notetype()])
        port = srv.ankiconnect_port
        res = _ac_ok(
            port,
            "multi",
            {
                "actions": [
                    {"action": "createDeck", "version": 6, "params": {"deck": "MultiDeck"}},
                    {"action": "storeMediaFile", "version": 6, "params": {"filename": "multi.mp3", "data": base64.b64encode(b"multi").decode("ascii")}},
                    {
                        "action": "addNote",
                        "version": 6,
                        "params": {
                            "note": {
                                "deckName": "MultiDeck",
                                "modelName": "Basic",
                                "fields": {"Front": "マルチ[sound:multi.mp3]", "Back": "multi"},
                            }
                        },
                    },
                ]
            },
        )
        assert len(res) == 3
        deck_res, media_res, note_res = res
        deck_id = deck_res["result"] if isinstance(deck_res, dict) else deck_res
        media_name = media_res["result"] if isinstance(media_res, dict) else media_res
        note_id = note_res["result"] if isinstance(note_res, dict) else note_res
        assert isinstance(deck_id, int)
        assert media_name == "multi.mp3"
        assert isinstance(note_id, int)


@e2e_case("T1-R3.9-02", 1, "R3.9", "guiBrowse returns matching card IDs without crashing headless server")
def test_r3_9_gui_browse(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        _ensure_models(ctx, srv, [fixtures.default_basic_notetype()])
        port = srv.ankiconnect_port
        nid = _ac_ok(port, "addNote", {"note": {"deckName": "Default", "modelName": "Basic", "fields": {"Front": "検索", "Back": "search"}}})
        cids = _ac_ok(port, "guiBrowse", {"query": "deck:Default"})
        assert isinstance(cids, list) and len(cids) >= 1
        expected_cids = _ac_ok(port, "findCards", {"query": f"nid:{nid}"})
        assert expected_cids[0] in cids


@e2e_case("T1-R3.9-03", 1, "R3.9", "guiAddCards & sync UI/trigger stubs")
def test_r3_9_gui_add_cards_and_sync_stubs(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        _ensure_models(ctx, srv, [fixtures.default_basic_notetype()])
        port = srv.ankiconnect_port
        nid = _ac_ok(
            port,
            "guiAddCards",
            {"note": {"deckName": "Default", "modelName": "Basic", "fields": {"Front": "追加", "Back": "add"}}},
        )
        assert isinstance(nid, int) or nid is None
        st, _, body = http_client.ankiconnect_post("127.0.0.1", port, "sync", {})
        assert st == 200 and isinstance(body, dict) and "result" in body and "error" in body


@e2e_case("T1-R3.9-04", 1, "R3.9", "Yomitan differential corpus replay (lookup -> multi -> addNote -> notesInfo)")
def test_r3_9_yomitan_corpus_replay(ctx: E2EContext) -> None:
    corpus = json.loads((ctx.e2e_root / "fixtures" / "ankiconnect" / "yomitan_corpus.json").read_text("utf-8"))
    with _server(ctx) as srv:
        _ensure_models(ctx, srv, [fixtures.default_lapis_notetype()])
        port = srv.ankiconnect_port
        for step in corpus["steps"]:
            if step.get("method") == "OPTIONS":
                st, hdrs, _ = http_client.ankiconnect_options("127.0.0.1", port, origin=step["origin"], request_pna=step.get("request_pna", True))
                assert st in (200, 204)
                if step.get("expect_cors_pna"):
                    oracles.assert_cors_pna_headers(hdrs, expected_origin=step["origin"])
                continue

            st, _, body = http_client.ankiconnect_post(
                "127.0.0.1",
                port,
                step["action"],
                step.get("params"),
                version=step.get("version", 6),
                origin=corpus["origin"],
            )
            if step["expect_ok"]:
                res = oracles.assert_ankiconnect_ok(st, body)
                if "expect_result_equals" in step:
                    assert res == step["expect_result_equals"], f"step {step['id']}: {res!r}"
                if "expect_result_fields" in step:
                    for k, v in step["expect_result_fields"].items():
                        assert res[k] == v
                if step.get("expect_result_type") == "int":
                    assert isinstance(res, int)
                if "expect_contains" in step:
                    for item in step["expect_contains"]:
                        assert item in res
                if "expect_multi_len" in step:
                    assert len(res) == step["expect_multi_len"]
                if "expect_min_len" in step:
                    assert len(res) >= step["expect_min_len"]
            else:
                oracles.assert_ankiconnect_error(st, body, expected_substr=step.get("expect_error_substr"))


@e2e_case("T1-R3.9-05", 1, "R3.9", "Hoshi Reader differential corpus replay (Lapis mining payload)")
def test_r3_9_hoshi_reader_corpus_replay(ctx: E2EContext) -> None:
    corpus = json.loads((ctx.e2e_root / "fixtures" / "ankiconnect" / "hoshi_reader_corpus.json").read_text("utf-8"))
    with _server(ctx) as srv:
        _ensure_models(ctx, srv, [fixtures.default_lapis_notetype()])
        port = srv.ankiconnect_port
        origin = corpus["origin"]
        _ac_ok(port, "createDeck", {"deck": corpus["child_deck"]}, origin=origin)

        added_ids: List[int] = []
        for item in corpus["notes"]:
            nid = _ac_ok(
                port,
                "addNote",
                {
                    "note": {
                        "deckName": corpus["child_deck"],
                        "modelName": corpus["model_name"],
                        "fields": {
                            "Expression": item["Expression"],
                            "ExpressionReading": item["ExpressionReading"],
                            "ExpressionFurigana": item["ExpressionFurigana"],
                            "Sentence": item["Sentence"],
                            "Glossary": item["Glossary"],
                        },
                        "tags": item["tags"],
                        "audio": [{"data": item["word_audio_b64"], "filename": item["word_audio_name"], "fields": ["WordAudio"]}],
                        "picture": [{"data": item["picture_b64"], "filename": item["picture_name"], "fields": ["Picture"]}],
                    }
                },
                origin=origin,
            )
            added_ids.append(int(nid))

        infos = _ac_ok(port, "notesInfo", {"notes": added_ids}, origin=origin)
        assert len(infos) == len(corpus["notes"])
        first_word = corpus["notes"][0]["Expression"]
        for chk in corpus["duplicate_scope_checks"]:
            res = _ac_ok(
                port,
                "canAddNotes",
                {
                    "notes": [
                        {
                            "deckName": chk["deckName"],
                            "modelName": corpus["model_name"],
                            "fields": {"Expression": first_word, "Glossary": "dup"},
                            "options": {
                                "allowDuplicate": False,
                                "duplicateScope": "deck",
                                "duplicateScopeOptions": {"checkChildren": chk["checkChildren"]},
                            },
                        }
                    ]
                },
                origin=origin,
            )
            assert res == [chk["expect_can_add"]], chk["desc"]
