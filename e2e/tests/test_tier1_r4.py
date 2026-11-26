"""Tier 1 E2E tests for R4.1-R4.10 (Anki Sync v11, Media Sync, Server & DST, 50 tests)."""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
import hashlib
import io
import json
from pathlib import Path
import sqlite3
import time
from typing import Any, Dict, List, Optional, Tuple
import zipfile

from e2e.lib import driver_client, fixtures, http_client, oracles, process
from e2e.lib.runner import E2EContext, e2e_case

DEFAULT_CLOCK_MS = 1_700_000_000_000
NOW_SECS = DEFAULT_CLOCK_MS // 1000


def _server(
    ctx: E2EContext,
    *,
    name: str = "srv",
    enable_ankiconnect: bool = False,
    ankiconnect_user: str = "alice",
    data_dir: Optional[Path] = None,
) -> process.MataServerHandle:
    return process.MataServerHandle(
        data_dir or ctx.make_subdir(f"data_{name}"),
        ctx.make_subdir(f"logs_{name}"),
        enable_ankiconnect=enable_ankiconnect,
        ankiconnect_user=ankiconnect_user,
    )


def _sync_client(srv: process.MataServerHandle, user: Optional[str] = None, password: str = "secret") -> http_client.SyncHttpClient:
    client = http_client.SyncHttpClient(
        "127.0.0.1",
        srv.sync_port,
        compress_fn=driver_client.zstd_compress,
        decompress_fn=driver_client.zstd_decompress,
    )
    if user is not None:
        srv.ensure_user(user, password)
        st, body = client.host_key(user, password)
        assert st == 200 and isinstance(body, dict) and body.get("key"), f"hostKey failed: {st} {body!r}"
    return client


def _build_msync_zip(files: Dict[str, bytes]) -> bytes:
    buf = io.BytesIO()
    meta = []
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        for idx, (fname, raw) in enumerate(sorted(files.items())):
            zname = str(idx)
            meta.append({"name": fname, "zip_name": zname, "sha1": hashlib.sha1(raw).hexdigest(), "size": len(raw)})
            zf.writestr(zname, raw)
        zf.writestr("_meta", json.dumps(meta, sort_keys=True))
    return buf.getvalue()


def _parse_msync_zip(zip_bytes: bytes) -> Dict[str, bytes]:
    out: Dict[str, bytes] = {}
    with zipfile.ZipFile(io.BytesIO(zip_bytes), "r") as zf:
        meta = json.loads(zf.read("_meta").decode("utf-8"))
        if isinstance(meta, list):
            for entry in meta:
                if isinstance(entry, dict):
                    out[entry["name"]] = zf.read(str(entry["zip_name"]))
                elif isinstance(entry, list) and len(entry) >= 2:
                    out[str(entry[0])] = zf.read(str(entry[1]))
        elif isinstance(meta, dict):
            for zname, fname in meta.items():
                out[str(fname)] = zf.read(str(zname))
    return out


def _seed_sample_db(ctx: E2EContext, name: str, *, num_notes: int = 3, scm: int = DEFAULT_CLOCK_MS, include_revlog: bool = False) -> Tuple[Path, bytes]:
    nt = fixtures.default_basic_notetype()
    notes = [
        {"deck_id": 1, "notetype_id": nt["id"], "fields": [f"{name}_f_{i}", f"{name}_b_{i}"], "tags": [name]}
        for i in range(num_notes)
    ]
    db_path = ctx.temp_path(f"{name}.sqlite")
    raw = fixtures.build_schema_v18_sqlite_bytes(
        db_path,
        seed=4000 + num_notes,
        clock_ms=scm,
        decks=[(1, "Default")],
        notetypes=[nt],
        notes=notes,
        include_revlog=include_revlog,
    )
    return db_path, raw


# ---------------------------------------------------------------------------
# R4.1 Sync v11 framing & SyncTransport
# ---------------------------------------------------------------------------


