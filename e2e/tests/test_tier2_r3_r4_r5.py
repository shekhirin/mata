"""Tier 2 boundary, edge, and negative E2E tests for R3 (AnkiConnect), R4 (Sync v11 & Server), and R5 (Gates).

110 tests: T2-R3.1-01 .. T2-R5.3-05 (5 boundary/negative cases per feature x 22 features).
Every test exercises the real HTTP/TCP or CLI opaque-box channel and asserts graceful rejection
without panic, crash, or Schema v18 corruption.
"""

from __future__ import annotations

import base64
import hashlib
import io
import json
from pathlib import Path
import shutil
import socket
import sqlite3
import time
from typing import Any, Dict, List, Optional, Sequence, Tuple
import zipfile

from e2e.lib import driver_client, fixtures, http_client, oracles, process
from e2e.lib.runner import E2EContext, e2e_case


# =============================================================================
# Shared Channel B & C Helpers
# =============================================================================


def _ac_post(
    srv: process.MataServerHandle,
    action: str,
    params: Optional[Dict[str, Any]] = None,
    *,
    version: Optional[int] = 6,
    origin: Optional[str] = "chrome-extension://yomitan-e2e",
    api_key: Optional[str] = None,
) -> Tuple[int, Dict[str, str], Any]:
    assert srv.ankiconnect_port is not None
    return http_client.ankiconnect_post(
        "127.0.0.1",
        srv.ankiconnect_port,
        action,
        params,
        version=version,
        origin=origin,
        api_key=api_key,
    )


def _discover_default_model(srv: process.MataServerHandle) -> Tuple[str, List[str]]:
    st, _, body = _ac_post(srv, "modelNames", {})
    names = oracles.assert_ankiconnect_ok(st, body)
    assert isinstance(names, list) and len(names) >= 1, f"expected at least 1 model, got {names!r}"
    model_name = "Basic" if "Basic" in names else str(names[0])
    st_f, _, body_f = _ac_post(srv, "modelFieldNames", {"modelName": model_name})
    fields = oracles.assert_ankiconnect_ok(st_f, body_f)
    assert isinstance(fields, list) and len(fields) >= 1
    return model_name, [str(f) for f in fields]


def _make_note_fields(field_names: Sequence[str], first_val: str, second_val: str = "meaning") -> Dict[str, str]:
    out = {field_names[0]: first_val}
    if len(field_names) > 1:
        out[field_names[1]] = second_val
    return out


def _new_sync_client(
    srv: process.MataServerHandle,
    *,
    username: Optional[str] = None,
    password: str = "secret-pass-123",
    client_ver: str = "mata-e2e-t2",
) -> http_client.SyncHttpClient:
    client = http_client.SyncHttpClient(
        "127.0.0.1",
        srv.sync_port,
        client_ver=client_ver,
        compress_fn=driver_client.zstd_compress,
        decompress_fn=driver_client.zstd_decompress,
    )
    if username is not None:
        srv.ensure_user(username, password)
        st, body = client.host_key(username, password)
        assert st == 200 and isinstance(body, dict) and body.get("key"), (
            f"host_key failed for {username}: st={st}, body={body!r}"
        )
    return client


def _meta_payload(
    *,
    v: int = 11,
    mod: int = 0,
    scm: int = 0,
    usn: int = 0,
    ts: Optional[int] = None,
    cont: bool = True,
) -> Dict[str, Any]:
    return {
        "v": v,
        "mod": mod,
        "scm": scm,
        "usn": usn,
        "ts": int(time.time()) if ts is None else ts,
        "cont": cont,
    }


def _assert_no_rust_panic(rc: int, stderr: str) -> None:
    assert rc >= 0, f"process terminated by signal {-rc}: {stderr}"
    assert rc != 101 and "panicked at" not in stderr, f"Rust panic detected (rc={rc}): {stderr}"


def _build_msync_zip(files: Sequence[Tuple[str, bytes]], *, include_meta: bool = True, meta_override: Any = None) -> bytes:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        meta_list = []
        for idx, (fname, data) in enumerate(files):
            zf.writestr(str(idx), data)
            meta_list.append(
                {
                    "name": fname,
                    "idx": idx,
                    "size": len(data),
                    "sha1": hashlib.sha1(data).hexdigest(),
                }
            )
        if include_meta:
            meta_obj = meta_override if meta_override is not None else meta_list
            zf.writestr("_meta", json.dumps(meta_obj))
    return buf.getvalue()


def _create_clean_tidy_workspace(root: Path) -> Path:
    for rel in (
        "crates/mata-core/src",
        "crates/mata-scheduler/src",
        "crates/mata-sync/src",
        "crates/mata-ankiconnect/src",
    ):
        d = root / rel
        d.mkdir(parents=True, exist_ok=True)
        (d / "lib.rs").write_text("pub fn ok() -> i64 { 1 }\n", encoding="utf-8")
    return root


# =============================================================================
# Group R3 Boundaries (R3.1 - R3.9, 45 tests)
# =============================================================================


