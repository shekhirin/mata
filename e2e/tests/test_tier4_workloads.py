"""Tier 4 E2E Tests: 10 Real-World Multi-Feature Application Workloads (T4-01 .. T4-10)."""

from __future__ import annotations

import base64
import hashlib
import json
from pathlib import Path
import re
import sqlite3
import sys

from e2e.lib import driver_client, fixtures, http_client, oracles, process
from e2e.lib.runner import E2EContext, e2e_case
from e2e.tests.test_tier3_pairs import (
    BASE_CLOCK_MS,
    DAY_MS,
    _build_msync_zip,
    _col_paths,
    _core,
    _metal,
    _reference_bundle,
    _resolve_rwkv_weights,
    _sched,
    _seed_lapis_server_via_sync,
    _sync_client_with_server,
    _unpack_msync_zip,
)


@e2e_case(
    case_id="T4-01",
    tier=4,
    feature="R3.9",
    features=("R1.2", "R3.1", "R3.2", "R3.3", "R3.4", "R3.5", "R3.6", "R3.7", "R3.8", "R3.9", "R4.9"),
    desc="Yomitan Browser Mining Workflow (CORS/PNA -> permission -> multi -> skipHash -> GC -> Schema v18)",
)
def test_t4_01_yomitan_browser_mining_workflow(ctx: E2EContext) -> None:
    yomitan = json.loads(
        (ctx.e2e_root / "fixtures" / "ankiconnect" / "yomitan_corpus.json").read_text("utf-8")
    )
    origin = yomitan["origin"]
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")

    with process.MataServerHandle(
        data_dir, log_dir, enable_ankiconnect=True, ankiconnect_user="yomitan_user"
    ) as srv:
        _seed_lapis_server_via_sync(ctx, srv, "yomitan_user", "yomitan-pw")
        port = srv.ankiconnect_port
        assert port is not None

        # Store a '_' GC-protected media asset and test matching skipHash deduplication.
        gc_protected = b"woff2-dummy-font-bytes"
        st, _, b = http_client.ankiconnect_post(
            "127.0.0.1",
            port,
            "storeMediaFile",
            {
                "filename": "_yomitan_font.woff2",
                "data": base64.b64encode(gc_protected).decode("ascii"),
            },
            origin=origin,
        )
        oracles.assert_ankiconnect_ok(st, b)

        skip_raw = b"placeholder-audio-to-skip"
        skip_md5 = hashlib.md5(skip_raw).hexdigest()
        st, _, b = http_client.ankiconnect_post(
            "127.0.0.1",
            port,
            "storeMediaFile",
            {
                "filename": "should_be_skipped.mp3",
                "data": base64.b64encode(skip_raw).decode("ascii"),
                "skipHash": skip_md5,
            },
            origin=origin,
        )
        oracles.assert_ankiconnect_ok(st, b)
        st, _, ret_skipped = http_client.ankiconnect_post(
            "127.0.0.1",
            port,
            "retrieveMediaFile",
            {"filename": "should_be_skipped.mp3"},
            origin=origin,
        )
        assert oracles.assert_ankiconnect_ok(st, ret_skipped) is False

        # Replay every step of the committed Yomitan offline corpus.
        for step in yomitan["steps"]:
            if step.get("method") == "OPTIONS":
                opt_st, opt_hdrs, _ = http_client.ankiconnect_options(
                    "127.0.0.1",
                    port,
                    origin=step["origin"],
                    request_pna=bool(step.get("request_pna", True)),
                )
                assert opt_st in (200, 204)
                oracles.assert_cors_pna_headers(opt_hdrs, expected_origin=step["origin"])
                continue

            st, _, resp = http_client.ankiconnect_post(
                "127.0.0.1",
                port,
                step["action"],
                step.get("params"),
                version=step.get("version", 6),
                origin=origin,
                include_params_when_none=("params" in step and step["params"] is None),
            )
            if not step.get("expect_ok", True):
                oracles.assert_ankiconnect_error(
                    st, resp, expected_substr=step.get("expect_error_substr")
                )
                continue

            res = oracles.assert_ankiconnect_ok(st, resp)
            if "expect_result_equals" in step:
                assert res == step["expect_result_equals"], f"step {step['id']}: {res!r}"
            if "expect_result_fields" in step:
                for k, v in step["expect_result_fields"].items():
                    assert res.get(k) == v, f"step {step['id']} field {k}: {res!r}"
            if step.get("expect_result_type") == "int":
                assert isinstance(res, int) and res > 0
            if "expect_contains" in step:
                for item in step["expect_contains"]:
                    assert item in res, f"step {step['id']} missing {item!r} in {res!r}"
            if "expect_multi_len" in step:
                assert len(res) == step["expect_multi_len"]
            if "expect_min_len" in step:
                assert len(res) >= step["expect_min_len"]

        # Verify media files persisted and '_' protected file intact.
        st, _, font_b = http_client.ankiconnect_post(
            "127.0.0.1", port, "retrieveMediaFile", {"filename": "_yomitan_font.woff2"}
        )
        assert base64.b64decode(oracles.assert_ankiconnect_ok(st, font_b)) == gc_protected
        st, _, aud_b = http_client.ankiconnect_post(
            "127.0.0.1", port, "retrieveMediaFile", {"filename": "yomitan_toshokan.mp3"}
        )
        assert base64.b64decode(oracles.assert_ankiconnect_ok(st, aud_b)) != b""

        # Download server SQLite and verify Schema v18 purity.
        sync = http_client.SyncHttpClient(
            "127.0.0.1",
            srv.sync_port,
            compress_fn=driver_client.zstd_compress,
            decompress_fn=driver_client.zstd_decompress,
        )
        srv.ensure_user("yomitan_user", "yomitan-pw")
        assert sync.host_key("yomitan_user", "yomitan-pw")[0] == 200
        dl_st, dl_bytes = sync.download()
        assert dl_st == 200
        dl_db = ctx.temp_path("yomitan_final.sqlite")
        dl_db.write_bytes(dl_bytes)
        summary = oracles.assert_schema_v18_pure(dl_db, require_defaults=True)
        assert summary["notes"] >= 3