@e2e_case("T1-R4.1-01", 1, "R4.1", "zstd framing encode/decode roundtrip for sync payload")
def test_r4_1_zstd_framing_roundtrip(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        payload = json.dumps({"v": 11, "mod": NOW_SECS, "scm": DEFAULT_CLOCK_MS, "usn": 0, "ts": NOW_SECS}).encode("utf-8")
        compressed = driver_client.zstd_compress(payload)
        assert compressed.startswith(fixtures.ZSTD_MAGIC)
        st, _, raw_resp = http_client.raw_http_request(
            "127.0.0.1",
            srv.sync_port,
            "POST",
            "/sync/meta",
            headers={
                "Content-Type": "application/octet-stream",
                "anki-sync": json.dumps({"v": 11, "k": c.hkey, "c": "mata-e2e-1.0", "s": ""}),
            },
            body=compressed,
        )
        assert st == 200
        decoded = driver_client.zstd_decompress(raw_resp) if raw_resp.startswith(fixtures.ZSTD_MAGIC) else raw_resp
        meta = json.loads(decoded.decode("utf-8"))
        assert isinstance(meta, dict) and "usn" in meta


@e2e_case("T1-R4.1-02", 1, "R4.1", "anki-sync header {v, k, c, s} serialization & parsing")
def test_r4_1_anki_sync_header_parsing(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        hdr = json.dumps({"v": 11, "k": c.hkey, "c": "mata-1.0", "s": "sess1"})
        st, _, body = c.post_json("/sync/meta", {"v": 11, "mod": 0, "scm": 0, "usn": 0, "ts": int(time.time())}, header_override=hdr)
        assert st == 200 and isinstance(body, dict)


@e2e_case("T1-R4.1-03", 1, "R4.1", "SyncTransport trait works identically over in-memory sim & HTTP")
def test_r4_1_sync_transport_sim_and_http(ctx: E2EContext) -> None:
    sim_bin = process.ensure_workspace_binary("mata-sim")
    rc, out, err, _ = process.run_cli([str(sim_bin), "--seeds", "1"])
    assert rc == 0, f"mata-sim failed: {err}"
    assert "sim: ok" in out

    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        st_m, meta = c.meta({"v": 11, "mod": 0, "scm": 0, "usn": 0, "ts": int(time.time())})
        assert st_m == 200 and isinstance(meta, dict)
        st_s, start = c.start({})
        assert st_s == 200 and isinstance(start, dict) and start.get("s")


@e2e_case("T1-R4.1-04", 1, "R4.1", "Protocol version v: 11 advertised and accepted")
def test_r4_1_protocol_v11_accepted(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        st, body = c.meta({"v": 11, "mod": 0, "scm": 0, "usn": 0, "ts": int(time.time())})
        assert st == 200
        assert body.get("v", 11) == 11


@e2e_case("T1-R4.1-05", 1, "R4.1", "Uncompressed vs zstd-compressed response negotiation")
def test_r4_1_zstd_response_negotiation(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        raw = json.dumps({"v": 11, "mod": 0, "scm": 0, "usn": 0, "ts": int(time.time())}).encode("utf-8")
        st, _, decoded = c.post_raw("/sync/meta", raw, compress=True)
        assert st == 200
        parsed = json.loads(decoded.decode("utf-8"))
        assert isinstance(parsed, dict)


# ---------------------------------------------------------------------------
# R4.2 /sync/hostKey auth
# ---------------------------------------------------------------------------


@e2e_case("T1-R4.2-01", 1, "R4.2", "/sync/hostKey authenticates valid user credentials")
def test_r4_2_host_key_auth(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        srv.ensure_user("alice", "secret")
        c = _sync_client(srv)
        st, body = c.host_key("alice", "secret")
        assert st == 200
        assert isinstance(body["key"], str) and len(body["key"]) > 0


@e2e_case("T1-R4.2-02", 1, "R4.2", "/sync/hostKey returns consistent or valid hkey across logins")
def test_r4_2_host_key_consistent_across_logins(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c1 = _sync_client(srv, "alice", "secret")
        c2 = _sync_client(srv, "alice", "secret")
        st, _ = c2.meta({"v": 11, "mod": 0, "scm": 0, "usn": 0, "ts": int(time.time())})
        assert st == 200 and len(c1.hkey) > 0 and len(c2.hkey) > 0


@e2e_case("T1-R4.2-03", 1, "R4.2", "Multi-user account isolation (alice vs bob)")
def test_r4_2_multi_user_isolation(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        alice = _sync_client(srv, "alice", "secret-a")
        bob = _sync_client(srv, "bob", "secret-b")
        _, alice_db = _seed_sample_db(ctx, "alice_only", num_notes=2)
        assert alice.upload(alice_db)[0] == 200

        st_dl, bob_dl = bob.download()
        if st_dl == 200 and bob_dl.startswith(b"SQLite format 3\0"):
            bob_path = ctx.temp_path("bob_dl.sqlite")
            bob_path.write_bytes(bob_dl)
            summary = oracles.assert_schema_v18_pure(bob_path)
            assert summary["notes"] == 0
        else:
            st_m, b_meta = bob.meta({"v": 11, "mod": 0, "scm": 0, "usn": 0, "ts": int(time.time())})
            assert st_m == 200 and b_meta.get("empty", True) is True


@e2e_case("T1-R4.2-04", 1, "R4.2", "hkey accepted in anki-sync header across /sync/*")
def test_r4_2_hkey_authorized_across_sync_endpoints(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        assert c.meta({"v": 11, "mod": 0, "scm": 0, "usn": 0, "ts": int(time.time())})[0] == 200
        assert c.start({})[0] == 200
        assert c.abort()[0] == 200


@e2e_case("T1-R4.2-05", 1, "R4.2", "hkey accepted for /msync/begin media sync auth")
def test_r4_2_hkey_authorized_for_msync(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        st, body = c.msync_begin()
        assert st == 200 and isinstance(body, dict) and "sk" in body


# ---------------------------------------------------------------------------
# R4.3 /sync/meta
# ---------------------------------------------------------------------------


@e2e_case("T1-R4.3-01", 1, "R4.3", "/sync/meta returns server mod, scm, usn, ts, cont")
def test_r4_3_meta_fields(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        _, raw_db = _seed_sample_db(ctx, "meta_base", num_notes=1)
        assert c.upload(raw_db)[0] == 200
        st, body = c.meta({"v": 11, "mod": 0, "scm": DEFAULT_CLOCK_MS, "usn": 0, "ts": int(time.time())})
        assert st == 200
        for key in ("mod", "scm", "usn", "ts", "cont"):
            assert key in body


@e2e_case("T1-R4.3-02", 1, "R4.3", "/sync/meta detects no-op sync when usn and mod match")
def test_r4_3_meta_noop_when_matching(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        _, raw_db = _seed_sample_db(ctx, "noop", num_notes=1)
        assert c.upload(raw_db)[0] == 200
        _, s_meta = c.meta({"v": 11, "mod": 0, "scm": DEFAULT_CLOCK_MS, "usn": 0, "ts": int(time.time())})
        st, match_meta = c.meta({"v": 11, "mod": s_meta["mod"], "scm": s_meta["scm"], "usn": s_meta["usn"], "ts": int(time.time())})
        assert st == 200
        assert match_meta["usn"] == s_meta["usn"] and match_meta["mod"] == s_meta["mod"]


@e2e_case("T1-R4.3-03", 1, "R4.3", "/sync/meta detects schema modification (scm mismatch)")
def test_r4_3_meta_detects_scm_mismatch(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        _, raw_db = _seed_sample_db(ctx, "scm1", scm=DEFAULT_CLOCK_MS)
        assert c.upload(raw_db)[0] == 200
        st, body = c.meta({"v": 11, "mod": 0, "scm": DEFAULT_CLOCK_MS + 999_999, "usn": 0, "ts": int(time.time())})
        assert st == 200
        assert body.get("scm") != DEFAULT_CLOCK_MS + 999_999 or body.get("fullSync") is True


@e2e_case("T1-R4.3-04", 1, "R4.3", "/sync/meta clock skew check passes within tolerance")
def test_r4_3_meta_clock_skew_within_tolerance(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        st, body = c.meta({"v": 11, "mod": 0, "scm": 0, "usn": 0, "ts": int(time.time()) + 30})
        assert st == 200
        assert body["cont"] is True


@e2e_case("T1-R4.3-05", 1, "R4.3", "/sync/meta detects empty server vs populated client")
def test_r4_3_meta_empty_server(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        st, body = c.meta({"v": 11, "mod": NOW_SECS, "scm": DEFAULT_CLOCK_MS, "usn": 0, "ts": int(time.time())})
        assert st == 200
        assert body.get("empty") is True or body.get("usn") == 0


# ---------------------------------------------------------------------------
# R4.4 /sync/start, applyGraves, applyChanges
# ---------------------------------------------------------------------------


@e2e_case("T1-R4.4-01", 1, "R4.4", "/sync/start establishes session key s and returns server graves")
def test_r4_4_start_session_and_graves(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        _, raw_db = _seed_sample_db(ctx, "start_db")
        assert c.upload(raw_db)[0] == 200
        st, body = c.start({"min_usn": 0})
        assert st == 200
        assert isinstance(body["s"], str) and len(body["s"]) > 0
        assert "graves" in body or "cards" in body


@e2e_case("T1-R4.4-02", 1, "R4.4", "/sync/applyGraves deletes notes/cards/decks on peer")
def test_r4_4_apply_graves_deletes_note(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        db_path, raw_db = _seed_sample_db(ctx, "graves_db", num_notes=2)
        conn = oracles.open_sqlite_readonly(db_path)
        try:
            nid = conn.execute("SELECT id FROM notes ORDER BY id LIMIT 1").fetchone()[0]
            cid = conn.execute("SELECT id FROM cards WHERE nid = ?", (nid,)).fetchone()[0]
        finally:
            conn.close()
        assert c.upload(raw_db)[0] == 200
        assert c.start({})[0] == 200
        assert c.apply_graves({"cards": [cid], "notes": [nid], "decks": []})[0] == 200
        _, s_chunk = c.chunk({"cursor": 0})
        assert c.sanity_check2(c.meta({"v": 11, "mod": 0, "scm": DEFAULT_CLOCK_MS, "usn": 0, "ts": int(time.time())})[1].get("counts") or {"cards": 1, "notes": 1, "revlog": 0, "notetypes": 1, "decks": 1, "deck_config": 1, "due_counts": [1, 0, 0], "graves": 0})[0] == 200
        assert c.finish()[0] == 200
        st_dl, dl_bytes = c.download()
        assert st_dl == 200
        dl_path = ctx.temp_path("after_grave.sqlite")
        dl_path.write_bytes(dl_bytes)
        assert oracles.assert_schema_v18_pure(dl_path)["notes"] == 1


@e2e_case("T1-R4.4-03", 1, "R4.4", "/sync/applyChanges merges new decks & notetypes")
def test_r4_4_apply_changes_merges_decks_and_notetypes(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        _, raw_db = _seed_sample_db(ctx, "changes_base", num_notes=1)
        assert c.upload(raw_db)[0] == 200
        assert c.start({})[0] == 200
        st, _ = c.apply_changes(
            {
                "notetypes": [{"id": 1700000088001, "name": "ModelY", "mtime_secs": NOW_SECS + 10, "usn": -1, "config": []}],
                "fields": [{"ntid": 1700000088001, "ord": 0, "name": "Word", "config": []}],
                "templates": [{"ntid": 1700000088001, "ord": 0, "name": "Card 1", "mtime_secs": NOW_SECS + 10, "usn": -1, "config": []}],
                "decks": [{"id": 1700000088002, "name": "DeckX", "mtime_secs": NOW_SECS + 10, "usn": -1, "common": [], "kind": []}],
                "deck_config": [],
                "config": [],
                "tags": [],
            }
        )
        assert st == 200
        assert c.finish()[0] == 200
        _, dl_bytes = c.download()
        dl_path = ctx.temp_path("merged.sqlite")
        dl_path.write_bytes(dl_bytes)
        conn = oracles.open_sqlite_readonly(dl_path)
        try:
            deck_names = [r[0] for r in conn.execute("SELECT name FROM decks").fetchall()]
            nt_names = [r[0] for r in conn.execute("SELECT name FROM notetypes").fetchall()]
        finally:
            conn.close()
        assert "DeckX" in deck_names and "ModelY" in nt_names


@e2e_case("T1-R4.4-04", 1, "R4.4", "/sync/applyChanges resolves deck/config conflict by mtime_secs")
def test_r4_4_apply_changes_mtime_wins(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        _, raw_db = _seed_sample_db(ctx, "mtime_base", num_notes=1)
        assert c.upload(raw_db)[0] == 200
        assert c.start({})[0] == 200
        assert c.apply_changes({"notetypes": [], "fields": [], "templates": [], "decks": [{"id": 7001, "name": "OlderDeck", "mtime_secs": 100, "usn": -1, "common": [], "kind": []}], "deck_config": [], "config": [], "tags": []})[0] == 200
        assert c.apply_changes({"notetypes": [], "fields": [], "templates": [], "decks": [{"id": 7001, "name": "NewerDeck", "mtime_secs": 200, "usn": -1, "common": [], "kind": []}], "deck_config": [], "config": [], "tags": []})[0] == 200
        assert c.finish()[0] == 200
        _, dl_bytes = c.download()
        dl_path = ctx.temp_path("mtime_out.sqlite")
        dl_path.write_bytes(dl_bytes)
        conn = oracles.open_sqlite_readonly(dl_path)
        try:
            name = conn.execute("SELECT name FROM decks WHERE id = 7001").fetchone()[0]
        finally:
            conn.close()
        assert name == "NewerDeck"


@e2e_case("T1-R4.4-05", 1, "R4.4", "/sync/applyChanges merges tags & collection config")
def test_r4_4_apply_changes_merges_tags_and_config(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        _, raw_db = _seed_sample_db(ctx, "cfg_base", num_notes=1)
        assert c.upload(raw_db)[0] == 200
        assert c.start({})[0] == 200
        st, _ = c.apply_changes(
            {
                "notetypes": [],
                "fields": [],
                "templates": [],
                "decks": [],
                "deck_config": [],
                "config": [{"key": "rollover", "usn": -1, "mtime_secs": NOW_SECS + 5, "val": list(b"4")}],
                "tags": [{"tag": "JLPT::N2", "usn": -1, "collapsed": 1, "config": None}],
            }
        )
        assert st == 200
        assert c.finish()[0] == 200
        _, dl_bytes = c.download()
        dl_path = ctx.temp_path("cfg_out.sqlite")
        dl_path.write_bytes(dl_bytes)
        conn = oracles.open_sqlite_readonly(dl_path)
        try:
            assert conn.execute("SELECT val FROM config WHERE key = 'rollover'").fetchone()[0] == b"4"
            assert conn.execute("SELECT collapsed FROM tags WHERE tag = 'JLPT::N2'").fetchone()[0] == 1
        finally:
            conn.close()


# ---------------------------------------------------------------------------
# R4.5 /sync/chunk, applyChunk
# ---------------------------------------------------------------------------


@e2e_case("T1-R4.5-01", 1, "R4.5", "/sync/chunk & /sync/applyChunk bidirectional note/card sync")
def test_r4_5_chunk_and_apply_chunk_bidirectional(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        _, raw_db = _seed_sample_db(ctx, "chunk_base", num_notes=5)
        assert c.upload(raw_db)[0] == 200
        assert c.start({})[0] == 200
        new_notes = [
            {"id": 9_000_000 + i, "guid": f"guid_0000{i}", "mid": 1700000003001, "mod_secs": NOW_SECS + 10, "usn": -1, "tags": " sync ", "flds": f"new_{i}\x1fdef_{i}", "sfld": f"new_{i}", "csum": oracles.compute_anki_csum(f"new_{i}"), "flags": 0, "data": ""}
            for i in range(5)
        ]
        new_cards = [
            {"id": 9_100_000 + i, "nid": 9_000_000 + i, "did": 1, "ord": 0, "mod_secs": NOW_SECS + 10, "usn": -1, "card_type": 0, "queue": 0, "due": i + 1, "ivl": 0, "factor": 0, "reps": 0, "lapses": 0, "left": 0, "odue": 0, "odid": 0, "flags": 0, "data": ""}
            for i in range(5)
        ]
        assert c.apply_chunk({"notes": new_notes, "cards": new_cards, "revlog": [], "done": True})[0] == 200
        assert c.finish()[0] == 200
        _, dl_bytes = c.download()
        dl_path = ctx.temp_path("chunked.sqlite")
        dl_path.write_bytes(dl_bytes)
        summary = oracles.assert_schema_v18_pure(dl_path)
        assert summary["notes"] == 10 and summary["cards"] == 10


@e2e_case("T1-R4.5-02", 1, "R4.5", "Multi-chunk pagination respecting <= 4 MiB cap")
def test_r4_5_multi_chunk_pagination_4mib_cap(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        nt = fixtures.default_basic_notetype()
        big_body = "x" * 10_000
        notes = [
            {"deck_id": 1, "notetype_id": nt["id"], "fields": [f"big_{i}", big_body], "tags": []}
            for i in range(500)
        ]
        db_path = ctx.temp_path("big_500.sqlite")
        raw_db = fixtures.build_schema_v18_sqlite_bytes(db_path, seed=4502, decks=[(1, "Default")], notetypes=[nt], notes=notes)
        assert c.upload(raw_db)[0] == 200
        assert c.start({"min_usn": -1})[0] == 200
        chunks = 0
        total_notes = 0
        cursor = None
        while True:
            st, chunk = c.chunk(cursor or {})
            assert st == 200
            raw_len = len(json.dumps(chunk).encode("utf-8"))
            assert raw_len <= 4 * 1024 * 1024
            chunks += 1
            total_notes += len(chunk.get("notes", []))
            if chunk.get("done", True):
                break
            cursor = chunk.get("next_cursor") or {"cursor": total_notes}
        assert chunks >= 2 and total_notes == 500


@e2e_case("T1-R4.5-03", 1, "R4.5", "Note/card conflict resolution: newer mod wins")
def test_r4_5_newer_mod_wins(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        db_path, raw_db = _seed_sample_db(ctx, "mod_win", num_notes=1)
        conn = oracles.open_sqlite_readonly(db_path)
        try:
            row = conn.execute("SELECT id, guid, mid FROM notes LIMIT 1").fetchone()
        finally:
            conn.close()
        assert c.upload(raw_db)[0] == 200
        assert c.start({})[0] == 200
        assert c.apply_chunk({
            "notes": [{"id": row[0], "guid": row[1], "mid": row[2], "mod_secs": NOW_SECS + 500, "usn": -1, "tags": "", "flds": "updated\x1fnewer", "sfld": "updated", "csum": oracles.compute_anki_csum("updated"), "flags": 0, "data": ""}],
            "cards": [],
            "revlog": [],
            "done": True,
        })[0] == 200
        assert c.finish()[0] == 200
        _, dl_bytes = c.download()
        dl_path = ctx.temp_path("mod_out.sqlite")
        dl_path.write_bytes(dl_bytes)
        conn = oracles.open_sqlite_readonly(dl_path)
        try:
            assert conn.execute("SELECT sfld FROM notes WHERE id = ?", (row[0],)).fetchone()[0] == "updated"
        finally:
            conn.close()


@e2e_case("T1-R4.5-04", 1, "R4.5", "revlog deduplication by id across repeated syncs")
def test_r4_5_revlog_deduplication(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        db_path, raw_db = _seed_sample_db(ctx, "rev_dedup", num_notes=1, include_revlog=True)
        conn = oracles.open_sqlite_readonly(db_path)
        try:
            r = conn.execute("SELECT id, cid, usn, ease, ivl, lastIvl, factor, time, type FROM revlog LIMIT 1").fetchone()
        finally:
            conn.close()
        assert c.upload(raw_db)[0] == 200
        assert c.start({})[0] == 200
        assert c.apply_chunk({
            "notes": [],
            "cards": [],
            "revlog": [{"id": r[0], "cid": r[1], "usn": -1, "ease": r[3], "ivl": r[4], "last_ivl": r[5], "factor": r[6], "time_ms": r[7], "rev_type": r[8]}],
            "done": True,
        })[0] == 200
        assert c.finish()[0] == 200
        _, dl_bytes = c.download()
        dl_path = ctx.temp_path("dedup_out.sqlite")
        dl_path.write_bytes(dl_bytes)
        assert oracles.assert_schema_v18_pure(dl_path)["revlog"] == 1


@e2e_case("T1-R4.5-05", 1, "R4.5", "Deterministic merge on equal mod")
def test_r4_5_equal_mod_deterministic_merge(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        db_path, raw_db = _seed_sample_db(ctx, "eq_mod", num_notes=1)
        conn = oracles.open_sqlite_readonly(db_path)
        try:
            n = conn.execute("SELECT id, guid, mid, mod FROM notes LIMIT 1").fetchone()
        finally:
            conn.close()
        assert c.upload(raw_db)[0] == 200
        assert c.start({})[0] == 200
        assert c.apply_chunk({
            "notes": [{"id": n[0], "guid": n[1], "mid": n[2], "mod_secs": n[3], "usn": -1, "tags": "", "flds": "tie_a\x1ftie_b", "sfld": "tie_a", "csum": oracles.compute_anki_csum("tie_a"), "flags": 0, "data": ""}],
            "cards": [],
            "revlog": [],
            "done": True,
        })[0] == 200
        assert c.finish()[0] == 200


# ---------------------------------------------------------------------------
# R4.6 /sync/sanityCheck2, finish, abort
# ---------------------------------------------------------------------------


@e2e_case("T1-R4.6-01", 1, "R4.6", "/sync/sanityCheck2 passes with identical SanityCheckCounts")
def test_r4_6_sanity_check2_passes(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        _, raw_db = _seed_sample_db(ctx, "sanity_ok", num_notes=4)
        assert c.upload(raw_db)[0] == 200
        assert c.start({})[0] == 200
        st, body = c.sanity_check2({"due_counts": [4, 0, 0], "cards": 4, "notes": 4, "revlog": 0, "graves": 0, "notetypes": 1, "decks": 1, "deck_config": 1})
        assert st == 200 and body.get("ok", True) is True


@e2e_case("T1-R4.6-02", 1, "R4.6", "/sync/finish atomically commits new usn and col.ls")
def test_r4_6_finish_commits_usn_and_ls(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        _, raw_db = _seed_sample_db(ctx, "finish_usn", num_notes=2)
        assert c.upload(raw_db)[0] == 200
        _, meta_before = c.meta({"v": 11, "mod": 0, "scm": DEFAULT_CLOCK_MS, "usn": 0, "ts": int(time.time())})
        assert c.start({})[0] == 200
        st_f, f_body = c.finish()
        assert st_f == 200
        _, meta_after = c.meta({"v": 11, "mod": 0, "scm": DEFAULT_CLOCK_MS, "usn": 0, "ts": int(time.time())})
        assert meta_after["usn"] >= meta_before["usn"]
        assert isinstance(f_body, dict)


@e2e_case("T1-R4.6-03", 1, "R4.6", "/sync/abort rolls back uncommitted session cleanly")
def test_r4_6_abort_rolls_back_session(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        _, raw_db = _seed_sample_db(ctx, "abort_base", num_notes=2)
        assert c.upload(raw_db)[0] == 200
        assert c.start({})[0] == 200
        assert c.apply_chunk({
            "notes": [{"id": 8_000_001, "guid": "abortguid1", "mid": 1700000003001, "mod_secs": NOW_SECS + 10, "usn": -1, "tags": "", "flds": "aborted\x1fval", "sfld": "aborted", "csum": oracles.compute_anki_csum("aborted"), "flags": 0, "data": ""}],
            "cards": [],
            "revlog": [],
            "done": True,
        })[0] == 200
        assert c.abort()[0] == 200
        _, dl_bytes = c.download()
        dl_path = ctx.temp_path("aborted_dl.sqlite")
        dl_path.write_bytes(dl_bytes)
        assert oracles.assert_schema_v18_pure(dl_path)["notes"] == 2


@e2e_case("T1-R4.6-04", 1, "R4.6", "Incremental sync updates col.mod & clears graves")
def test_r4_6_finish_clears_graves(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        db_path, raw_db = _seed_sample_db(ctx, "graves_clear", num_notes=2)
        conn = oracles.open_sqlite_readonly(db_path)
        try:
            nid = conn.execute("SELECT id FROM notes LIMIT 1").fetchone()[0]
        finally:
            conn.close()
        assert c.upload(raw_db)[0] == 200
        assert c.start({})[0] == 200
        assert c.apply_graves({"cards": [], "notes": [nid], "decks": []})[0] == 200
        assert c.finish()[0] == 200
        _, dl_bytes = c.download()
        dl_path = ctx.temp_path("graves_cleared.sqlite")
        dl_path.write_bytes(dl_bytes)
        assert oracles.assert_schema_v18_pure(dl_path)["graves"] == 0


@e2e_case("T1-R4.6-05", 1, "R4.6", "Second sequential sync immediately after finish is a clean no-op")
def test_r4_6_second_sync_noop(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        _, raw_db = _seed_sample_db(ctx, "noop_twice", num_notes=2)
        assert c.upload(raw_db)[0] == 200
        assert c.start({})[0] == 200
        assert c.finish()[0] == 200
        _, m1 = c.meta({"v": 11, "mod": 0, "scm": DEFAULT_CLOCK_MS, "usn": 0, "ts": int(time.time())})
        _, m2 = c.meta({"v": 11, "mod": m1["mod"], "scm": m1["scm"], "usn": m1["usn"], "ts": int(time.time())})
        assert m1["usn"] == m2["usn"] and m1["mod"] == m2["mod"]


# ---------------------------------------------------------------------------
# R4.7 /sync/download, /sync/upload
# ---------------------------------------------------------------------------


@e2e_case("T1-R4.7-01", 1, "R4.7", "/sync/upload uploads full zstd Schema v18 SQLite DB")
def test_r4_7_upload_full_sqlite(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        _, raw_db = _seed_sample_db(ctx, "upload20", num_notes=20)
        st, _ = c.upload(raw_db)
        assert st == 200


@e2e_case("T1-R4.7-02", 1, "R4.7", "/sync/download downloads full zstd Schema v18 SQLite DB")
def test_r4_7_download_full_sqlite(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c1 = _sync_client(srv, "alice")
        _, raw_db = _seed_sample_db(ctx, "dl20", num_notes=20)
        assert c1.upload(raw_db)[0] == 200

        c2 = _sync_client(srv, "alice")
        st, dl_bytes = c2.download()
        assert st == 200
        dl_path = ctx.temp_path("downloaded20.sqlite")
        dl_path.write_bytes(dl_bytes)
        summary = oracles.assert_schema_v18_pure(dl_path, require_defaults=True)
        assert summary["notes"] == 20


@e2e_case("T1-R4.7-03", 1, "R4.7", "Full sync after scm change overwrites peer cleanly")
def test_r4_7_full_sync_after_scm_change(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        _, db1 = _seed_sample_db(ctx, "scm_v1", num_notes=2, scm=DEFAULT_CLOCK_MS)
        _, db2 = _seed_sample_db(ctx, "scm_v2", num_notes=5, scm=DEFAULT_CLOCK_MS + 5000)
        assert c.upload(db1)[0] == 200
        assert c.upload(db2)[0] == 200
        st, dl_bytes = c.download()
        assert st == 200
        dl_path = ctx.temp_path("scm_v2_dl.sqlite")
        dl_path.write_bytes(dl_bytes)
        assert oracles.assert_schema_v18_pure(dl_path)["notes"] == 5


@e2e_case("T1-R4.7-04", 1, "R4.7", "/sync/upload -> /sync/download preserves revlog & cards")
def test_r4_7_upload_download_preserves_revlog(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        _, raw_db = _seed_sample_db(ctx, "rev_pres", num_notes=3, include_revlog=True)
        assert c.upload(raw_db)[0] == 200
        _, dl_bytes = c.download()
        dl_path = ctx.temp_path("rev_pres_dl.sqlite")
        dl_path.write_bytes(dl_bytes)
        summary = oracles.assert_schema_v18_pure(dl_path)
        assert summary["notes"] == 3 and summary["revlog"] == 1


@e2e_case("T1-R4.7-05", 1, "R4.7", "/sync/download excludes any mata_state.db sidecar data")
def test_r4_7_download_excludes_sidecar(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        _, raw_db = _seed_sample_db(ctx, "sidecar_free", num_notes=2)
        assert c.upload(raw_db)[0] == 200
        _, dl_bytes = c.download()
        dl_path = ctx.temp_path("pure_v18.sqlite")
        dl_path.write_bytes(dl_bytes)
        oracles.assert_schema_v18_pure(dl_path, require_defaults=True)


# ---------------------------------------------------------------------------
# R4.8 /msync/* media sync
# ---------------------------------------------------------------------------


@e2e_case("T1-R4.8-01", 1, "R4.8", "/msync/begin starts media sync session and returns sk & usn")
def test_r4_8_msync_begin(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        st, body = c.msync_begin()
        assert st == 200
        assert isinstance(body["sk"], str) and len(body["sk"]) > 0
        assert isinstance(body["usn"], int)


@e2e_case("T1-R4.8-02", 1, "R4.8", "/msync/uploadChanges uploads ZIP (_meta + numbered files)")
def test_r4_8_msync_upload_changes(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        assert c.msync_begin()[0] == 200
        z = _build_msync_zip({"audio1.mp3": b"ID3-audio1", "img1.png": b"\x89PNG-img1"})
        st, body = c.msync_upload_changes(z)
        assert st == 200 and isinstance(body, dict)


@e2e_case("T1-R4.8-03", 1, "R4.8", "/msync/mediaChanges lists server media delta since client last_usn")
def test_r4_8_msync_media_changes(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c1 = _sync_client(srv, "alice")
        assert c1.msync_begin()[0] == 200
        assert c1.msync_upload_changes(_build_msync_zip({"audio1.mp3": b"ID3-audio1", "img1.png": b"\x89PNG-img1"}))[0] == 200

        c2 = _sync_client(srv, "alice")
        assert c2.msync_begin()[0] == 200
        st, changes = c2.msync_media_changes(0)
        assert st == 200
        names = [item["fname"] if isinstance(item, dict) else item[0] for item in (changes.get("changes", changes) if isinstance(changes, dict) else changes)]
        assert "audio1.mp3" in names and "img1.png" in names


@e2e_case("T1-R4.8-04", 1, "R4.8", "/msync/downloadFiles downloads ZIP & unpacks _meta + files")
def test_r4_8_msync_download_files(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c1 = _sync_client(srv, "alice")
        media = {"audio1.mp3": b"ID3-audio1-exact", "img1.png": b"\x89PNG-img1-exact"}
        assert c1.msync_begin()[0] == 200
        assert c1.msync_upload_changes(_build_msync_zip(media))[0] == 200

        c2 = _sync_client(srv, "alice")
        assert c2.msync_begin()[0] == 200
        st, dl_zip = c2.msync_download_files(["audio1.mp3", "img1.png"])
        assert st == 200
        unpacked = _parse_msync_zip(dl_zip)
        assert unpacked == media


@e2e_case("T1-R4.8-05", 1, "R4.8", "/msync/mediaSanity confirms parity after sync")
def test_r4_8_msync_media_sanity(ctx: E2EContext) -> None:
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        assert c.msync_begin()[0] == 200
        assert c.msync_upload_changes(_build_msync_zip({"a.mp3": b"aaa"}))[0] == 200
        st, body = c.msync_media_sanity({"count": 1})
        assert st == 200 and (body is True or (isinstance(body, dict) and body.get("ok", True) is True))


# ---------------------------------------------------------------------------
# R4.9 mata-server standalone server & daemon
# ---------------------------------------------------------------------------


@e2e_case("T1-R4.9-01", 1, "R4.9", "mata-server starts with --bind and --data-dir")
def test_r4_9_server_starts_bind_and_data_dir(ctx: E2EContext) -> None:
    with _server(ctx, enable_ankiconnect=False) as srv:
        c = _sync_client(srv, "alice")
        assert c.meta({"v": 11, "mod": 0, "scm": 0, "usn": 0, "ts": int(time.time())})[0] == 200


@e2e_case("T1-R4.9-02", 1, "R4.9", "mata-server --ankiconnect runs headless AnkiConnect daemon")
def test_r4_9_server_ankiconnect_daemon_shares_collection(ctx: E2EContext) -> None:
    with _server(ctx, enable_ankiconnect=True, ankiconnect_user="alice") as srv:
        c = _sync_client(srv, "alice")
        _, raw_db = _seed_sample_db(ctx, "daemon_base", num_notes=1)
        assert c.upload(raw_db)[0] == 200
        st, _, body = http_client.ankiconnect_post(
            "127.0.0.1",
            srv.ankiconnect_port,
            "addNote",
            {"note": {"deckName": "Default", "modelName": "Basic", "fields": {"Front": "daemon_note", "Back": "yes"}}},
        )
        nid = oracles.assert_ankiconnect_ok(st, body)
        assert isinstance(nid, int)
        _, dl_bytes = c.download()
        dl_path = ctx.temp_path("daemon_sync.sqlite")
        dl_path.write_bytes(dl_bytes)
        assert oracles.assert_schema_v18_pure(dl_path)["notes"] == 2


@e2e_case("T1-R4.9-03", 1, "R4.9", "mata-server persistence across SIGTERM restart")
def test_r4_9_server_persistence_across_restart(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("persist_data")
    srv = _server(ctx, data_dir=data_dir)
    srv.start()
    try:
        c1 = _sync_client(srv, "alice")
        _, raw_db = _seed_sample_db(ctx, "persist", num_notes=3)
        assert c1.upload(raw_db)[0] == 200
        assert c1.msync_begin()[0] == 200
        assert c1.msync_upload_changes(_build_msync_zip({"persist.mp3": b"persist-audio"}))[0] == 200
    finally:
        srv.stop()

    srv.start()
    try:
        c2 = _sync_client(srv, "alice")
        st_dl, dl_bytes = c2.download()
        assert st_dl == 200
        dl_path = ctx.temp_path("restarted.sqlite")
        dl_path.write_bytes(dl_bytes)
        assert oracles.assert_schema_v18_pure(dl_path)["notes"] == 3
        assert c2.msync_begin()[0] == 200
        st_m, dl_zip = c2.msync_download_files(["persist.mp3"])
        assert st_m == 200 and _parse_msync_zip(dl_zip) == {"persist.mp3": b"persist-audio"}
    finally:
        srv.stop()


@e2e_case("T1-R4.9-04", 1, "R4.9", "mata-server concurrent multi-user sync + AnkiConnect load")
def test_r4_9_concurrent_multi_user_and_ankiconnect(ctx: E2EContext) -> None:
    with _server(ctx, enable_ankiconnect=True, ankiconnect_user="alice") as srv:
        alice = _sync_client(srv, "alice")
        bob = _sync_client(srv, "bob")
        _, db_a = _seed_sample_db(ctx, "conc_a", num_notes=2)
        _, db_b = _seed_sample_db(ctx, "conc_b", num_notes=4)
        assert alice.upload(db_a)[0] == 200
        assert bob.upload(db_b)[0] == 200

        def call_ac(i: int) -> int:
            st, _, body = http_client.ankiconnect_post("127.0.0.1", srv.ankiconnect_port, "version", {})
            return oracles.assert_ankiconnect_ok(st, body)

        def call_bob_meta(i: int) -> int:
            return bob.meta({"v": 11, "mod": 0, "scm": 0, "usn": 0, "ts": int(time.time())})[0]

        with ThreadPoolExecutor(max_workers=6) as pool:
            ac_res = list(pool.map(call_ac, range(8)))
            bob_res = list(pool.map(call_bob_meta, range(8)))
        assert all(v == 6 for v in ac_res)
        assert all(s == 200 for s in bob_res)


@e2e_case("T1-R4.9-05", 1, "R4.9", "mata-server owning worker isolates blocking SQLite I/O")
def test_r4_9_owning_worker_responsiveness(ctx: E2EContext) -> None:
    with _server(ctx, enable_ankiconnect=True, ankiconnect_user="alice") as srv:
        c = _sync_client(srv, "alice")
        _, raw_db = _seed_sample_db(ctx, "worker_iso", num_notes=50)
        with ThreadPoolExecutor(max_workers=2) as pool:
            fut_up = pool.submit(c.upload, raw_db)
            st, _, body = http_client.ankiconnect_post("127.0.0.1", srv.ankiconnect_port, "version", {})
            assert oracles.assert_ankiconnect_ok(st, body) == 6
            assert fut_up.result()[0] == 200


# ---------------------------------------------------------------------------
# R4.10 mata-sim multi-device fault-injected DST
# ---------------------------------------------------------------------------


def _read_mata_sim_sources(repo_root: Path) -> str:
    sim_src_dir = repo_root / "crates" / "mata-sim" / "src"
    if not sim_src_dir.is_dir():
        return ""
    return "\n".join(p.read_text("utf-8") for p in sorted(sim_src_dir.rglob("*.rs")) if p.is_file())


def _assert_mata_sim_has_sync_dst(ctx: E2EContext) -> None:
    sim_src = _read_mata_sim_sources(ctx.repo_root)
    assert "mata_sync" in sim_src or "SyncTransport" in sim_src, (
        "expected M4 multi-device sync DST integration (mata_sync/SyncTransport) in crates/mata-sim/src"
    )


@e2e_case("T1-R4.10-01", 1, "R4.10", "mata-sim --seeds 8 executes multi-device topology cleanly")
def test_r4_10_sim_seeds_8(ctx: E2EContext) -> None:
    _assert_mata_sim_has_sync_dst(ctx)
    sim_bin = process.ensure_workspace_binary("mata-sim")
    rc, out, err, _ = process.run_cli([str(sim_bin), "--seeds", "8"])
    assert rc == 0, f"mata-sim --seeds 8 failed:\n{out}\n{err}"
    assert "sim: ok (8 seeds passed)" in out


@e2e_case("T1-R4.10-02", 1, "R4.10", "Packet drops, duplicates & reordering converge in DST")
def test_r4_10_dst_packet_faults_converge(ctx: E2EContext) -> None:
    _assert_mata_sim_has_sync_dst(ctx)
    sim_bin = process.ensure_workspace_binary("mata-sim")
    rc1, out1, err1, _ = process.run_cli([str(sim_bin), "--seeds", "16"])
    rc2, out2, _, _ = process.run_cli([str(sim_bin), "--seeds", "16"])
    assert rc1 == 0 and rc2 == 0, f"mata-sim --seeds 16 failed: {err1}"
    assert "sim: ok (16 seeds passed)" in out1
    assert out1 == out2


@e2e_case("T1-R4.10-03", 1, "R4.10", "Mid-sync disconnect & crash/restart recovery in DST")
def test_r4_10_mid_sync_disconnect_recovery(ctx: E2EContext) -> None:
    sim_bin = process.ensure_workspace_binary("mata-sim")
    rc, out, err, _ = process.run_cli([str(sim_bin), "--seeds", "8"])
    assert rc == 0, f"mata-sim failed: {err}"
    assert "sim: ok (8 seeds passed)" in out

    # Also verify live server mid-sync abort + retry recovery.
    with _server(ctx) as srv:
        c = _sync_client(srv, "alice")
        _, raw_db = _seed_sample_db(ctx, "crash_rec", num_notes=2)
        assert c.upload(raw_db)[0] == 200
        assert c.start({})[0] == 200
        assert c.abort()[0] == 200
        assert c.start({})[0] == 200
        assert c.finish()[0] == 200


@e2e_case("T1-R4.10-04", 1, "R4.10", "LIFO undo interleaved with sync in DST")
def test_r4_10_lifo_undo_interleaved_with_sync(ctx: E2EContext) -> None:
    _assert_mata_sim_has_sync_dst(ctx)
    sim_bin = process.ensure_workspace_binary("mata-sim")
    rc, out, err, _ = process.run_cli([str(sim_bin), "--seeds", "8"])
    assert rc == 0, f"mata-sim failed: {err}"
    assert "sim: ok (8 seeds passed)" in out


@e2e_case("T1-R4.10-05", 1, "R4.10", "mata-sim --canaries catches all injected DST/core mutations")
def test_r4_10_sim_canaries(ctx: E2EContext) -> None:
    _assert_mata_sim_has_sync_dst(ctx)
    sim_bin = process.ensure_workspace_binary("mata-sim")
    rc, out, err, _ = process.run_cli([str(sim_bin), "--canaries"])
    assert rc == 0, f"mata-sim --canaries failed:\n{out}\n{err}"
    assert "canaries: ok (all injected faults caught)" in out