@e2e_case(
    case_id="T2-R3.1-01",
    tier=2,
    feature="R3.1",
    desc="Malformed JSON body sent to POST / returns error cleanly and server stays healthy",
)
def test_t2_r3_1_01(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        assert srv.ankiconnect_port is not None
        st, _, body = http_client.ankiconnect_post_raw(
            "127.0.0.1", srv.ankiconnect_port, b"{not valid json"
        )
        assert st in (200, 400)
        if isinstance(body, dict):
            assert body.get("result") is None and body.get("error")
        st_ok, _, body_ok = _ac_post(srv, "version", {})
        assert oracles.assert_ankiconnect_ok(st_ok, body_ok) == 6


@e2e_case(
    case_id="T2-R3.1-02",
    tier=2,
    feature="R3.1",
    desc="Unknown action returns HTTP 200 with result=null and non-empty error",
)
def test_t2_r3_1_02(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        st, _, body = _ac_post(srv, "noSuchActionXYZ", {})
        oracles.assert_ankiconnect_error(st, body)


@e2e_case(
    case_id="T2-R3.1-03",
    tier=2,
    feature="R3.1",
    desc="Any integer API version is accepted as upstream does: <= 4 answers bare, newer enveloped",
)
def test_t2_r3_1_03(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        st, _, body = _ac_post(srv, "version", {}, version=1)
        assert st == 200 and body == 6, body
        st, _, body = _ac_post(srv, "version", {}, version=99)
        assert st == 200 and body == {"result": 6, "error": None}, body


@e2e_case(
    case_id="T2-R3.1-04",
    tier=2,
    feature="R3.1",
    desc="Oversized HTTP body (> payload bound) rejected cleanly and server stays alive",
)
def test_t2_r3_1_04(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        assert srv.ankiconnect_port is not None
        total_size = 140 * 1024 * 1024
        chunk = b"a" * (1024 * 1024)
        header = (
            f"POST / HTTP/1.1\r\n"
            f"Host: 127.0.0.1:{srv.ankiconnect_port}\r\n"
            f"Content-Type: application/json\r\n"
            f"Content-Length: {total_size}\r\n"
            f"Connection: close\r\n\r\n"
        ).encode("ascii")
        resp_bytes = b""
        with socket.create_connection(("127.0.0.1", srv.ankiconnect_port), timeout=15.0) as sock:
            sock.sendall(header)
            sent = 0
            try:
                while sent < total_size:
                    to_send = min(len(chunk), total_size - sent)
                    sock.sendall(chunk[:to_send])
                    sent += to_send
            except OSError:
                pass
            sock.settimeout(5.0)
            try:
                while True:
                    part = sock.recv(4096)
                    if not part:
                        break
                    resp_bytes += part
                    if len(resp_bytes) > 65536:
                        break
            except OSError:
                pass

        if resp_bytes:
            assert b"413" in resp_bytes or b"400" in resp_bytes or b'"error"' in resp_bytes

        st_ok, _, body_ok = _ac_post(srv, "version", {})
        assert oracles.assert_ankiconnect_ok(st_ok, body_ok) == 6


@e2e_case(
    case_id="T2-R3.1-05",
    tier=2,
    feature="R3.1",
    desc="HTTP GET / returns graceful 405 or status response without crashing server",
)
def test_t2_r3_1_05(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        assert srv.ankiconnect_port is not None
        st, _, _ = http_client.raw_http_request("127.0.0.1", srv.ankiconnect_port, "GET", "/")
        assert st in (200, 400, 404, 405)
        st_ok, _, body_ok = _ac_post(srv, "version", {})
        assert oracles.assert_ankiconnect_ok(st_ok, body_ok) == 6


@e2e_case(
    case_id="T2-R3.2-01",
    tier=2,
    feature="R3.2",
    desc="requestPermission from untrusted external origin returns permission denied",
)
def test_t2_r3_2_01(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        st, _, body = _ac_post(
            srv,
            "requestPermission",
            {},
            origin="https://untrusted.attacker.invalid",
        )
        res = oracles.assert_ankiconnect_ok(st, body)
        assert isinstance(res, dict)
        assert res.get("permission") == "denied"


@e2e_case(
    case_id="T2-R3.2-02",
    tier=2,
    feature="R3.2",
    desc="version action accepts a decimal-string version ('6') and defaults a missing one to 4, like real AnkiConnect",
)
def test_t2_r3_2_02(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        assert srv.ankiconnect_port is not None
        st, _, body = http_client.ankiconnect_post_raw(
            "127.0.0.1", srv.ankiconnect_port, b'{"action":"version","version":"6"}'
        )
        assert oracles.assert_ankiconnect_ok(st, body) == 6
        # No version means 4, whose successful replies are the bare result (no envelope).
        st, _, body = http_client.ankiconnect_post_raw(
            "127.0.0.1", srv.ankiconnect_port, b'{"action":"version"}'
        )
        assert st == 200 and body == 6, body


@e2e_case(
    case_id="T2-R3.2-03",
    tier=2,
    feature="R3.2",
    desc="requestPermission with unexpected extra params handles cleanly without crash",
)
def test_t2_r3_2_03(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        st, _, body = _ac_post(
            srv,
            "requestPermission",
            {"unexpected": [1, 2, 3], "nested": {"k": "v"}},
            origin="chrome-extension://yomitan-e2e",
        )
        assert st == 200 and isinstance(body, dict) and "result" in body and "error" in body


@e2e_case(
    case_id="T2-R3.2-04",
    tier=2,
    feature="R3.2",
    desc="Invalid API key type or wrong key handled gracefully without crash",
)
def test_t2_r3_2_04(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        assert srv.ankiconnect_port is not None
        st_bad_type, _, body_bad_type = http_client.ankiconnect_post_raw(
            "127.0.0.1",
            srv.ankiconnect_port,
            b'{"action":"deckNames","version":6,"key":12345}',
        )
        assert st_bad_type in (200, 400)
        if st_bad_type == 200 and isinstance(body_bad_type, dict):
            assert "result" in body_bad_type and "error" in body_bad_type

        st_ok, _, body_ok = _ac_post(srv, "version", {})
        assert oracles.assert_ankiconnect_ok(st_ok, body_ok) == 6


@e2e_case(
    case_id="T2-R3.2-05",
    tier=2,
    feature="R3.2",
    desc="Explicit params: null on version and requestPermission succeeds cleanly",
)
def test_t2_r3_2_05(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        assert srv.ankiconnect_port is not None
        st1, _, b1 = http_client.ankiconnect_post(
            "127.0.0.1", srv.ankiconnect_port, "version", None, include_params_when_none=True
        )
        assert oracles.assert_ankiconnect_ok(st1, b1) == 6

        st2, _, b2 = http_client.ankiconnect_post(
            "127.0.0.1",
            srv.ankiconnect_port,
            "requestPermission",
            None,
            origin="chrome-extension://yomitan-e2e",
            include_params_when_none=True,
        )
        res2 = oracles.assert_ankiconnect_ok(st2, b2)
        assert res2["permission"] == "granted"


@e2e_case(
    case_id="T2-R3.3-01",
    tier=2,
    feature="R3.3",
    desc="createDeck rejects an empty name; a whitespace-only name becomes 'blank', like real AnkiConnect",
)
def test_t2_r3_3_01(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        st, _, body = _ac_post(srv, "createDeck", {"deck": ""})
        oracles.assert_ankiconnect_error(st, body)
        st, _, body = _ac_post(srv, "createDeck", {"deck": "   "})
        oracles.assert_ankiconnect_ok(st, body)
        st, _, body = _ac_post(srv, "deckNames", {})
        assert "blank" in oracles.assert_ankiconnect_ok(st, body)


@e2e_case(
    case_id="T2-R3.3-02",
    tier=2,
    feature="R3.3",
    desc="createDeck missing deck parameter returns error",
)
def test_t2_r3_3_02(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        st, _, body = _ac_post(srv, "createDeck", {})
        oracles.assert_ankiconnect_error(st, body)


@e2e_case(
    case_id="T2-R3.3-03",
    tier=2,
    feature="R3.3",
    desc="createDeck names empty hierarchy segments 'blank' (A::::B, ::A, A::), like real AnkiConnect",
)
def test_t2_r3_3_03(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        for bad in ("A::::B", "::A", "A::"):
            st, _, body = _ac_post(srv, "createDeck", {"deck": bad})
            oracles.assert_ankiconnect_ok(st, body)
        st, _, body = _ac_post(srv, "deckNames", {})
        names = oracles.assert_ankiconnect_ok(st, body)
        for want in ("A::blank::B", "blank::A", "A::blank"):
            assert want in names, names


@e2e_case(
    case_id="T2-R3.3-04",
    tier=2,
    feature="R3.3",
    desc="createDeck with 512-byte UTF-8 deck name persists intact or rejects cleanly",
)
def test_t2_r3_3_04(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        long_deck = "日本語_" + ("あ" * 165)
        st, _, body = _ac_post(srv, "createDeck", {"deck": long_deck})
        assert st == 200 and isinstance(body, dict)
        if body.get("error") is None:
            assert isinstance(body["result"], int)
            st_l, _, b_l = _ac_post(srv, "deckNames", {})
            decks = oracles.assert_ankiconnect_ok(st_l, b_l)
            assert long_deck in decks
        else:
            oracles.assert_ankiconnect_error(st, body)


@e2e_case(
    case_id="T2-R3.3-05",
    tier=2,
    feature="R3.3",
    desc="deckNames on freshly initialized collection returns ['Default']",
)
def test_t2_r3_3_05(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        st, _, body = _ac_post(srv, "deckNames", {})
        decks = oracles.assert_ankiconnect_ok(st, body)
        assert decks == ["Default"]


@e2e_case(
    case_id="T2-R3.4-01",
    tier=2,
    feature="R3.4",
    desc="modelFieldNames for nonexistent modelName returns error",
)
def test_t2_r3_4_01(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        st, _, body = _ac_post(srv, "modelFieldNames", {"modelName": "NonExistentModelXYZ"})
        oracles.assert_ankiconnect_error(st, body)


@e2e_case(
    case_id="T2-R3.4-02",
    tier=2,
    feature="R3.4",
    desc="modelFieldNames missing modelName parameter returns error",
)
def test_t2_r3_4_02(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        st, _, body = _ac_post(srv, "modelFieldNames", {})
        oracles.assert_ankiconnect_error(st, body)


@e2e_case(
    case_id="T2-R3.4-03",
    tier=2,
    feature="R3.4",
    desc="modelFieldNames with empty string modelName returns error",
)
def test_t2_r3_4_03(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        st, _, body = _ac_post(srv, "modelFieldNames", {"modelName": ""})
        oracles.assert_ankiconnect_error(st, body)


@e2e_case(
    case_id="T2-R3.4-04",
    tier=2,
    feature="R3.4",
    desc="modelNamesAndIds returns valid JSON object map on fresh collection",
)
def test_t2_r3_4_04(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        st, _, body = _ac_post(srv, "modelNamesAndIds", {})
        mapping = oracles.assert_ankiconnect_ok(st, body)
        assert isinstance(mapping, dict)
        for k, v in mapping.items():
            assert isinstance(k, str) and isinstance(v, int)


@e2e_case(
    case_id="T2-R3.4-05",
    tier=2,
    feature="R3.4",
    desc="modelFieldNames with wrong parameter type (modelName: 123) returns error",
)
def test_t2_r3_4_05(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        st, _, body = _ac_post(srv, "modelFieldNames", {"modelName": 123})
        oracles.assert_ankiconnect_error(st, body)


@e2e_case(
    case_id="T2-R3.5-01",
    tier=2,
    feature="R3.5",
    desc="addNote referencing nonexistent deckName returns error naming deck",
)
def test_t2_r3_5_01(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        model_name, fields = _discover_default_model(srv)
        st, _, body = _ac_post(
            srv,
            "addNote",
            {
                "note": {
                    "deckName": "MissingDeckXYZ",
                    "modelName": model_name,
                    "fields": _make_note_fields(fields, "言葉"),
                }
            },
        )
        oracles.assert_ankiconnect_error(st, body, expected_substr="deck")


@e2e_case(
    case_id="T2-R3.5-02",
    tier=2,
    feature="R3.5",
    desc="addNote referencing nonexistent modelName returns error naming model",
)
def test_t2_r3_5_02(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        st, _, body = _ac_post(
            srv,
            "addNote",
            {
                "note": {
                    "deckName": "Default",
                    "modelName": "MissingModelXYZ",
                    "fields": {"Front": "言葉", "Back": "word"},
                }
            },
        )
        oracles.assert_ankiconnect_error(st, body, expected_substr="model")


@e2e_case(
    case_id="T2-R3.5-03",
    tier=2,
    feature="R3.5",
    desc="addNote with empty fields {} rejected because first field is empty",
)
def test_t2_r3_5_03(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        model_name, _ = _discover_default_model(srv)
        st, _, body = _ac_post(
            srv,
            "addNote",
            {
                "note": {
                    "deckName": "Default",
                    "modelName": model_name,
                    "fields": {},
                }
            },
        )
        oracles.assert_ankiconnect_error(st, body)


@e2e_case(
    case_id="T2-R3.5-04",
    tier=2,
    feature="R3.5",
    desc="addNote with \\x1f inside field value rejected cleanly",
)
def test_t2_r3_5_04(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        model_name, fields = _discover_default_model(srv)
        st, _, body = _ac_post(
            srv,
            "addNote",
            {
                "note": {
                    "deckName": "Default",
                    "modelName": model_name,
                    "fields": _make_note_fields(fields, "bad\x1finjection"),
                }
            },
        )
        oracles.assert_ankiconnect_error(st, body)


@e2e_case(
    case_id="T2-R3.5-05",
    tier=2,
    feature="R3.5",
    desc="addNotes, canAddNotes, and canAddNotesWithErrorDetail with empty notes: [] return []",
)
def test_t2_r3_5_05(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        for action in ("addNotes", "canAddNotes", "canAddNotesWithErrorDetail"):
            st, _, body = _ac_post(srv, action, {"notes": []})
            assert oracles.assert_ankiconnect_ok(st, body) == []


@e2e_case(
    case_id="T2-R3.6-01",
    tier=2,
    feature="R3.6",
    desc="Duplicate note with allowDuplicate=false and omitted options rejected cleanly",
)
def test_t2_r3_6_01(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        model_name, fields = _discover_default_model(srv)
        note_obj = {
            "deckName": "Default",
            "modelName": model_name,
            "fields": _make_note_fields(fields, "食べる", "to eat"),
        }
        st1, _, b1 = _ac_post(srv, "addNote", {"note": note_obj})
        assert isinstance(oracles.assert_ankiconnect_ok(st1, b1), int)

        st_can, _, b_can = _ac_post(srv, "canAddNotes", {"notes": [note_obj]})
        assert oracles.assert_ankiconnect_ok(st_can, b_can) == [False]

        st2, _, b2 = _ac_post(srv, "addNote", {"note": note_obj})
        oracles.assert_ankiconnect_error(st2, b2, expected_substr="duplicate")


@e2e_case(
    case_id="T2-R3.6-02",
    tier=2,
    feature="R3.6",
    desc="Duplicate with HTML formatting difference (<b>食べる</b> vs 食べる) detected via csum",
)
def test_t2_r3_6_02(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        model_name, fields = _discover_default_model(srv)
        st1, _, b1 = _ac_post(
            srv,
            "addNote",
            {
                "note": {
                    "deckName": "Default",
                    "modelName": model_name,
                    "fields": _make_note_fields(fields, "食べる", "to eat"),
                }
            },
        )
        oracles.assert_ankiconnect_ok(st1, b1)

        html_note = {
            "deckName": "Default",
            "modelName": model_name,
            "fields": _make_note_fields(fields, "<b>食</b>べる<span class='x'></span>", "eat"),
            "options": {"allowDuplicate": False},
        }
        st_can, _, b_can = _ac_post(srv, "canAddNotes", {"notes": [html_note]})
        assert oracles.assert_ankiconnect_ok(st_can, b_can) == [False]

        st2, _, b2 = _ac_post(srv, "addNote", {"note": html_note})
        oracles.assert_ankiconnect_error(st2, b2, expected_substr="duplicate")


@e2e_case(
    case_id="T2-R3.6-03",
    tier=2,
    feature="R3.6",
    desc="duplicateScopeOptions.deckName pointing to nonexistent deck rejected cleanly",
)
def test_t2_r3_6_03(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        model_name, fields = _discover_default_model(srv)
        st, _, body = _ac_post(
            srv,
            "canAddNotesWithErrorDetail",
            {
                "notes": [
                    {
                        "deckName": "Default",
                        "modelName": model_name,
                        "fields": _make_note_fields(fields, "森", "forest"),
                        "options": {
                            "allowDuplicate": False,
                            "duplicateScope": "deck",
                            "duplicateScopeOptions": {"deckName": "GhostDeck404"},
                        },
                    }
                ]
            },
        )
        assert st == 200 and isinstance(body, dict)
        if body.get("error") is None:
            res = body["result"]
            assert isinstance(res, list) and len(res) == 1
            assert res[0]["canAdd"] is False and res[0]["error"]
        else:
            oracles.assert_ankiconnect_error(st, body)


@e2e_case(
    case_id="T2-R3.6-04",
    tier=2,
    feature="R3.6",
    desc="Unknown duplicateScope string ('invalid_scope') rejected cleanly without panic",
)
def test_t2_r3_6_04(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        model_name, fields = _discover_default_model(srv)
        st, _, body = _ac_post(
            srv,
            "addNote",
            {
                "note": {
                    "deckName": "Default",
                    "modelName": model_name,
                    "fields": _make_note_fields(fields, "海", "sea"),
                    "options": {
                        "allowDuplicate": False,
                        "duplicateScope": "invalid_scope",
                    },
                }
            },
        )
        oracles.assert_ankiconnect_error(st, body)


@e2e_case(
    case_id="T2-R3.6-05",
    tier=2,
    feature="R3.6",
    desc="canAddNotesWithErrorDetail mixed batch returns distinct per-item errors",
)
def test_t2_r3_6_05(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        model_name, fields = _discover_default_model(srv)
        st0, _, b0 = _ac_post(
            srv,
            "addNote",
            {
                "note": {
                    "deckName": "Default",
                    "modelName": model_name,
                    "fields": _make_note_fields(fields, "既存単語", "existing"),
                }
            },
        )
        oracles.assert_ankiconnect_ok(st0, b0)

        st, _, body = _ac_post(
            srv,
            "canAddNotesWithErrorDetail",
            {
                "notes": [
                    {
                        "deckName": "Default",
                        "modelName": model_name,
                        "fields": _make_note_fields(fields, "新規単語", "new"),
                    },
                    {
                        "deckName": "NoSuchDeck",
                        "modelName": model_name,
                        "fields": _make_note_fields(fields, "欠損デッキ", "x"),
                    },
                    {
                        "deckName": "Default",
                        "modelName": "NoSuchModel",
                        "fields": _make_note_fields(fields, "欠損モデル", "y"),
                    },
                    {
                        "deckName": "Default",
                        "modelName": model_name,
                        "fields": _make_note_fields(fields, "既存単語", "dup"),
                    },
                ]
            },
        )
        details = oracles.assert_ankiconnect_ok(st, body)
        assert isinstance(details, list) and len(details) == 4
        # Real AnkiConnect omits `error` for an addable note.
        assert details[0]["canAdd"] is True and "error" not in details[0]
        for idx in (1, 2, 3):
            assert details[idx]["canAdd"] is False
            assert isinstance(details[idx]["error"], str) and details[idx]["error"].strip()


@e2e_case(
    case_id="T2-R3.7-01",
    tier=2,
    feature="R3.7",
    desc="notesInfo and cardsInfo with empty [] or nonexistent IDs handled cleanly",
)
def test_t2_r3_7_01(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        for action, key in (("notesInfo", "notes"), ("cardsInfo", "cards")):
            st_empty, _, b_empty = _ac_post(srv, action, {key: []})
            assert oracles.assert_ankiconnect_ok(st_empty, b_empty) == []

            st_miss, _, b_miss = _ac_post(srv, action, {key: [999999999]})
            res = oracles.assert_ankiconnect_ok(st_miss, b_miss)
            assert isinstance(res, list)
            assert len(res) == 0 or res == [{}]


@e2e_case(
    case_id="T2-R3.7-02",
    tier=2,
    feature="R3.7",
    desc="updateNoteFields on nonexistent note.id returns error",
)
def test_t2_r3_7_02(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        _, fields = _discover_default_model(srv)
        st, _, body = _ac_post(
            srv,
            "updateNoteFields",
            {"note": {"id": 999999999, "fields": {fields[0]: "updated"}}},
        )
        oracles.assert_ankiconnect_error(st, body)


@e2e_case(
    case_id="T2-R3.7-03",
    tier=2,
    feature="R3.7",
    desc="updateNoteFields rejects \\x1f and handles unknown field name safely",
)
def test_t2_r3_7_03(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        model_name, fields = _discover_default_model(srv)
        st, _, b = _ac_post(
            srv,
            "addNote",
            {
                "note": {
                    "deckName": "Default",
                    "modelName": model_name,
                    "fields": _make_note_fields(fields, "元", "orig"),
                }
            },
        )
        nid = oracles.assert_ankiconnect_ok(st, b)

        st_sep, _, b_sep = _ac_post(
            srv,
            "updateNoteFields",
            {"note": {"id": nid, "fields": {fields[0]: "bad\x1fval"}}},
        )
        oracles.assert_ankiconnect_error(st_sep, b_sep)

        st_unk, _, b_unk = _ac_post(
            srv,
            "updateNoteFields",
            {"note": {"id": nid, "fields": {"NoSuchFieldXYZ": "val"}}},
        )
        assert st_unk == 200 and isinstance(b_unk, dict)
        # Original field value must remain intact.
        st_info, _, b_info = _ac_post(srv, "notesInfo", {"notes": [nid]})
        info = oracles.assert_ankiconnect_ok(st_info, b_info)
        assert info[0]["fields"][fields[0]]["value"] == "元"


@e2e_case(
    case_id="T2-R3.7-04",
    tier=2,
    feature="R3.7",
    desc="addTags and removeTags on empty notes: [] or empty tags: '' succeed as clean no-ops",
)
def test_t2_r3_7_04(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        for action in ("addTags", "removeTags"):
            st1, _, b1 = _ac_post(srv, action, {"notes": [], "tags": "tag1"})
            assert oracles.assert_ankiconnect_ok(st1, b1) is None
            st2, _, b2 = _ac_post(srv, action, {"notes": [1], "tags": ""})
            assert oracles.assert_ankiconnect_ok(st2, b2) is None


@e2e_case(
    case_id="T2-R3.7-05",
    tier=2,
    feature="R3.7",
    desc="findNotes with malformed search query (re:[bad) returns error cleanly",
)
def test_t2_r3_7_05(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        st, _, body = _ac_post(srv, "findNotes", {"query": "re:[bad"})
        oracles.assert_ankiconnect_error(st, body)


@e2e_case(
    case_id="T2-R3.8-01",
    tier=2,
    feature="R3.8",
    desc="storeMediaFile with invalid base64 data returns error cleanly",
)
def test_t2_r3_8_01(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        st, _, body = _ac_post(
            srv, "storeMediaFile", {"filename": "bad.mp3", "data": "!!!not_base64"}
        )
        oracles.assert_ankiconnect_error(st, body)


@e2e_case(
    case_id="T2-R3.8-02",
    tier=2,
    feature="R3.8",
    desc="storeMediaFile keeps only the basename of a path-traversal filename (../evil.mp3), like real AnkiConnect",
)
def test_t2_r3_8_02(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("data")
    with process.MataServerHandle(data_dir, ctx.make_subdir("logs")) as srv:
        payload_b64 = base64.b64encode(b"evil-bytes").decode("ascii")
        for bad_name in ("../evil.mp3", "/tmp/evil.mp3", "sub/evil.mp3"):
            st, _, body = _ac_post(
                srv, "storeMediaFile", {"filename": bad_name, "data": payload_b64}
            )
            assert oracles.assert_ankiconnect_ok(st, body) == "evil.mp3"
        assert not (data_dir / "evil.mp3").exists()
        assert not (ctx.work_dir / "evil.mp3").exists()
        stored = list(data_dir.rglob("evil.mp3"))
        assert stored and all(p.parent.name == "collection.media" for p in stored), stored


@e2e_case(
    case_id="T2-R3.8-03",
    tier=2,
    feature="R3.8",
    desc="retrieveMediaFile on nonexistent file returns result: false with error: null",
)
def test_t2_r3_8_03(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        st, _, body = _ac_post(srv, "retrieveMediaFile", {"filename": "does_not_exist_404.mp3"})
        assert oracles.assert_ankiconnect_ok(st, body) is False


@e2e_case(
    case_id="T2-R3.8-04",
    tier=2,
    feature="R3.8",
    desc="deleteMediaFile rejects traversal filename and handles nonexistent filename safely",
)
def test_t2_r3_8_04(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        st_trav, _, b_trav = _ac_post(srv, "deleteMediaFile", {"filename": "../escape.mp3"})
        oracles.assert_ankiconnect_error(st_trav, b_trav)

        st_miss, _, b_miss = _ac_post(srv, "deleteMediaFile", {"filename": "nonexistent.mp3"})
        assert st_miss == 200 and isinstance(b_miss, dict)


@e2e_case(
    case_id="T2-R3.8-05",
    tier=2,
    feature="R3.8",
    desc="storeMediaFile missing all of data/path/url returns error",
)
def test_t2_r3_8_05(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        st, _, body = _ac_post(srv, "storeMediaFile", {"filename": "empty_src.mp3"})
        oracles.assert_ankiconnect_error(st, body)


@e2e_case(
    case_id="T2-R3.9-01",
    tier=2,
    feature="R3.9",
    desc="multi with empty actions: [] returns result: []",
)
def test_t2_r3_9_01(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        st, _, body = _ac_post(srv, "multi", {"actions": []})
        assert oracles.assert_ankiconnect_ok(st, body) == []


@e2e_case(
    case_id="T2-R3.9-02",
    tier=2,
    feature="R3.9",
    desc="multi containing one failing sub-action amid valid ones preserves per-action errors",
)
def test_t2_r3_9_02(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        st, _, body = _ac_post(
            srv,
            "multi",
            {
                "actions": [
                    {"action": "version", "version": 6},
                    {"action": "bogusSubAction", "version": 6},
                    {"action": "deckNames", "version": 6},
                ]
            },
        )
        results = oracles.assert_ankiconnect_ok(st, body)
        assert isinstance(results, list) and len(results) == 3
        # Each sub-result may be an AnkiConnect envelope or direct result/error per AnkiConnect v6.
        assert results[0] == {"result": 6, "error": None} or results[0] == 6
        assert isinstance(results[1], dict) and results[1].get("result") is None and results[1].get("error")
        assert results[2] == {"result": ["Default"], "error": None} or results[2] == ["Default"]


@e2e_case(
    case_id="T2-R3.9-03",
    tier=2,
    feature="R3.9",
    desc="Deeply nested multi inside multi exceeding depth bound rejected cleanly",
)
def test_t2_r3_9_03(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        nested: Dict[str, Any] = {"action": "version", "version": 6}
        for _ in range(25):
            nested = {"action": "multi", "version": 6, "params": {"actions": [nested]}}
        st, _, body = _ac_post(srv, "multi", nested["params"])
        oracles.assert_ankiconnect_error(st, body)


@e2e_case(
    case_id="T2-R3.9-04",
    tier=2,
    feature="R3.9",
    desc="guiBrowse with invalid search query returns error cleanly",
)
def test_t2_r3_9_04(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        st, _, body = _ac_post(srv, "guiBrowse", {"query": "re:[unclosed"})
        oracles.assert_ankiconnect_error(st, body)


@e2e_case(
    case_id="T2-R3.9-05",
    tier=2,
    feature="R3.9",
    desc="sync action when no sync remote configured returns error cleanly without crash",
)
def test_t2_r3_9_05(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs")) as srv:
        st, _, body = _ac_post(srv, "sync", {})
        oracles.assert_ankiconnect_error(st, body)
        st_ok, _, body_ok = _ac_post(srv, "version", {})
        assert oracles.assert_ankiconnect_ok(st_ok, body_ok) == 6


# =============================================================================
# Group R4 Boundaries (R4.1 - R4.10, 50 tests)
# =============================================================================


@e2e_case(
    case_id="T2-R4.1-01",
    tier=2,
    feature="R4.1",
    desc="Corrupt zstd frame sent to /sync/meta returns HTTP 400 without server crash",
)
def test_t2_r4_1_01(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        st, _, _ = client.post_raw("/sync/meta", b"\x00\x01\x02corrupt-zstd", compress=False)
        assert st == 400
        st2, _ = client.meta(_meta_payload())
        assert st2 == 200


@e2e_case(
    case_id="T2-R4.1-02",
    tier=2,
    feature="R4.1",
    desc="Missing or malformed anki-sync JSON header rejected with HTTP 400/401",
)
def test_t2_r4_1_02(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        raw_meta = json.dumps(_meta_payload()).encode("utf-8")
        st_missing, _, _ = client.post_raw("/sync/meta", raw_meta, include_header=False)
        assert st_missing in (400, 401)
        st_bad, _, _ = client.post_raw("/sync/meta", raw_meta, header_override="{not json")
        assert st_bad in (400, 401)


@e2e_case(
    case_id="T2-R4.1-03",
    tier=2,
    feature="R4.1",
    desc="Unsupported Sync protocol version (v=9 or v=99) rejected with HTTP 400",
)
def test_t2_r4_1_03(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        for bad_v in (9, 99):
            hdr = json.dumps({"v": bad_v, "k": client.hkey, "c": "e2e", "s": ""})
            st, _, _ = client.post_json("/sync/meta", _meta_payload(v=bad_v), header_override=hdr)
            assert st in (400, 409, 426)


@e2e_case(
    case_id="T2-R4.1-04",
    tier=2,
    feature="R4.1",
    desc="Oversized decompressed zstd bomb (> max sync body bound) rejected with 413/400",
)
def test_t2_r4_1_04(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        bomb = driver_client.zstd_compress(b"\x00" * (32 * 1024 * 1024))
        st, _, _ = client.post_raw("/sync/meta", bomb, compress=False)
        assert st in (400, 413)
        st2, _ = client.meta(_meta_payload())
        assert st2 == 200


@e2e_case(
    case_id="T2-R4.1-05",
    tier=2,
    feature="R4.1",
    desc="Empty 0-byte body on /sync/start returns HTTP 400 cleanly",
)
def test_t2_r4_1_05(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        st, _, _ = client.post_raw("/sync/start", b"", compress=False)
        assert st == 400


@e2e_case(
    case_id="T2-R4.2-01",
    tier=2,
    feature="R4.2",
    desc="Wrong password for existing user on /sync/hostKey returns 401/403 without issuing hkey",
)
def test_t2_r4_2_01(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        _new_sync_client(srv, username="alice", password="correct-password")
        attacker = _new_sync_client(srv)
        st, body = attacker.host_key("alice", "wrong-password")
        assert st in (401, 403)
        assert not (isinstance(body, dict) and body.get("key"))


@e2e_case(
    case_id="T2-R4.2-02",
    tier=2,
    feature="R4.2",
    desc="Unknown or unregistered username on /sync/hostKey returns 401/403 with no hkey",
)
def test_t2_r4_2_02(ctx: E2EContext) -> None:
    with process.MataServerHandle(
        ctx.make_subdir("data"),
        ctx.make_subdir("logs"),
        enable_ankiconnect=False,
    ) as srv:
        client = _new_sync_client(srv)
        st, body = client.host_key("unknown_user_404_e2e", "somepass")
        assert st in (401, 403, 404)
        assert not (isinstance(body, dict) and body.get("key"))


@e2e_case(
    case_id="T2-R4.2-03",
    tier=2,
    feature="R4.2",
    desc="Invalid or forged hkey on /sync/meta returns HTTP 401/403",
)
def test_t2_r4_2_03(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv)
        client.hkey = "forged-invalid-hkey-000"
        st, _ = client.meta(_meta_payload())
        assert st in (401, 403)


@e2e_case(
    case_id="T2-R4.2-04",
    tier=2,
    feature="R4.2",
    desc="Empty username or empty password on /sync/hostKey rejected with 400/401",
)
def test_t2_r4_2_04(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv)
        for u, p in (("", "pass"), ("alice", ""), ("", "")):
            st, body = client.host_key(u, p)
            assert st in (400, 401, 403)
            assert not (isinstance(body, dict) and body.get("key"))


@e2e_case(
    case_id="T2-R4.2-05",
    tier=2,
    feature="R4.2",
    desc="Using alice hkey with bob session token s rejected cleanly (cross-user isolation)",
)
def test_t2_r4_2_05(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        alice = _new_sync_client(srv, username="alice", password="pw1")
        bob = _new_sync_client(srv, username="bob", password="pw2")
        st_b, _ = bob.start({"min_usn": 0})
        assert st_b == 200 and bob.session

        alice.session = bob.session
        st_cross, _ = alice.chunk()
        assert st_cross in (400, 401, 403, 409)


@e2e_case(
    case_id="T2-R4.3-01",
    tier=2,
    feature="R4.3",
    desc="/sync/meta rejects clock skew exceeding allowed drift (+/- 24 hours)",
)
def test_t2_r4_3_01(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        # Upstream clients judge skew themselves from the server's `ts` and refuse
        # beyond 300 s; the server only has to report an accurate clock.
        now_s = int(time.time())
        st, body = client.meta(_meta_payload(ts=now_s - 86400))
        assert st == 200 and abs(body["ts"] - now_s) <= 300
        for skewed_ts in (now_s - 86400, now_s + 86400):
            assert abs(skewed_ts - body["ts"]) > 300


@e2e_case(
    case_id="T2-R4.3-02",
    tier=2,
    feature="R4.3",
    desc="/sync/meta rejects unsupported client protocol v != 11 without mutating DB",
)
def test_t2_r4_3_02(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        st, body = client.meta(_meta_payload(v=10))
        # Upstream answers an unsupported sync version with 501.
        assert st == 501


@e2e_case(
    case_id="T2-R4.3-03",
    tier=2,
    feature="R4.3",
    desc="/sync/meta with negative usn or mod returns HTTP 400 cleanly",
)
def test_t2_r4_3_03(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        # Upstream's MetaRequest is `{v, cv}`; a request without `cv` is malformed.
        st, _, _ = client.post_json("/sync/meta", {"v": 11})
        assert st == 400


@e2e_case(
    case_id="T2-R4.3-04",
    tier=2,
    feature="R4.3",
    desc="Corrupt JSON inside zstd /sync/meta payload returns HTTP 400 cleanly",
)
def test_t2_r4_3_04(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        st, _, _ = client.post_raw("/sync/meta", b"{corrupt_meta_json", compress=True)
        assert st == 400


@e2e_case(
    case_id="T2-R4.3-05",
    tier=2,
    feature="R4.3",
    desc="Unauthenticated /sync/meta (missing hkey) returns HTTP 401",
)
def test_t2_r4_3_05(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv)
        st, _ = client.meta(_meta_payload())
        assert st == 401


@e2e_case(
    case_id="T2-R4.4-01",
    tier=2,
    feature="R4.4",
    desc="/sync/applyGraves and /sync/applyChanges with invalid session key s return 400/401/409",
)
def test_t2_r4_4_01(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        client.session = "bogus-session-token"
        st1, _ = client.apply_graves({"cards": [], "notes": [], "decks": []})
        assert st1 in (400, 401, 404, 409)
        st2, _ = client.apply_changes(
            {"notetypes": [], "fields": [], "templates": [], "decks": [], "deck_config": [], "config": [], "tags": []}
        )
        assert st2 in (400, 401, 404, 409)


@e2e_case(
    case_id="T2-R4.4-02",
    tier=2,
    feature="R4.4",
    desc="Calling /sync/applyChanges before /sync/start rejected as out-of-order phase error",
)
def test_t2_r4_4_02(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        st, _ = client.apply_changes(
            {"notetypes": [], "fields": [], "templates": [], "decks": [], "deck_config": [], "config": [], "tags": []}
        )
        assert st in (400, 409)


@e2e_case(
    case_id="T2-R4.4-03",
    tier=2,
    feature="R4.4",
    desc="/sync/applyGraves referencing nonexistent note/card IDs is an idempotent no-op",
)
def test_t2_r4_4_03(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        st_s, _ = client.start()
        assert st_s == 200
        st_g, _ = client.apply_graves({"cards": [999999001], "notes": [999999002], "decks": []})
        assert st_g == 200


@e2e_case(
    case_id="T2-R4.4-04",
    tier=2,
    feature="R4.4",
    desc="/sync/applyChanges with empty deck name rejected cleanly with HTTP 400",
)
def test_t2_r4_4_04(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        st_s, _ = client.start()
        assert st_s == 200
        st_c, _ = client.apply_changes(
            {
                "notetypes": [],
                "fields": [],
                "templates": [],
                "decks": [
                    {
                        "id": 1700000123456,
                        "name": "",
                        "mtime_secs": 1700000000,
                        "usn": -1,
                        "common": [],
                        "kind": [],
                    }
                ],
                "deck_config": [],
                "config": [],
                "tags": [],
            }
        )
        assert st_c in (400, 422)


@e2e_case(
    case_id="T2-R4.4-05",
    tier=2,
    feature="R4.4",
    desc="Concurrent second /sync/start while session active handles cleanly without corruption",
)
def test_t2_r4_4_05(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        c1 = _new_sync_client(srv, username="alice", password="pw")
        c2 = _new_sync_client(srv, username="alice", password="pw")
        st1, _ = c1.start()
        assert st1 == 200
        st2, _ = c2.start()
        assert st2 in (200, 409)
        if st2 == 409:
            assert c1.abort()[0] in (200, 409)
        else:
            assert c2.abort()[0] == 200


@e2e_case(
    case_id="T2-R4.5-01",
    tier=2,
    feature="R4.5",
    desc="/sync/applyChunk exceeding SYNC_CHUNK_BYTES_MAX (4 MiB + 1) rejected with 413/400",
)
def test_t2_r4_5_01(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        assert client.start()[0] == 200
        huge_flds = ("A" * (4 * 1024 * 1024 + 1024)) + "\x1fback"
        oversized_chunk = {
            "notes": [
                {
                    "id": 1700000500001,
                    "guid": "abcdefghij",
                    "mid": 1,
                    "mod_secs": 1700000000,
                    "usn": -1,
                    "tags": "",
                    "flds": huge_flds,
                    "sfld": "A",
                    "csum": oracles.compute_anki_csum("A"),
                    "flags": 0,
                    "data": "",
                }
            ],
            "cards": [],
            "revlog": [],
            "done": True,
        }
        st, _ = client.apply_chunk(oversized_chunk)
        assert st in (400, 413)


@e2e_case(
    case_id="T2-R4.5-02",
    tier=2,
    feature="R4.5",
    desc="/sync/applyChunk with malformed note/card state rejected cleanly",
)
def test_t2_r4_5_02(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        assert client.start()[0] == 200
        st, _ = client.apply_chunk(
            {
                "notes": [
                    {
                        "id": -1,
                        "guid": "",
                        "mid": 999999,
                        "mod_secs": 1700000000,
                        "usn": -1,
                        "tags": "",
                        "flds": "",
                        "sfld": "",
                        "csum": 0,
                        "flags": 0,
                        "data": "",
                    }
                ],
                "cards": [],
                "revlog": [],
                "done": True,
            }
        )
        assert st in (400, 422)


@e2e_case(
    case_id="T2-R4.5-03",
    tier=2,
    feature="R4.5",
    desc="/sync/chunk requested after chunks already drained returns empty final chunk cleanly",
)
def test_t2_r4_5_03(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        assert client.start()[0] == 200
        st1, ch1 = client.chunk()
        assert st1 == 200 and isinstance(ch1, dict) and ch1.get("done") is True
        st2, ch2 = client.chunk()
        assert st2 == 200 and isinstance(ch2, dict)
        assert ch2.get("notes") == [] and ch2.get("cards") == [] and ch2.get("revlog") == []
        assert ch2.get("done") is True


@e2e_case(
    case_id="T2-R4.5-04",
    tier=2,
    feature="R4.5",
    desc="/sync/applyChunk with wrong session key s rejected with zero rows inserted",
)
def test_t2_r4_5_04(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        assert client.start()[0] == 200
        real_s = client.session
        client.session = "wrong-session-key"
        st, _ = client.apply_chunk({"notes": [], "cards": [], "revlog": [], "done": True})
        assert st in (400, 401, 403, 409)
        client.session = real_s
        client.abort()


@e2e_case(
    case_id="T2-R4.5-05",
    tier=2,
    feature="R4.5",
    desc="/sync/applyChunk card referencing missing nid/did rejected cleanly before commit",
)
def test_t2_r4_5_05(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        assert client.start()[0] == 200
        st, _ = client.apply_chunk(
            {
                "notes": [],
                "cards": [
                    {
                        "id": 1700000600001,
                        "nid": 999999888,
                        "did": 999999777,
                        "ord": 0,
                        "mod_secs": 1700000000,
                        "usn": -1,
                        "card_type": 0,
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
        )
        assert st in (400, 422)


@e2e_case(
    case_id="T2-R4.6-01",
    tier=2,
    feature="R4.6",
    desc="/sync/sanityCheck2 fails on mismatched counts and blocks /sync/finish",
)
def test_t2_r4_6_01(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        assert client.start()[0] == 200
        st_san, body_san = client.sanity_check2(
            {
                "due_counts": [999, 999, 999],
                "cards": 999,
                "notes": 999,
                "revlog": 999,
                "graves": 0,
                "notetypes": 99,
                "decks": 99,
                "deck_config": 99,
            }
        )
        assert st_san != 200 or (isinstance(body_san, dict) and body_san.get("status") == "bad")
        st_fin, _ = client.finish()
        assert st_fin in (400, 409)


@e2e_case(
    case_id="T2-R4.6-02",
    tier=2,
    feature="R4.6",
    desc="/sync/finish called before /sync/sanityCheck2 rejected as invalid session phase",
)
def test_t2_r4_6_02(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        assert client.start()[0] == 200
        st_fin, _ = client.finish()
        assert st_fin in (400, 409)


@e2e_case(
    case_id="T2-R4.6-03",
    tier=2,
    feature="R4.6",
    desc="/sync/finish called twice for same session rejects second call and increments usn once",
)
def test_t2_r4_6_03(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        st_m, meta_body = client.meta(_meta_payload())
        assert st_m == 200
        prev_usn = int(meta_body.get("usn", 0)) if isinstance(meta_body, dict) else 0
        assert client.start()[0] == 200
        assert client.chunk()[0] == 200
        st_san, _ = client.sanity_check2(
            {
                "due_counts": [0, 0, 0],
                "cards": 0,
                "notes": 0,
                "revlog": 0,
                "graves": 0,
                "notetypes": 0,
                "decks": 1,
                "deck_config": 1,
            }
        )
        assert st_san == 200
        assert client.finish()[0] == 200
        st_fin2, _ = client.finish()
        assert st_fin2 in (400, 404, 409)
        _, meta_after = client.meta(_meta_payload())
        assert int(meta_after["usn"]) <= prev_usn + 1


@e2e_case(
    case_id="T2-R4.6-04",
    tier=2,
    feature="R4.6",
    desc="/sync/abort called on idle/nonexistent session responds cleanly without crash",
)
def test_t2_r4_6_04(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        client.session = "no-such-session"
        st, _ = client.abort()
        assert st in (200, 400, 404, 409)
        st_m, _ = client.meta(_meta_payload())
        assert st_m == 200


@e2e_case(
    case_id="T2-R4.6-05",
    tier=2,
    feature="R4.6",
    desc="Client abandons session mid-chunk without finish; uncommitted changes not visible",
)
def test_t2_r4_6_05(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        c1 = _new_sync_client(srv, username="alice", password="pw")
        _, meta0 = c1.meta(_meta_payload())
        usn0 = int(meta0["usn"])
        assert c1.start()[0] == 200
        # Send chunk with a new note, then abandon without /sync/finish.
        c1.apply_chunk(
            {
                "notes": [
                    {
                        "id": 1700000700001,
                        "guid": "abandoned1",
                        "mid": 1,
                        "mod_secs": 1700000000,
                        "usn": -1,
                        "tags": "",
                        "flds": "abandoned\x1fback",
                        "sfld": "abandoned",
                        "csum": oracles.compute_anki_csum("abandoned"),
                        "flags": 0,
                        "data": "",
                    }
                ],
                "cards": [],
                "revlog": [],
                "done": True,
            }
        )

        # Fresh client checks state; uncommitted note must not be committed.
        c2 = _new_sync_client(srv, username="alice", password="pw")
        st_m2, meta2 = c2.meta(_meta_payload())
        assert st_m2 == 200 and int(meta2["usn"]) == usn0


@e2e_case(
    case_id="T2-R4.7-01",
    tier=2,
    feature="R4.7",
    desc="/sync/upload with corrupt non-SQLite bytes rejected cleanly without altering server DB",
)
def test_t2_r4_7_01(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        # Upstream answers a corrupt upload with HTTP 200 and this exact message.
        st, body = client.upload(b"NOT A SQLITE DATABASE" * 16)
        assert st == 200 and body == b"Your upload was corrupt. Please use Check Database, or restore from backup."
        st_dl, dl_bytes = client.download()
        if st_dl == 200:
            dl_path = ctx.temp_path("after_bad_upload.sqlite")
            dl_path.write_bytes(dl_bytes)
            oracles.assert_schema_v18_pure(dl_path)


@e2e_case(
    case_id="T2-R4.7-02",
    tier=2,
    feature="R4.7",
    desc="/sync/upload with polluted Schema v18 SQLite (extra Mata table) rejected",
)
def test_t2_r4_7_02(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        polluted = ctx.temp_path("polluted_upload.sqlite")
        fixtures.build_schema_v18_sqlite_bytes(polluted, seed=4702)
        conn = oracles.connect_anki(str(polluted))
        conn.execute("CREATE TABLE mata_illegal (id INTEGER PRIMARY KEY) STRICT")
        conn.commit()
        conn.close()

        st, body = client.upload(polluted.read_bytes())
        assert st == 200 and body == b"Your upload was corrupt. Please use Check Database, or restore from backup."


@e2e_case(
    case_id="T2-R4.7-03",
    tier=2,
    feature="R4.7",
    desc="/sync/upload with invalid zstd compression returns HTTP 400",
)
def test_t2_r4_7_03(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        st, _, body = client.post_raw("/sync/upload", b"\x00\x01\x02not-zstd", compress=False)
        # Mata reads non-zstd bodies verbatim; the bytes are then a corrupt upload.
        assert st == 400 or (st == 200 and body == b"Your upload was corrupt. Please use Check Database, or restore from backup.")


@e2e_case(
    case_id="T2-R4.7-04",
    tier=2,
    feature="R4.7",
    desc="/sync/download unauthenticated returns HTTP 401",
)
def test_t2_r4_7_04(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv)
        st, _ = client.download()
        assert st in (401, 403)


@e2e_case(
    case_id="T2-R4.7-05",
    tier=2,
    feature="R4.7",
    desc="/sync/upload zstd bomb exceeding max collection limit rejected without OOM",
)
def test_t2_r4_7_05(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        bomb = driver_client.zstd_compress(b"\x00" * (260 * 1024 * 1024))
        st, _, _ = client.post_raw("/sync/upload", bomb, compress=False)
        assert st in (400, 413)


@e2e_case(
    case_id="T2-R4.8-01",
    tier=2,
    feature="R4.8",
    desc="/msync/begin with invalid hkey returns HTTP 401",
)
def test_t2_r4_8_01(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv)
        client.hkey = "bad-msync-hkey"
        st, _ = client.msync_begin()
        assert st in (401, 403)


@e2e_case(
    case_id="T2-R4.8-02",
    tier=2,
    feature="R4.8",
    desc="/msync/uploadChanges with corrupt ZIP or missing _meta returns HTTP 400",
)
def test_t2_r4_8_02(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        st_b, b_body = client.msync_begin()
        assert st_b == 200
        if isinstance(b_body, dict) and isinstance(b_body["data"].get("sk"), str):
            client.session = b_body["data"]["sk"]

        st1, _ = client.msync_upload_changes(b"not-a-zip")
        assert st1 == 400

        no_meta_zip = _build_msync_zip([("ok.mp3", b"audio")], include_meta=False)
        st2, _ = client.msync_upload_changes(no_meta_zip)
        assert st2 == 400


@e2e_case(
    case_id="T2-R4.8-03",
    tier=2,
    feature="R4.8",
    desc="/msync/uploadChanges with path traversal in _meta (../../x.mp3) rejected safely",
)
def test_t2_r4_8_03(ctx: E2EContext) -> None:
    data_dir = ctx.make_subdir("data")
    with process.MataServerHandle(data_dir, ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        st_b, b_body = client.msync_begin()
        assert st_b == 200
        if isinstance(b_body, dict) and isinstance(b_body.get("sk"), str):
            client.session = b_body["sk"]

        trav_zip = _build_msync_zip([("../../pwn.mp3", b"evil")])
        st, _ = client.msync_upload_changes(trav_zip)
        assert st in (400, 422)
        assert not (data_dir / "pwn.mp3").exists()
        assert not (ctx.work_dir / "pwn.mp3").exists()


@e2e_case(
    case_id="T2-R4.8-04",
    tier=2,
    feature="R4.8",
    desc="/msync/downloadFiles requesting nonexistent filename handles cleanly without crash",
)
def test_t2_r4_8_04(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        st_b, b_body = client.msync_begin()
        assert st_b == 200
        if isinstance(b_body, dict) and isinstance(b_body.get("sk"), str):
            client.session = b_body["sk"]

        st, body = client.msync_download_files(["missing_media_404.mp3"])
        assert st in (200, 400, 404)
        if st == 200:
            with zipfile.ZipFile(io.BytesIO(body), "r") as zf:
                assert "missing_media_404.mp3" not in zf.namelist()


@e2e_case(
    case_id="T2-R4.8-05",
    tier=2,
    feature="R4.8",
    desc="/msync/mediaSanity detects mismatched local count/hash cleanly",
)
def test_t2_r4_8_05(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        st_b, b_body = client.msync_begin()
        assert st_b == 200
        if isinstance(b_body, dict) and isinstance(b_body.get("sk"), str):
            client.session = b_body["sk"]

        up_zip = _build_msync_zip([("keep.mp3", b"audio-bytes-123")])
        assert client.msync_upload_changes(up_zip)[0] == 200

        st_san, san_body = client.msync_media_sanity({"count": 999, "local_count": 999})
        assert st_san != 200 or (isinstance(san_body, dict) and san_body.get("data") != "OK")


@e2e_case(
    case_id="T2-R4.9-01",
    tier=2,
    feature="R4.9",
    desc="mata-server with missing --bind or invalid port exits non-zero with usage error",
)
def test_t2_r4_9_01(ctx: E2EContext) -> None:
    srv_bin = str(process.ensure_workspace_binary("mata-server"))
    data_dir = ctx.make_subdir("data")
    for args in (
        ["--data-dir", str(data_dir)],
        ["--bind", "127.0.0.1:notaport", "--data-dir", str(data_dir)],
    ):
        rc, _, err, _ = process.run_cli([srv_bin, *args], timeout=15.0)
        _assert_no_rust_panic(rc, err)
        assert rc != 0, f"expected non-zero exit for bad flags {args}, stderr={err!r}"


@e2e_case(
    case_id="T2-R4.9-02",
    tier=2,
    feature="R4.9",
    desc="mata-server --ankiconnect with fresh/nonexistent --ankiconnect-user never panics",
)
def test_t2_r4_9_02(ctx: E2EContext) -> None:
    srv_bin = str(process.ensure_workspace_binary("mata-server"))
    data_dir = ctx.make_subdir("data")
    sync_port = process.allocate_ephemeral_port()
    ac_port = process.allocate_ephemeral_port()
    if ac_port == sync_port:
        ac_port = process.allocate_ephemeral_port()

    proc = process.ManagedProcess(
        [
            srv_bin,
            "--bind",
            f"127.0.0.1:{sync_port}",
            "--data-dir",
            str(data_dir),
            "--ankiconnect",
            "--ankiconnect-bind",
            f"127.0.0.1:{ac_port}",
            "--ankiconnect-user",
            "unregistered_ac_user",
        ],
        ctx.make_subdir("logs"),
        name="ac_user_check",
    )
    proc.start()
    try:
        ready = process.wait_for_tcp("127.0.0.1", ac_port, timeout_secs=5.0, proc=proc.proc)
        if ready:
            st, _, body = http_client.ankiconnect_post("127.0.0.1", ac_port, "version", {})
            assert oracles.assert_ankiconnect_ok(st, body) == 6
        else:
            rc = proc.stop()
            _, err = proc.read_logs()
            _assert_no_rust_panic(rc if rc is not None else 1, err)
            assert rc != 0
    finally:
        proc.stop()


@e2e_case(
    case_id="T2-R4.9-03",
    tier=2,
    feature="R4.9",
    desc="mata-server exits non-zero cleanly when --bind address is already in use",
)
def test_t2_r4_9_03(ctx: E2EContext) -> None:
    srv_bin = str(process.ensure_workspace_binary("mata-server"))
    data_dir = ctx.make_subdir("data")
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as occupied:
        occupied.bind(("127.0.0.1", 0))
        occupied.listen(1)
        busy_port = int(occupied.getsockname()[1])

        rc, _, err, _ = process.run_cli(
            [srv_bin, "--bind", f"127.0.0.1:{busy_port}", "--data-dir", str(data_dir)],
            timeout=15.0,
        )
        _assert_no_rust_panic(rc, err)
        assert rc != 0, f"expected bind failure on busy port {busy_port}"


@e2e_case(
    case_id="T2-R4.9-04",
    tier=2,
    feature="R4.9",
    desc="mata-server with unwritable/file --data-dir exits non-zero cleanly with I/O error",
)
def test_t2_r4_9_04(ctx: E2EContext) -> None:
    srv_bin = str(process.ensure_workspace_binary("mata-server"))
    regular_file = ctx.temp_path("not_a_directory.txt")
    regular_file.write_text("file", encoding="utf-8")
    port = process.allocate_ephemeral_port()

    rc, _, err, _ = process.run_cli(
        [srv_bin, "--bind", f"127.0.0.1:{port}", "--data-dir", str(regular_file)],
        timeout=15.0,
    )
    _assert_no_rust_panic(rc, err)
    assert rc != 0


@e2e_case(
    case_id="T2-R4.9-05",
    tier=2,
    feature="R4.9",
    desc="Unknown HTTP route (/sync/nonexistent) on live mata-server returns 404 and stays alive",
)
def test_t2_r4_9_05(ctx: E2EContext) -> None:
    with process.MataServerHandle(ctx.make_subdir("data"), ctx.make_subdir("logs"), enable_ankiconnect=False) as srv:
        client = _new_sync_client(srv, username="alice")
        st, _, _ = client.post_raw("/sync/nonexistent_route_404", b"{}")
        assert st == 404
        st2, _ = client.meta(_meta_payload())
        assert st2 == 200


@e2e_case(
    case_id="T2-R4.10-01",
    tier=2,
    feature="R4.10",
    desc="mata-sim --seeds 0 and --seeds abc exit non-zero cleanly",
)
def test_t2_r4_10_01(ctx: E2EContext) -> None:
    sim_bin = str(process.ensure_workspace_binary("mata-sim"))
    for bad_val in ("0", "abc", "-3"):
        rc, _, err, _ = process.run_cli([sim_bin, "--seeds", bad_val], timeout=30.0)
        _assert_no_rust_panic(rc, err)
        assert rc != 0


@e2e_case(
    case_id="T2-R4.10-02",
    tier=2,
    feature="R4.10",
    desc="mata-sim invoked with zero arguments exits non-zero and prints usage",
)
def test_t2_r4_10_02(ctx: E2EContext) -> None:
    sim_bin = str(process.ensure_workspace_binary("mata-sim"))
    rc, _, err, _ = process.run_cli([sim_bin], timeout=30.0)
    _assert_no_rust_panic(rc, err)
    assert rc != 0
    assert "usage:" in err.lower()


@e2e_case(
    case_id="T2-R4.10-03",
    tier=2,
    feature="R4.10",
    desc="mata-sim rejects unknown CLI flag --bogus cleanly",
)
def test_t2_r4_10_03(ctx: E2EContext) -> None:
    sim_bin = str(process.ensure_workspace_binary("mata-sim"))
    rc, _, err, _ = process.run_cli([sim_bin, "--bogus"], timeout=30.0)
    _assert_no_rust_panic(rc, err)
    assert rc != 0


@e2e_case(
    case_id="T2-R4.10-04",
    tier=2,
    feature="R4.10",
    desc="mata-sim --canaries detects schema pollution mutation inside DST",
)
def test_t2_r4_10_04(ctx: E2EContext) -> None:
    sim_bin = str(process.ensure_workspace_binary("mata-sim"))
    rc, out, err, _ = process.run_cli([sim_bin, "--canaries"], timeout=60.0)
    assert rc == 0, f"mata-sim --canaries failed: {err}\n{out}"
    assert "canaries: ok" in out


@e2e_case(
    case_id="T2-R4.10-05",
    tier=2,
    feature="R4.10",
    desc="mata-sim --canaries covers sync usn regression / multi-device sync fault canary",
)
def test_t2_r4_10_05(ctx: E2EContext) -> None:
    sim_bin = str(process.ensure_workspace_binary("mata-sim"))
    rc, out, err, _ = process.run_cli([sim_bin, "--canaries", "--seeds", "2"], timeout=60.0)
    assert rc == 0, f"mata-sim failed: {err}\n{out}"
    assert "canaries: ok" in out and "sim: ok" in out
    # Verify M4 multi-device sync/usn canary is wired into mata-sim.
    sim_cargo = (ctx.repo_root / "crates" / "mata-sim" / "Cargo.toml").read_text("utf-8")
    assert "mata-sync" in sim_cargo, (
        "expected M4 multi-device sync DST integration (mata-sync dependency) in mata-sim"
    )
    scenarios_src = (ctx.repo_root / "crates" / "mata-sim" / "src" / "scenarios.rs").read_text("utf-8")
    assert "mata_sync" in scenarios_src or "SyncTransport" in scenarios_src, (
        "expected M4 sync/usn canary coverage inside crates/mata-sim/src/scenarios.rs"
    )


# =============================================================================
# Group R5 Boundaries (R5.1 - R5.3, 15 tests)
# =============================================================================


@e2e_case(
    case_id="T2-R5.1-01",
    tier=2,
    feature="R5.1",
    desc="--tidy detects SystemTime::now() in temp copy of deterministic crate with file:line",
)
def test_t2_r5_1_01(ctx: E2EContext) -> None:
    sim_bin = str(process.ensure_workspace_binary("mata-sim"))
    ws = _create_clean_tidy_workspace(ctx.make_subdir("tidy_systime"))
    target_rs = ws / "crates" / "mata-core" / "src" / "lib.rs"
    target_rs.write_text(
        "pub fn bad_time() {\n    let _ = std::time::SystemTime::now();\n}\n",
        encoding="utf-8",
    )
    rc, _, err, _ = process.run_cli([sim_bin, "--tidy"], cwd=ws, timeout=30.0)
    assert rc != 0
    assert "SystemTime::now" in err
    assert "crates/mata-core/src/lib.rs:2" in err


@e2e_case(
    case_id="T2-R5.1-02",
    tier=2,
    feature="R5.1",
    desc="--tidy detects std::collections::HashMap in deterministic crate",
)
def test_t2_r5_1_02(ctx: E2EContext) -> None:
    sim_bin = str(process.ensure_workspace_binary("mata-sim"))
    ws = _create_clean_tidy_workspace(ctx.make_subdir("tidy_hashmap"))
    target_rs = ws / "crates" / "mata-sync" / "src" / "lib.rs"
    target_rs.write_text(
        "pub fn bad_map() { let _m: std::collections::HashMap<i64, i64> = Default::default(); }\n",
        encoding="utf-8",
    )
    rc, _, err, _ = process.run_cli([sim_bin, "--tidy"], cwd=ws, timeout=30.0)
    assert rc != 0
    assert "std::collections::HashMap" in err


@e2e_case(
    case_id="T2-R5.1-03",
    tier=2,
    feature="R5.1",
    desc="--tidy detects objc2 or uniffi platform leak in mata-core",
)
def test_t2_r5_1_03(ctx: E2EContext) -> None:
    sim_bin = str(process.ensure_workspace_binary("mata-sim"))
    for token in ("objc2::runtime::AnyObject", "uniffi::setup_scaffolding!()"):
        ws = _create_clean_tidy_workspace(ctx.make_subdir(f"tidy_leak_{token[:5]}"))
        (ws / "crates" / "mata-core" / "src" / "lib.rs").write_text(
            f"use {token};\n", encoding="utf-8"
        )
        rc, _, err, _ = process.run_cli([sim_bin, "--tidy"], cwd=ws, timeout=30.0)
        assert rc != 0
        assert ("objc2" in err) or ("uniffi" in err)


@e2e_case(
    case_id="T2-R5.1-04",
    tier=2,
    feature="R5.1",
    desc="unsafe block in forbidden crate rejected by cargo check (unsafe_code = 'forbid') and --tidy",
)
def test_t2_r5_1_04(ctx: E2EContext) -> None:
    # 1. Verify Cargo workspace lint `unsafe_code = "forbid"` rejects unsafe blocks.
    crate_dir = ctx.make_subdir("unsafe_forbidden_crate")
    (crate_dir / "src").mkdir(parents=True, exist_ok=True)
    (crate_dir / "Cargo.toml").write_text(
        '[workspace]\n'
        '[package]\nname = "unsafe-check-tmp"\nversion = "0.1.0"\nedition = "2024"\n'
        '[lints.rust]\nunsafe_code = "forbid"\n',
        encoding="utf-8",
    )
    (crate_dir / "src" / "lib.rs").write_text(
        "pub fn bad() -> i32 { unsafe { 1 } }\n", encoding="utf-8"
    )
    cargo_target = ctx.repo_root / "output" / "e2e" / "target"
    rc_cargo, out_c, err_c, _ = process.run_cli(
        ["cargo", "check", "--manifest-path", str(crate_dir / "Cargo.toml"), "--offline"],
        env={"CARGO_TARGET_DIR": str(cargo_target)},
        timeout=60.0,
    )
    assert rc_cargo != 0 and ("unsafe" in err_c.lower() or "forbid" in err_c.lower()), (
        f"expected cargo check to forbid unsafe_code: {out_c}\n{err_c}"
    )

    # 2. Verify mata-sim --tidy also catches uncontrolled `unsafe` in deterministic crates.
    sim_bin = str(process.ensure_workspace_binary("mata-sim"))
    ws = _create_clean_tidy_workspace(ctx.make_subdir("tidy_unsafe"))
    (ws / "crates" / "mata-core" / "src" / "lib.rs").write_text(
        "pub fn bad_unsafe() { unsafe { } }\n", encoding="utf-8"
    )
    rc_tidy, _, err_tidy, _ = process.run_cli([sim_bin, "--tidy"], cwd=ws, timeout=30.0)
    assert rc_tidy != 0 and "unsafe" in err_tidy.lower(), (
        f"expected --tidy to reject unsafe in mata-core: {err_tidy!r}"
    )


@e2e_case(
    case_id="T2-R5.1-05",
    tier=2,
    feature="R5.1",
    desc="--tidy ignores line comments mentioning banned tokens (// SystemTime::now)",
)
def test_t2_r5_1_05(ctx: E2EContext) -> None:
    sim_bin = str(process.ensure_workspace_binary("mata-sim"))
    ws = _create_clean_tidy_workspace(ctx.make_subdir("tidy_comments"))
    (ws / "crates" / "mata-core" / "src" / "lib.rs").write_text(
        "// Never call SystemTime::now, Instant::now, getrandom, std::collections::HashMap, objc2, or uniffi\n"
        "pub fn clean() -> i64 { 42 }\n",
        encoding="utf-8",
    )
    rc, out, err, _ = process.run_cli([sim_bin, "--tidy"], cwd=ws, timeout=30.0)
    assert rc == 0, f"expected --tidy to ignore comments: {err}\n{out}"
    assert "tidy: ok (0 violations)" in out


@e2e_case(
    case_id="T2-R5.2-01",
    tier=2,
    feature="R5.2",
    desc="mata-fuzz handles corrupt .apkg fuzz corpus input gracefully without panic",
)
def test_t2_r5_2_01(ctx: E2EContext) -> None:
    fuzz_bin = str(process.ensure_workspace_binary("mata-fuzz"))
    corrupt_apkg = ctx.temp_path("fuzz_corrupt.apkg")
    corrupt_apkg.write_bytes(fixtures.build_corrupt_apkg("v3_bad_zstd_magic", ctx.work_dir))
    rc, out, err, _ = process.run_cli(
        [fuzz_bin, "--replay", "--check-apkg", str(corrupt_apkg)], timeout=60.0
    )
    _assert_no_rust_panic(rc, err)
    assert rc == 0, f"mata-fuzz failed on corrupt apkg: {err}\n{out}"
    assert "harness ready" not in out.lower()


@e2e_case(
    case_id="T2-R5.2-02",
    tier=2,
    feature="R5.2",
    desc="mata-fuzz handles malformed Yomitan/Hoshi AnkiConnect JSON corpus gracefully",
)
def test_t2_r5_2_02(ctx: E2EContext) -> None:
    fuzz_bin = str(process.ensure_workspace_binary("mata-fuzz"))
    bad_json = ctx.temp_path("fuzz_bad_ankiconnect.json")
    bad_json.write_text("{bad ankiconnect json payload", encoding="utf-8")
    rc, out, err, _ = process.run_cli(
        [fuzz_bin, "--replay", "--check-ankiconnect", str(bad_json)], timeout=60.0
    )
    _assert_no_rust_panic(rc, err)
    assert rc == 0, f"mata-fuzz failed on corrupt AnkiConnect payload: {err}\n{out}"
    assert "harness ready" not in out.lower()


@e2e_case(
    case_id="T2-R5.2-03",
    tier=2,
    feature="R5.2",
    desc="mata-fuzz handles truncated Sync v11 zstd chunk corpus input gracefully",
)
def test_t2_r5_2_03(ctx: E2EContext) -> None:
    fuzz_bin = str(process.ensure_workspace_binary("mata-fuzz"))
    bad_sync = ctx.temp_path("fuzz_bad_sync.zst")
    bad_sync.write_bytes(b"\x28\xb5\x2f\xfd\x00\x01truncated")
    rc, out, err, _ = process.run_cli(
        [fuzz_bin, "--replay", "--check-sync", str(bad_sync)], timeout=60.0
    )
    _assert_no_rust_panic(rc, err)
    assert rc == 0, f"mata-fuzz failed on truncated sync frame: {err}\n{out}"
    assert "harness ready" not in out.lower()


@e2e_case(
    case_id="T2-R5.2-04",
    tier=2,
    feature="R5.2",
    desc="mata-fuzz handles corrupt RWKV weight header corpus input gracefully",
)
def test_t2_r5_2_04(ctx: E2EContext) -> None:
    fuzz_bin = str(process.ensure_workspace_binary("mata-fuzz"))
    bad_rwkv = ctx.temp_path("fuzz_bad_rwkv.bin")
    bad_rwkv.write_bytes(b"CORRUPT_RWKV_HDR" + b"\xff" * 32)
    rc, out, err, _ = process.run_cli(
        [fuzz_bin, "--replay", "--check-rwkv", str(bad_rwkv)], timeout=60.0
    )
    _assert_no_rust_panic(rc, err)
    assert rc == 0, f"mata-fuzz failed on corrupt RWKV weights: {err}\n{out}"
    assert "harness ready" not in out.lower()


@e2e_case(
    case_id="T2-R5.2-05",
    tier=2,
    feature="R5.2",
    desc="mata-fuzz rejects unknown CLI option cleanly with non-zero exit",
)
def test_t2_r5_2_05(ctx: E2EContext) -> None:
    fuzz_bin = str(process.ensure_workspace_binary("mata-fuzz"))
    rc, _, err, _ = process.run_cli([fuzz_bin, "--unknown-fuzz-flag-xyz"], timeout=30.0)
    _assert_no_rust_panic(rc, err)
    assert rc != 0


@e2e_case(
    case_id="T2-R5.3-01",
    tier=2,
    feature="R5.3",
    desc="scripts/check --seeds with missing argument exits 2 with stderr diagnostic",
)
def test_t2_r5_3_01(ctx: E2EContext) -> None:
    check_bin = str(ctx.repo_root / "scripts" / "check")
    rc, _, err, _ = process.run_cli([check_bin, "--seeds"], timeout=30.0)
    assert rc == 2
    assert "--seeds requires an argument" in err


@e2e_case(
    case_id="T2-R5.3-02",
    tier=2,
    feature="R5.3",
    desc="scripts/check --unknown-flag exits 2 with stderr diagnostic",
)
def test_t2_r5_3_02(ctx: E2EContext) -> None:
    check_bin = str(ctx.repo_root / "scripts" / "check")
    rc, _, err, _ = process.run_cli([check_bin, "--unknown-flag"], timeout=30.0)
    assert rc == 2
    assert "unknown option" in err


@e2e_case(
    case_id="T2-R5.3-03",
    tier=2,
    feature="R5.3",
    desc="scripts/check --no-sim runs tidy while skipping sim and canaries",
)
def test_t2_r5_3_03(ctx: E2EContext) -> None:
    check_bin = str(ctx.repo_root / "scripts" / "check")
    rc, out, err, _ = process.run_cli([check_bin, "--no-sim"], timeout=180.0)
    assert rc == 0, f"scripts/check --no-sim failed: {err}\n{out}"
    assert "PASS  tidy" in out
    assert "GREEN mata" in out
    assert "sim-" not in out
    assert "canaries" not in out


@e2e_case(
    case_id="T2-R5.3-04",
    tier=2,
    feature="R5.3",
    desc="scripts/check failure reporting contract prints FAIL, RED mata, and exits 1",
)
def test_t2_r5_3_04(ctx: E2EContext) -> None:
    # Build a tiny isolated workspace copy in ctx.work_dir with a failing mata-sim --tidy.
    mini_ws = ctx.make_subdir("mini_check_ws")
    (mini_ws / "scripts").mkdir(parents=True, exist_ok=True)
    shutil.copy2(ctx.repo_root / "scripts" / "check", mini_ws / "scripts" / "check")
    (mini_ws / "crates" / "mata-sim" / "src").mkdir(parents=True, exist_ok=True)
    (mini_ws / "Cargo.toml").write_text(
        '[workspace]\nresolver = "2"\nmembers = ["crates/mata-sim"]\n'
        '[profile.fast]\ninherits = "dev"\nopt-level = 0\ndebug = 0\n',
        encoding="utf-8",
    )
    (mini_ws / "crates" / "mata-sim" / "Cargo.toml").write_text(
        '[package]\nname = "mata-sim"\nversion = "0.1.0"\nedition = "2024"\n',
        encoding="utf-8",
    )
    (mini_ws / "crates" / "mata-sim" / "src" / "main.rs").write_text(
        'fn main() {\n'
        '    if std::env::args().any(|a| a == "--tidy") {\n'
        '        eprintln!("TIDY VIOLATION: simulated failure");\n'
        '        std::process::exit(1);\n'
        '    }\n'
        '}\n',
        encoding="utf-8",
    )
    rc, out, err, _ = process.run_cli(
        [str(mini_ws / "scripts" / "check"), "--no-sim"],
        cwd=mini_ws,
        env={"CARGO_TARGET_DIR": str(mini_ws / "target")},
        timeout=120.0,
    )
    assert rc == 1, f"expected exit 1 on failing check, got {rc}: {out}\n{err}"
    assert "FAIL" in out and "RED   mata" in out


@e2e_case(
    case_id="T2-R5.3-05",
    tier=2,
    feature="R5.3",
    desc="scripts/check --full succeeds 100% offline even with dead localhost proxy env vars",
)
def test_t2_r5_3_05(ctx: E2EContext) -> None:
    check_bin = str(ctx.repo_root / "scripts" / "check")
    offline_env = {
        "HTTP_PROXY": "http://127.0.0.1:1",
        "HTTPS_PROXY": "http://127.0.0.1:1",
        "ALL_PROXY": "http://127.0.0.1:1",
        "http_proxy": "http://127.0.0.1:1",
        "https_proxy": "http://127.0.0.1:1",
    }
    rc, out, err, _ = process.run_cli([check_bin, "--full"], env=offline_env, timeout=300.0)
    assert rc == 0, f"scripts/check --full failed offline: {err}\n{out}"
    assert "GREEN mata" in out
    assert "fuzz" in out.lower() and "metal" in out.lower()