@e2e_case(
    case_id="T4-02",
    tier=4,
    feature="R3.6",
    features=("R1.7", "R3.1", "R3.2", "R3.3", "R3.4", "R3.5", "R3.6", "R3.7", "R3.8", "R4.9"),
    desc="Hoshi Reader EPUB Mining Workflow (10 Lapis notes, 20 media files, checkChildren, SHA-1 csum)",
)
def test_t4_02_hoshi_reader_epub_mining_workflow(ctx: E2EContext) -> None:
    hoshi = json.loads(
        (ctx.e2e_root / "fixtures" / "ankiconnect" / "hoshi_reader_corpus.json").read_text("utf-8")
    )
    origin = hoshi["origin"]
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")

    with process.MataServerHandle(
        data_dir, log_dir, enable_ankiconnect=True, ankiconnect_user="hoshi_user"
    ) as srv:
        _seed_lapis_server_via_sync(ctx, srv, "hoshi_user", "hoshi-pw")
        port = srv.ankiconnect_port
        assert port is not None

        for step_action, params in (
            ("version", {}),
            ("deckNames", {}),
            ("modelNames", {}),
            ("modelFieldNames", {"modelName": hoshi["model_name"]}),
            ("createDeck", {"deck": hoshi["parent_deck"]}),
            ("createDeck", {"deck": hoshi["child_deck"]}),
        ):
            st, _, b = http_client.ankiconnect_post(
                "127.0.0.1", port, step_action, params, origin=origin
            )
            oracles.assert_ankiconnect_ok(st, b)

        # Build 10 Lapis notes (2 from hoshi_reader_corpus.json + 8 synthetic EPUB mining notes).
        mining_notes = list(hoshi["notes"])
        for idx in range(2, 10):
            word = f"小説語{idx}"
            mining_notes.append(
                {
                    "Expression": word,
                    "ExpressionReading": f"しょうせつご{idx}",
                    "ExpressionFurigana": f"小[しょう]説[せつ]語[ご]{idx}",
                    "Sentence": f"第{idx}章で{word}を見つけた。",
                    "Glossary": f"epub glossary entry {idx}",
                    "tags": ["hoshi-reader", "novel", f"ch{idx}"],
                    "word_audio_b64": base64.b64encode(f"ID3hoshi{idx}".encode()).decode("ascii"),
                    "word_audio_name": f"hoshi_word_{idx:02d}.mp3",
                    "picture_b64": hoshi["notes"][0]["picture_b64"],
                    # The corpus notes already use hoshi_cover_01/02; reusing 02
                    # would overwrite it (AnkiConnect media defaults to
                    # deleteExisting=true), leaving 19 files instead of 20.
                    "picture_name": f"hoshi_cover_{idx + 1:02d}.png",
                }
            )

        mined_ids = []
        for item in mining_notes:
            st, _, add_b = http_client.ankiconnect_post(
                "127.0.0.1",
                port,
                "addNote",
                {
                    "note": {
                        "deckName": hoshi["child_deck"],
                        "modelName": hoshi["model_name"],
                        "fields": {
                            "Expression": item["Expression"],
                            "ExpressionReading": item["ExpressionReading"],
                            "ExpressionFurigana": item["ExpressionFurigana"],
                            "Sentence": item["Sentence"],
                            "Glossary": item["Glossary"],
                        },
                        "tags": item["tags"],
                        "audio": [
                            {
                                "data": item["word_audio_b64"],
                                "filename": item["word_audio_name"],
                                "fields": ["WordAudio"],
                            }
                        ],
                        "picture": [
                            {
                                "data": item["picture_b64"],
                                "filename": item["picture_name"],
                                "fields": ["Picture"],
                            }
                        ],
                    }
                },
                origin=origin,
            )
            mined_ids.append(oracles.assert_ankiconnect_ok(st, add_b))
        assert len(mined_ids) == 10

        # Duplicate scope checks on parent deck with checkChildren true vs false.
        probe_expr = hoshi["notes"][0]["Expression"]
        for chk in hoshi["duplicate_scope_checks"]:
            st, _, can_b = http_client.ankiconnect_post(
                "127.0.0.1",
                port,
                "canAddNotes",
                {
                    "notes": [
                        {
                            "deckName": chk["deckName"],
                            "modelName": hoshi["model_name"],
                            "fields": {"Expression": probe_expr, "Glossary": "dup probe"},
                            "options": {
                                "allowDuplicate": False,
                                "duplicateScope": "deck",
                                "duplicateScopeOptions": {
                                    "deckName": chk["deckName"],
                                    "checkChildren": chk["checkChildren"],
                                },
                            },
                        }
                    ]
                },
                origin=origin,
            )
            assert oracles.assert_ankiconnect_ok(st, can_b) == [chk["expect_can_add"]], chk["desc"]

        # Second mining pass against child deck must reject duplicates cleanly.
        st, _, dup_b = http_client.ankiconnect_post(
            "127.0.0.1",
            port,
            "addNote",
            {
                "note": {
                    "deckName": hoshi["child_deck"],
                    "modelName": hoshi["model_name"],
                    "fields": {"Expression": probe_expr, "Glossary": "duplicate"},
                    "options": {"allowDuplicate": False, "duplicateScope": "deck"},
                }
            },
            origin=origin,
        )
        oracles.assert_ankiconnect_error(st, dup_b, expected_substr="duplicate")

        # Verify notesInfo + 20 media files + SQLite SHA-1 csum.
        st, _, info_b = http_client.ankiconnect_post(
            "127.0.0.1", port, "notesInfo", {"notes": mined_ids}, origin=origin
        )
        infos = oracles.assert_ankiconnect_ok(st, info_b)
        assert len(infos) == 10
        st, _, media_names_b = http_client.ankiconnect_post(
            "127.0.0.1", port, "getMediaFilesNames", {"pattern": "hoshi_*"}, origin=origin
        )
        assert len(oracles.assert_ankiconnect_ok(st, media_names_b)) == 20

        sync = http_client.SyncHttpClient(
            "127.0.0.1",
            srv.sync_port,
            compress_fn=driver_client.zstd_compress,
            decompress_fn=driver_client.zstd_decompress,
        )
        srv.ensure_user("hoshi_user", "hoshi-pw")
        assert sync.host_key("hoshi_user", "hoshi-pw")[0] == 200
        dl_st, dl_bytes = sync.download()
        assert dl_st == 200
        dl_db = ctx.temp_path("hoshi.sqlite")
        dl_db.write_bytes(dl_bytes)
        oracles.assert_schema_v18_pure(dl_db, require_defaults=True)
        conn = oracles.open_sqlite_readonly(dl_db)
        try:
            for item in mining_notes:
                row = conn.execute(
                    "SELECT csum FROM notes WHERE sfld = ?", (item["Expression"],)
                ).fetchone()
                assert row is not None
                assert row[0] == oracles.compute_anki_csum(item["Expression"])
        finally:
            conn.close()


@e2e_case(
    case_id="T4-03",
    tier=4,
    feature="R1.12",
    features=("R1.1", "R1.2", "R1.3", "R1.4", "R1.5", "R1.6", "R1.7", "R1.8", "R1.12"),
    desc="Kaishi 1.5k (anki21) + Lapis (anki21b v3) Import, Search, and Template Rendering",
)
def test_t4_03_kaishi_lapis_import_search_render(ctx: E2EContext) -> None:
    kaishi_media = {
        "kaishi_taberu.mp3": b"ID3\x03\x00kaishi-taberu",
        "kaishi_nomu.mp3": b"ID3\x03\x00kaishi-nomu",
        "kaishi_bread.png": b"\x89PNG\r\n\x1a\nkaishi-bread",
    }
    lapis_media = {
        "lapis_dokusho.mp3": b"ID3\x03\x00lapis-dokusho",
        "lapis_cafe.webp": b"RIFF\x00\x00\x00\x00WEBPcafe",
    }

    kaishi_apkg = fixtures.build_apkg_bytes(
        ctx.work_dir,
        fmt="anki21",
        seed=40031,
        clock_ms=BASE_CLOCK_MS,
        media_files=kaishi_media,
        sparse_media_keys=True,
        decks=[(1, "Default"), (1700000000101, "Japanese::Kaishi")],
        notetypes=[fixtures.default_kaishi_notetype()],
        notes=[
            {
                "deck_id": 1700000000101,
                "notetype_id": fixtures.default_kaishi_notetype()["id"],
                "fields": item["fields"],
                "tags": item["tags"],
            }
            for item in fixtures.sample_japanese_notes("kaishi")
        ],
    )
    lapis_apkg = fixtures.build_apkg_bytes(
        ctx.work_dir,
        fmt="anki21b",
        seed=40032,
        clock_ms=BASE_CLOCK_MS + 100_000,
        media_files=lapis_media,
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

    k_path = ctx.temp_path("kaishi.apkg")
    l_path = ctx.temp_path("lapis.apkg")
    k_path.write_bytes(kaishi_apkg)
    l_path.write_bytes(lapis_apkg)

    anki_db, sidecar_db, media_dir = _col_paths(ctx)
    _core(
        "core-import-apkg",
        {
            "apkg_path": str(k_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
            "clock_ms": BASE_CLOCK_MS,
        },
    )
    _core(
        "core-import-apkg",
        {
            "apkg_path": str(l_path),
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
            "clock_ms": BASE_CLOCK_MS + 1000,
        },
    )

    summary = oracles.assert_schema_v18_pure(anki_db, require_defaults=True)
    assert summary["notes"] == 5
    assert summary["cards"] == 5
    oracles.assert_sidecar_isolated(anki_db, sidecar_db)

    all_media = dict(kaishi_media)
    all_media.update(lapis_media)
    for fname, expected in all_media.items():
        got_hex = _core(
            "core-media-store",
            {"op": "fs_get", "media_dir": str(media_dir), "filename": fname},
        )["bytes_hex"]
        assert bytes.fromhex(got_hex) == expected

    # Review one note to ivl=14 and suspend another to test complex boolean search.
    q_taberu = _core(
        "core-search",
        {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "query": "食べる"},
    )
    taberu_cid = q_taberu["card_ids"][0]
    _core(
        "core-review-undo",
        {
            "op": "commit_review",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "review": {
                "card_id": taberu_cid,
                "now_epoch_ms": BASE_CLOCK_MS + 2000,
                "ease": 4,
                "rev_type": 0,
                "time_ms": 1100,
                "next_card_type": 2,
                "next_queue": 2,
                "next_due": 14,
                "next_ivl": 14,
                "next_factor": 2650,
                "next_reps": 1,
                "next_lapses": 0,
                "next_left": 0,
            },
        },
    )

    search_res = _core(
        "core-search",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "query": "deck:Japanese* (is:new OR prop:ivl>=7) -is:suspended re:^食",
        },
    )
    assert search_res["card_ids"] == [taberu_cid]

    # Render furigana and cloze templates.
    furi_rendered = _core(
        "core-crud-note",
        {
            "op": "render_template",
            "template": "{{furigana:ExpressionFurigana}}",
            "fields": {"ExpressionFurigana": "読[どく]書[しょ]"},
            "tags": ["Lapis"],
        },
    )["rendered"]
    assert "<ruby><rb>読</rb><rt>どく</rt></ruby><ruby><rb>書</rb><rt>しょ</rt></ruby>" in furi_rendered

    cloze_rendered = _core(
        "core-crud-note",
        {
            "op": "render_template",
            "template": "{{cloze:Text}}",
            "fields": {"Text": "毎日{{c1::図書館::place}}で勉強する。"},
            "tags": ["Cloze"],
            "cloze_ord": 1,
        },
    )["rendered"]
    assert "[place]" in cloze_rendered or "cloze" in cloze_rendered


@e2e_case(
    case_id="T4-04",
    tier=4,
    feature="R2.4",
    features=("R1.6", "R1.10", "R1.11", "R2.1", "R2.2", "R2.4", "R2.7", "R2.8"),
    desc="RWKV-Instant Daily Review Session (500 cards, Tiny-model Metal parity, 20 reviews, 3-step LIFO undo)", requires=("metal",))
def test_t4_04_rwkv_instant_daily_review_and_lifo_undo(ctx: E2EContext) -> None:
    weights_path = _resolve_rwkv_weights(ctx, "T24")
    anki_db, sidecar_db, _ = _col_paths(ctx)

    notetype = fixtures.default_basic_notetype()
    notes_spec = [
        {
            "deck_id": 1,
            "notetype_id": notetype["id"],
            "fields": [f"単語_{i:04d}", f"meaning_{i:04d}"],
            "tags": ["daily500"],
            "card_type": 2 if i % 2 == 0 else 0,
            "queue": 2 if i % 2 == 0 else 0,
            "due": (i % 15) + 1,
            "ivl": (i % 20) + 1 if i % 2 == 0 else 0,
            "factor": 2500 if i % 2 == 0 else 0,
            "reps": 2 if i % 2 == 0 else 0,
        }
        for i in range(500)
    ]
    fixtures.build_schema_v18_sqlite_bytes(
        anki_db,
        seed=4004,
        clock_ms=BASE_CLOCK_MS,
        notetypes=[notetype],
        notes=notes_spec,
    )
    _core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "clock_ms": BASE_CLOCK_MS})

    conn = oracles.open_sqlite_readonly(anki_db)
    try:
        all_cids = [r[0] for r in conn.execute("SELECT id FROM cards ORDER BY id ASC").fetchall()]
    finally:
        conn.close()
    assert len(all_cids) == 500

    ranked_res = _sched(
        "sched-instant-rank",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            **weights_path,
            "candidate_card_ids": all_cids,
            "now_epoch_ms": BASE_CLOCK_MS + 5 * DAY_MS,
        },
    )
    ranked = ranked_res["ranked"]
    assert len(ranked) == 500
    rs = [item["retrievability"] for item in ranked]
    assert all(0.0 <= r <= 1.0 for r in rs)
    assert rs == sorted(rs), "RWKV-Instant must order strictly by ascending retrievability"

    # Verify Metal vs CPU parity on the 500-card batch.
    parity = _metal(
        "sched-metal-parity",
        {
            **weights_path,
            "card_ids": all_cids,
            "elapsed_days": [float((i % 15) + 1) for i in range(500)],
            "tolerance": 1e-3,
        },
    )
    assert parity.get("within_tolerance") is True

    # Review top 20 cards, saving pre-review snapshots for the last 3 to assert exact LIFO undo.
    top20 = [item["card_id"] for item in ranked[:20]]
    pre_last3: list[tuple[int, dict, dict]] = []
    ratings = [1, 3, 4]
    for idx, cid in enumerate(top20):
        if idx >= 17:
            card_snap = _core(
                "core-crud-note",
                {"op": "get_card", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "card_id": cid},
            )
            state_snap = _core(
                "core-sidecar",
                {"op": "get_rwkv_state", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "scope_kind": 1, "scope_id": cid},
            )
            pre_last3.append((cid, card_snap, state_snap))

        ease = ratings[idx % 3]
        now_ms = BASE_CLOCK_MS + 5 * DAY_MS + idx * 2000
        _core(
            "core-review-undo",
            {
                "op": "commit_review",
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                "review": {
                    "card_id": cid,
                    "now_epoch_ms": now_ms,
                    "ease": ease,
                    "rev_type": 0,
                    "time_ms": 1500 + idx * 50,
                    "next_card_type": 3 if ease == 1 else 2,
                    "next_queue": 1 if ease == 1 else 2,
                    "next_due": (now_ms // 1000) + 600 if ease == 1 else 10 + ease,
                    "next_ivl": 1 if ease == 1 else 5 + ease,
                    "next_factor": 2300 if ease == 1 else 2500,
                    "next_reps": 1,
                    "next_lapses": 1 if ease == 1 else 0,
                    "next_left": 1001 if ease == 1 else 0,
                },
                "rwkv_state": {
                    "scope_kind": 1,
                    "scope_id": cid,
                    "model_hash": "t24-daily",
                    "last_revlog_id": now_ms,
                    "state_blob_hex": f"{idx:02x}" * 32,
                },
            },
        )

    # Undo last 3 in strict LIFO order and verify exact card & sidecar restoration.
    for cid, expected_card, expected_state in reversed(pre_last3):
        undo_res = _core(
            "core-review-undo",
            {"op": "undo_last_review", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)},
        )
        assert undo_res["restored_card"]["id"] == cid
        got_card = _core(
            "core-crud-note",
            {"op": "get_card", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "card_id": cid},
        )
        assert got_card["reps"] == expected_card["reps"]
        assert got_card["ivl"] == expected_card["ivl"]
        assert got_card["due"] == expected_card["due"]
        got_state = _core(
            "core-sidecar",
            {"op": "get_rwkv_state", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "scope_kind": 1, "scope_id": cid},
        )
        assert got_state["found"] == expected_state["found"]

    # Re-review undone card with Hard (ease=2).
    re_cid = pre_last3[0][0]
    _core(
        "core-review-undo",
        {
            "op": "commit_review",
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "review": {
                "card_id": re_cid,
                "now_epoch_ms": BASE_CLOCK_MS + 5 * DAY_MS + 100_000,
                "ease": 2,
                "rev_type": 0,
                "time_ms": 2200,
                "next_card_type": 2,
                "next_queue": 2,
                "next_due": 7,
                "next_ivl": 2,
                "next_factor": 2350,
                "next_reps": 1,
                "next_lapses": 0,
                "next_left": 0,
            },
        },
    )
    oracles.assert_schema_v18_pure(anki_db, require_defaults=True)
    oracles.assert_sidecar_isolated(anki_db, sidecar_db)


@e2e_case(
    case_id="T4-05",
    tier=4,
    feature="R4.5",
    features=("R1.9", "R2.4", "R3.5", "R4.1", "R4.2", "R4.3", "R4.4", "R4.5", "R4.6", "R4.7", "R4.8", "R4.9"),
    desc="Multi-Device Bidirectional Sync v11 + Media Sync (Mac + iOS + isolated multi-user)",
)
def test_t4_05_multi_device_bidirectional_sync_and_media(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(
        data_dir, log_dir, enable_ankiconnect=True, ankiconnect_user="alice"
    ) as srv:
        # Device 1 (MataMac) imports base collection and adds notes + media.
        mac_anki, mac_side, mac_media = _col_paths(ctx, "mac")
        ios_anki, ios_side, ios_media = _col_paths(ctx, "ios")
        apkg = fixtures.build_apkg_bytes(
            ctx.work_dir,
            fmt="anki21b",
            seed=4005,
            # Stamp the base collection at the scenario's start; the builder's
            # seed-derived default (BASE + 4005 s) would make every device edit
            # below older than the notes it edits, so sync would rightly drop them.
            clock_ms=BASE_CLOCK_MS,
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
        apkg_path = ctx.temp_path("base.apkg")
        apkg_path.write_bytes(apkg)
        _core(
            "core-import-apkg",
            {
                "apkg_path": str(apkg_path),
                "anki_db_path": str(mac_anki),
                "sidecar_db_path": str(mac_side),
                "media_dir": str(mac_media),
                "clock_ms": BASE_CLOCK_MS,
            },
        )
        mac_audio = b"ID3\x03\x00mac-audio-bytes"
        _core(
            "core-media-store",
            {"op": "fs_put", "media_dir": str(mac_media), "filename": "mac_audio.mp3", "bytes_hex": mac_audio.hex()},
        )

        # Full upload from Mac + msync upload; Bob uploads isolated data.
        c_mac = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        c_ios = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        c_bob = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("alice", "alice-pw")
        assert c_mac.host_key("alice", "alice-pw")[0] == 200
        assert c_ios.host_key("alice", "alice-pw")[0] == 200
        srv.ensure_user("bob", "bob-pw")
        assert c_bob.host_key("bob", "bob-pw")[0] == 200

        mac_sqlite_exp = ctx.temp_path("mac_upload.sqlite")
        _core(
            "core-sync-delta",
            {"op": "export_sqlite", "anki_db_path": str(mac_anki), "sidecar_db_path": str(mac_side), "out_sqlite_path": str(mac_sqlite_exp)},
        )
        assert c_mac.upload(mac_sqlite_exp.read_bytes())[0] == 200
        assert c_mac.msync_begin()[0] == 200
        assert c_mac.msync_upload_changes(_build_msync_zip({"mac_audio.mp3": mac_audio}))[0] == 200

        # Bob uploads private media to confirm zero cross-user leakage.
        assert c_bob.msync_begin()[0] == 200
        assert c_bob.msync_upload_changes(_build_msync_zip({"bob_secret.mp3": b"ID3bobSecret"}))[0] == 200

        # Device 2 (MataIOS) downloads full collection & media.
        dl_st, dl_bytes = c_ios.download()
        assert dl_st == 200
        ios_dl_path = ctx.temp_path("ios_init.sqlite")
        ios_dl_path.write_bytes(dl_bytes)
        _core("core-init-open", {"anki_db_path": str(ios_anki), "sidecar_db_path": str(ios_side), "clock_ms": BASE_CLOCK_MS})
        _core(
            "core-sync-delta",
            {"op": "replace_sqlite", "anki_db_path": str(ios_anki), "sidecar_db_path": str(ios_side), "in_sqlite_path": str(ios_dl_path)},
        )
        assert c_ios.msync_begin()[0] == 200
        _, ios_dl_zip = c_ios.msync_download_files(["mac_audio.mp3"])
        unpacked_ios = _unpack_msync_zip(ios_dl_zip)
        assert unpacked_ios["mac_audio.mp3"] == mac_audio
        assert "bob_secret.mp3" not in unpacked_ios
        _core(
            "core-media-store",
            {"op": "fs_put", "media_dir": str(ios_media), "filename": "mac_audio.mp3", "bytes_hex": mac_audio.hex()},
        )

        # Concurrent edits: Mac mines a new note & reviews note 1; iOS edits note 2 (newer mod) & adds media.
        lapis_nt_id = fixtures.default_lapis_notetype()["id"]
        mac_found = _core("core-search", {"anki_db_path": str(mac_anki), "sidecar_db_path": str(mac_side), "query": "読書"})
        mac_nid1 = mac_found["note_ids"][0]
        mac_cid1 = mac_found["card_ids"][0]
        ios_found = _core("core-search", {"anki_db_path": str(ios_anki), "sidecar_db_path": str(ios_side), "query": "曖昧"})
        ios_nid2 = ios_found["note_ids"][0]

        _core(
            "core-crud-note",
            {
                "op": "add_note",
                "anki_db_path": str(mac_anki),
                "sidecar_db_path": str(mac_side),
                "deck_id": 1700000000202,
                "notetype_id": lapis_nt_id,
                "fields": ["Mac新語", "まくしんご", "", "例文", "", "", "", "mac mined"],
                "tags": ["mac"],
                "allow_duplicate": False,
                "clock_ms": BASE_CLOCK_MS + 10_000,
                "rng_seed": 501,
            },
        )
        _core(
            "core-review-undo",
            {
                "op": "commit_review",
                "anki_db_path": str(mac_anki),
                "sidecar_db_path": str(mac_side),
                "review": {
                    "card_id": mac_cid1,
                    "now_epoch_ms": BASE_CLOCK_MS + 11_000,
                    "ease": 3,
                    "rev_type": 0,
                    "time_ms": 1400,
                    "next_card_type": 2,
                    "next_queue": 2,
                    "next_due": 3,
                    "next_ivl": 3,
                    "next_factor": 2500,
                    "next_reps": 1,
                    "next_lapses": 0,
                    "next_left": 0,
                },
            },
        )
        # Conflicting edit on note 1: Mac older mod, iOS newer mod on note 2 + new iOS note.
        n2_orig = _core("core-crud-note", {"op": "get_note", "anki_db_path": str(ios_anki), "sidecar_db_path": str(ios_side), "note_id": ios_nid2})
        new_f2 = list(n2_orig["fields"])
        new_f2[-1] = "vague; ambiguous (iOS latest edit)"
        _core(
            "core-crud-note",
            {
                "op": "update_note_fields",
                "anki_db_path": str(ios_anki),
                "sidecar_db_path": str(ios_side),
                "note_id": ios_nid2,
                "fields": new_f2,
                "clock_ms": BASE_CLOCK_MS + 20_000,
            },
        )
        ios_audio = b"ID3\x03\x00ios-audio-bytes"
        _core("core-media-store", {"op": "fs_put", "media_dir": str(ios_media), "filename": "ios_audio.mp3", "bytes_hex": ios_audio.hex()})

        # Sync Mac -> Server, iOS -> Server, Mac -> Server to converge.
        usn_m = _sync_client_with_server(c_mac, mac_anki, mac_side, since_usn=0, clock_ms=BASE_CLOCK_MS + 30_000)
        _sync_client_with_server(c_ios, ios_anki, ios_side, since_usn=0, clock_ms=BASE_CLOCK_MS + 31_000)
        _sync_client_with_server(c_mac, mac_anki, mac_side, since_usn=usn_m, clock_ms=BASE_CLOCK_MS + 32_000)

        assert c_ios.msync_begin()[0] == 200
        assert c_ios.msync_upload_changes(_build_msync_zip({"ios_audio.mp3": ios_audio}))[0] == 200
        assert c_mac.msync_begin()[0] == 200
        _, mac_dl_zip = c_mac.msync_download_files(["ios_audio.mp3"])
        mac_unpacked = _unpack_msync_zip(mac_dl_zip)
        assert mac_unpacked["ios_audio.mp3"] == ios_audio
        _core("core-media-store", {"op": "fs_put", "media_dir": str(mac_media), "filename": "ios_audio.mp3", "bytes_hex": ios_audio.hex()})

        san_mac = _core("core-sync-delta", {"op": "compute_sanity", "anki_db_path": str(mac_anki), "sidecar_db_path": str(mac_side)})
        san_ios = _core("core-sync-delta", {"op": "compute_sanity", "anki_db_path": str(ios_anki), "sidecar_db_path": str(ios_side)})
        assert san_mac["notes"] == san_ios["notes"] == 3
        assert san_mac["cards"] == san_ios["cards"] == 3
        assert san_mac["revlog"] == san_ios["revlog"] == 1

        mac_n2 = _core("core-crud-note", {"op": "get_note", "anki_db_path": str(mac_anki), "sidecar_db_path": str(mac_side), "note_id": ios_nid2})
        assert mac_n2["fields"][-1] == "vague; ambiguous (iOS latest edit)"
        oracles.assert_schema_v18_pure(mac_anki, require_defaults=True)
        oracles.assert_schema_v18_pure(ios_anki, require_defaults=True)


@e2e_case(
    case_id="T4-06",
    tier=4,
    feature="R4.6",
    features=("R4.5", "R4.6", "R4.9"),
    desc="Server Crash / Mid-Sync Abort & Restart Recovery without duplicates or lost notes",
)
def test_t4_06_server_crash_mid_sync_abort_restart_recovery(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("server_data")
    log_dir = ctx.make_subdir("server_logs")
    with process.MataServerHandle(data_dir, log_dir, enable_ankiconnect=False) as srv:
        a_anki, a_side, _ = _seed_lapis_server_via_sync(ctx, srv, "alice", "alice-pw")
        c1 = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("alice", "alice-pw")
        assert c1.host_key("alice", "alice-pw")[0] == 200
        _, pre_meta = c1.meta({"v": 11, "mod": BASE_CLOCK_MS, "scm": 0, "usn": 0, "ts": BASE_CLOCK_MS // 1000})
        pre_usn = pre_meta["usn"]

        # Add local note on Device 1.
        added = _core(
            "core-crud-note",
            {
                "op": "add_note",
                "anki_db_path": str(a_anki),
                "sidecar_db_path": str(a_side),
                "deck_id": 1700000000202,
                "notetype_id": fixtures.default_lapis_notetype()["id"],
                "fields": ["耐障害", "たいしょうがい", "", "障害回復テスト", "", "", "", "fault tolerance"],
                "tags": ["recovery"],
                "allow_duplicate": False,
                "clock_ms": BASE_CLOCK_MS + 5000,
            },
        )
        nid = added["note"]["id"]

        # Attempt 1: send applyChunk then explicit /sync/abort.
        assert c1.start({"usn": pre_usn})[0] == 200
        chunk_local = _core(
            "core-sync-delta",
            {"op": "extract_chunk", "anki_db_path": str(a_anki), "sidecar_db_path": str(a_side), "since_usn": pre_usn, "max_bytes": 4 * 1024 * 1024, "cursor": 0},
        )
        assert c1.apply_chunk(chunk_local)[0] == 200
        assert c1.abort()[0] == 200

        # Attempt 2: start + applyChunk then abruptly stop server before finish.
        assert c1.start({"usn": pre_usn})[0] == 200
        assert c1.apply_chunk(chunk_local)[0] == 200
        srv.stop()
        srv.start()

        # Verify server stayed at pre_usn before committed retry.
        c2 = http_client.SyncHttpClient(
            "127.0.0.1", srv.sync_port, compress_fn=driver_client.zstd_compress, decompress_fn=driver_client.zstd_decompress
        )
        srv.ensure_user("alice", "alice-pw")
        assert c2.host_key("alice", "alice-pw")[0] == 200
        _, mid_meta = c2.meta({"v": 11, "mod": BASE_CLOCK_MS + 6000, "scm": 0, "usn": pre_usn, "ts": (BASE_CLOCK_MS + 6000) // 1000})
        assert mid_meta["usn"] == pre_usn

        # Attempt 3: full clean retry commits note & advances USN.
        new_usn = _sync_client_with_server(c2, a_anki, a_side, since_usn=pre_usn, clock_ms=BASE_CLOCK_MS + 10_000)
        assert new_usn > pre_usn

        dl_st, dl_bytes = c2.download()
        assert dl_st == 200
        dl_db = ctx.temp_path("recovered_srv.sqlite")
        dl_db.write_bytes(dl_bytes)
        oracles.assert_schema_v18_pure(dl_db, require_defaults=True)
        conn = oracles.open_sqlite_readonly(dl_db)
        try:
            assert conn.execute("SELECT COUNT(*) FROM notes WHERE id = ?", (nid,)).fetchone()[0] == 1
        finally:
            conn.close()


@e2e_case(
    case_id="T4-07",
    tier=4,
    feature="R2.5",
    features=("R1.2", "R1.5", "R1.10", "R2.4", "R2.5", "R2.6"),
    desc="RWKV-Instant ranking, RWKV answers and externally committed FSRS answers (as from Anki) + .colpkg Export",
)
def test_t4_07_scheduler_mode_switching_and_colpkg_export(ctx: E2EContext) -> None:
    weights_path = _resolve_rwkv_weights(ctx, "F32")
    anki_db, sidecar_db, media_dir = _col_paths(ctx, "study")
    notetype = fixtures.default_basic_notetype()
    notes_spec = [
        {
            "deck_id": 1,
            "notetype_id": notetype["id"],
            "fields": [f"語彙_{i:02d}", f"vocab_{i:02d}"],
            "tags": ["mode-switch"],
        }
        for i in range(50)
    ]
    fixtures.build_schema_v18_sqlite_bytes(
        anki_db, seed=4007, clock_ms=BASE_CLOCK_MS, notetypes=[notetype], notes=notes_spec
    )
    _core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "clock_ms": BASE_CLOCK_MS})

    conn = oracles.open_sqlite_readonly(anki_db)
    try:
        card_ids = [r[0] for r in conn.execute("SELECT id FROM cards ORDER BY id ASC").fetchall()]
    finally:
        conn.close()
    assert len(card_ids) == 50

    # Days 1..4: RWKV-Instant
    for day in range(1, 5):
        now_ms = BASE_CLOCK_MS + day * DAY_MS
        ranked = _sched(
            "sched-instant-rank",
            {
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                **weights_path,
                "candidate_card_ids": card_ids,
                "now_epoch_ms": now_ms,
                "daily_cap": 10,
            },
        )["ranked"]
        for idx, item in enumerate(ranked):
            _core(
                "core-review-undo",
                {
                    "op": "commit_review",
                    "anki_db_path": str(anki_db),
                    "sidecar_db_path": str(sidecar_db),
                    "review": {
                        "card_id": item["card_id"],
                        "now_epoch_ms": now_ms + idx * 1000,
                        "ease": 3,
                        "rev_type": 0,
                        "time_ms": 1400,
                        "next_card_type": 2,
                        "next_queue": 2,
                        "next_due": day + 3,
                        "next_ivl": 3,
                        "next_factor": 2500,
                        "next_reps": 1,
                        "next_lapses": 0,
                        "next_left": 0,
                    },
                    "rwkv_state": {
                        "scope_kind": 1,
                        "scope_id": item["card_id"],
                        "model_hash": "instant-f32",
                        "last_revlog_id": now_ms + idx * 1000,
                        "state_blob_hex": f"{day:02x}" * 32,
                    },
                },
            )

    # Days 5..9: RWKV-Instant answers (target_retention=0.90)
    for idx, cid in enumerate(card_ids[:20]):
        _sched(
            "sched-review",
            {
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                **weights_path,
                "card_id": cid,
                "rating": 3 if idx % 4 else 4,
                "target_retention": 0.90,
                "now_epoch_ms": BASE_CLOCK_MS + (5 + (idx % 5)) * DAY_MS + idx * 1000,
            },
        )

    # Days 10..14: FSRS-5 fallback
    fsrs_trace = _sched(
        "sched-fsrs-schedule",
        {
            "steps": [
                {"rating": 3, "elapsed_days": 0.0},
                {"rating": 3, "elapsed_days": 3.0},
                {"rating": 4, "elapsed_days": 7.0},
            ],
            "desired_retention": 0.90,
        },
    )["trace"]
    fsrs_ivl = max(1, int(round(fsrs_trace[-1]["interval_days"])))
    for idx, cid in enumerate(card_ids[20:35]):
        _core(
            "core-review-undo",
            {
                "op": "commit_review",
                "anki_db_path": str(anki_db),
                "sidecar_db_path": str(sidecar_db),
                "review": {
                    "card_id": cid,
                    "now_epoch_ms": BASE_CLOCK_MS + 12 * DAY_MS + idx * 1000,
                    "ease": 4,
                    "rev_type": 1,
                    "time_ms": 1100,
                    "next_card_type": 2,
                    "next_queue": 2,
                    "next_due": 12 + fsrs_ivl,
                    "next_ivl": fsrs_ivl,
                    "next_factor": 2650,
                    "next_reps": 2,
                    "next_lapses": 0,
                    "next_left": 0,
                },
            },
        )

    oracles.assert_schema_v18_pure(anki_db, require_defaults=True)
    oracles.assert_sidecar_isolated(anki_db, sidecar_db)

    # Export .colpkg and re-import into fresh collection.
    colpkg_path = ctx.temp_path("switched.colpkg")
    _core(
        "core-export-apkg",
        {
            "anki_db_path": str(anki_db),
            "sidecar_db_path": str(sidecar_db),
            "media_dir": str(media_dir),
            "out_apkg_path": str(colpkg_path),
            "format": "anki21b",
            "clock_ms": BASE_CLOCK_MS + 14 * DAY_MS,
        },
    )
    re_anki, re_side, re_media = _col_paths(ctx, "reimported")
    rep = _core(
        "core-import-apkg",
        {
            "apkg_path": str(colpkg_path),
            "anki_db_path": str(re_anki),
            "sidecar_db_path": str(re_side),
            "media_dir": str(re_media),
            "clock_ms": BASE_CLOCK_MS + 14 * DAY_MS,
        },
    )
    assert rep["report"]["notes_imported"] == 50
    oracles.assert_schema_v18_pure(re_anki, require_defaults=True)


@e2e_case(
    case_id="T4-08",
    tier=4,
    feature="R5.2",
    features=("R4.10", "R5.2"),
    desc="Full Offline Differential & DST Pipeline (mata-fuzz --replay + mata-sim --seeds 64 --canaries)",
)
def test_t4_08_offline_fuzz_and_dst_64_seeds(ctx: E2EContext) -> None:
    offline_env = {
        "HTTP_PROXY": "http://127.0.0.1:9",
        "HTTPS_PROXY": "http://127.0.0.1:9",
        "ALL_PROXY": "http://127.0.0.1:9",
    }
    fuzz_bin = process.ensure_workspace_binary("mata-fuzz")
    rc_fuzz, f_out, f_err, _ = process.run_cli(
        [str(fuzz_bin), "--replay"], env=offline_env, timeout=300.0
    )
    assert rc_fuzz == 0, f"mata-fuzz --replay failed:\n{f_out}\n{f_err}"
    assert "harness ready" not in f_out.lower(), f"mata-fuzz is still a stub:\n{f_out}"
    assert re.search(r"replay|corpus|passed|ok", f_out, re.IGNORECASE), (
        f"expected real replay summary on stdout:\n{f_out}"
    )

    sim_src_dir = ctx.repo_root / "crates" / "mata-sim" / "src"
    sim_src = "\n".join(p.read_text("utf-8") for p in sorted(sim_src_dir.rglob("*.rs")) if p.is_file())
    assert "mata_sync" in sim_src or "SyncTransport" in sim_src, (
        "expected M4 multi-device sync DST integration in crates/mata-sim/src"
    )

    sim_bin = process.ensure_workspace_binary("mata-sim")
    rc1, s_out1, s_err1, _ = process.run_cli(
        [str(sim_bin), "--seeds", "64", "--canaries"], env=offline_env, timeout=300.0
    )
    assert rc1 == 0, f"mata-sim --seeds 64 --canaries failed:\n{s_out1}\n{s_err1}"
    assert "sim: ok (64 seeds passed)" in s_out1
    assert "canaries: ok" in s_out1

    rc2, s_out2, s_err2, _ = process.run_cli(
        [str(sim_bin), "--seeds", "64", "--canaries"], env=offline_env, timeout=300.0
    )
    assert rc2 == 0, f"repeat mata-sim failed:\n{s_out2}\n{s_err2}"
    assert s_out1 == s_out2


@e2e_case(
    case_id="T4-09",
    tier=4,
    feature="R2.8",
    features=("R1.5", "R1.9", "R1.12", "R2.3", "R2.7", "R2.8"),
    desc="10,000-Card Scale & Metal GPU Latency/Parity Workload (F32/Int8/Tiny + search + sanity)", requires=("metal",))
def test_t4_09_10k_card_scale_and_metal_parity(ctx: E2EContext) -> None:
    spec = json.loads(
        (ctx.e2e_root / "fixtures" / "rwkv" / "rwkv_spec_vectors.json").read_text("utf-8")
    )
    anki_db, sidecar_db, _ = _col_paths(ctx, "scale10k")
    notetype = fixtures.default_basic_notetype()
    notes_spec = [
        {
            "deck_id": 1,
            "notetype_id": notetype["id"],
            "fields": [f"語_{i:05d}", f"def_{i:05d}"],
            "tags": ["scale10k"],
            "card_type": 2,
            "queue": 2,
            "due": (i % 30) + 1,
            "ivl": (i % 60) + 1,
            "factor": 2500,
            "reps": 3,
        }
        for i in range(10_000)
    ]
    fixtures.build_schema_v18_sqlite_bytes(
        anki_db,
        seed=4009,
        clock_ms=BASE_CLOCK_MS,
        notetypes=[notetype],
        notes=notes_spec,
        include_revlog=True,
    )
    _core("core-init-open", {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "clock_ms": BASE_CLOCK_MS})
    sanity = _core("core-sync-delta", {"op": "compute_sanity", "anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db)})
    assert sanity["cards"] == 10_000
    assert sanity["notes"] == 10_000
    oracles.assert_schema_v18_pure(anki_db, require_defaults=True)

    due_search = _core(
        "core-search",
        {"anki_db_path": str(anki_db), "sidecar_db_path": str(sidecar_db), "query": "prop:ivl>=1"},
    )
    card_ids = due_search["card_ids"]
    assert len(card_ids) == 10_000

    elapsed_days = [float((i % 30) + 1) for i in range(10_000)]
    for fmt in ("F32", "Int8", "T24"):
        wpath = _resolve_rwkv_weights(ctx, fmt)
        tol = float(spec["tolerances"][fmt])
        cpu_res = _sched(
            "sched-cpu-score",
            {**wpath, "card_ids": card_ids, "elapsed_days": elapsed_days},
        )
        assert len(cpu_res["scores"]) == 10_000
        parity = _metal(
            "sched-metal-parity",
            {
                **wpath,
                "card_ids": card_ids,
                "elapsed_days": elapsed_days,
                "tolerance": tol,
            },
        )
        assert parity.get("within_tolerance") is True
        assert float(parity.get("max_abs_diff", 999.0)) <= tol


@e2e_case(
    case_id="T4-10",
    tier=4,
    feature="R5.3",
    features=("R2.8", "R4.10", "R5.1", "R5.2", "R5.3"),
    desc="Complete Release Gate (scripts/check --full + nix flake check + clean jj status)", requires=("jj", "metal"))
def test_t4_10_complete_release_gate(ctx: E2EContext) -> None:
    if sys.platform != "darwin":
        raise RuntimeError("Release gate Metal parity requires macOS host")

    check_bin = str(ctx.repo_root / "scripts" / "check")
    rc, out, err, _ = process.run_cli([check_bin, "--full"], timeout=600.0)
    assert rc == 0, f"scripts/check --full failed:\n{out}\n{err}"
    for required in ("PASS  cargo-check", "PASS  clippy", "PASS  tidy", "PASS  sim-64", "PASS  canaries"):
        assert required in out, f"missing `{required}` in scripts/check --full output:\n{out}"
    assert "GREEN mata" in out
    assert "fuzz" in out.lower() and "metal" in out.lower(), (
        f"expected fuzz and metal steps in scripts/check --full output:\n{out}"
    )

    sim_src_dir = ctx.repo_root / "crates" / "mata-sim" / "src"
    sim_src = "\n".join(p.read_text("utf-8") for p in sorted(sim_src_dir.rglob("*.rs")) if p.is_file())
    assert "mata_sync" in sim_src or "SyncTransport" in sim_src, (
        "expected M4 multi-device sync DST integration in crates/mata-sim/src"
    )

    check_logs_dir = ctx.repo_root / "output" / "check"
    assert (check_logs_dir / "tidy.log").is_file()
    assert (check_logs_dir / "sim-64.log").is_file()
    assert (check_logs_dir / "canaries.log").is_file()

    rc_nix, nix_out, nix_err, _ = process.run_cli([str(process.REPO_ROOT / "scripts" / "flake-check")], timeout=600.0)
    assert rc_nix == 0, f"nix flake check --offline failed:\n{nix_out}\n{nix_err}"

    rc_jj, jj_out, jj_err, _ = process.run_cli(["jj", "status"], timeout=30.0)
    assert rc_jj == 0, f"jj status failed:\n{jj_err}"
    assert not (ctx.repo_root / "e2e" / "driver" / "target").exists()
    assert not (ctx.repo_root / ".agents").exists()
    for line in jj_out.splitlines():
        if line.startswith("? "):
            rel = line[2:].strip()
            assert not rel.endswith((".db", ".sqlite", ".apkg", ".colpkg")), (
                f"stray untracked DB/package artifact in repo: {rel}"
            )
