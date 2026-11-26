"""Harness self-tests (`./e2e/run --self-test`) verifying offline E2E infrastructure."""

from __future__ import annotations

import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import json
from pathlib import Path
import sqlite3
import sys
import threading
import zipfile

from e2e.lib import driver_client, fixtures, http_client, oracles, process
from e2e.lib.runner import E2EContext, e2e_case


@e2e_case(
    case_id="SELF-01",
    tier=0,
    feature="SELF",
    desc="Offline driver build (default=[]) into output/e2e/target and driver self-test",
)
def test_driver_build_and_self_test(ctx: E2EContext) -> None:
    bin_path = driver_client.ensure_driver_built(features=())
    assert bin_path.is_file(), f"driver binary missing: {bin_path}"
    driver_target = ctx.e2e_root / "driver" / "target"
    assert not driver_target.exists(), f"forbidden e2e/driver/target exists: {driver_target}"
    assert str(ctx.repo_root / "output" / "e2e" / "target") in str(bin_path)

    res = driver_client.self_test()
    assert res["json_roundtrip"] is True
    assert res["zstd_input_bytes"] == 70000
    assert res["zstd_compressed_bytes"] > 0

    # Verify calling core-api subcommand without core-api feature returns FeatureNotEnabled.
    resp = driver_client.call_json("core-verify-schema", {}, features=(), check=False)
    assert resp["ok"] is False
    assert resp["error_kind"] == "FeatureNotEnabled"


@e2e_case(
    case_id="SELF-02",
    tier=0,
    feature="SELF",
    desc="Driver zstd compress/decompress roundtrip, bomb cap, and corrupt frame rejection",
)
def test_driver_zstd_roundtrip_and_bounds(ctx: E2EContext) -> None:
    payloads = [
        b"",
        "日本語テスト: 食べる (たべる) — Anki Sync v11".encode("utf-8"),
        bytes((i * 37) % 256 for i in range(260_000)),
    ]
    for raw in payloads:
        compressed = driver_client.zstd_compress(raw)
        assert compressed.startswith(fixtures.ZSTD_MAGIC)
        decompressed = driver_client.zstd_decompress(compressed)
        assert decompressed == raw

    # Decompression bomb protection: 512 KiB of zeros compressed to tiny frame, cap at 1024 bytes.
    bomb = driver_client.zstd_compress(b"\x00" * (512 * 1024))
    assert len(bomb) < 1024
    proc = driver_client.run_driver_bytes(
        "zstd-decompress",
        args=["--max-bytes", "1024"],
        stdin_bytes=bomb,
    )
    assert proc.returncode != 0, "expected zstd bomb to fail when exceeding --max-bytes"

    # Corrupt frame rejection.
    bad_proc = driver_client.run_driver_bytes(
        "zstd-decompress",
        stdin_bytes=b"\x00\x01\x02\x03not-zstd",
    )
    assert bad_proc.returncode != 0


@e2e_case(
    case_id="SELF-03",
    tier=0,
    feature="SELF",
    desc="Pure-Python RFC 8878 raw-block zstd frame encoder decodes via Rust zstd",
)
def test_pure_python_rfc8878_zstd_roundtrip(ctx: E2EContext) -> None:
    samples = [
        b"",
        b"single-short-frame",
        bytes((i * 13 + 7) % 256 for i in range(270_000)),  # spans 3 RFC8878 blocks
    ]
    for raw in samples:
        frame = fixtures.encode_zstd_raw_frame(raw)
        assert frame.startswith(fixtures.ZSTD_MAGIC)
        decoded = driver_client.zstd_decompress(frame)
        assert decoded == raw


@e2e_case(
    case_id="SELF-04",
    tier=0,
    feature="SELF",
    desc="Deterministic anki2, anki21, and anki21b v3 .apkg fixtures + Schema v18 + proto3 + SHA-1 csum",
)
def test_apkg_fixtures_and_schema_v18_oracle(ctx: E2EContext) -> None:
    # 1. anki2 & anki21 with sparse media keys
    for fmt in ("anki2", "anki21"):
        apkg = fixtures.build_apkg_bytes(
            ctx.work_dir,
            fmt=fmt,
            seed=2026,
            sparse_media_keys=True,
        )
        with zipfile.ZipFile(io.BytesIO(apkg), "r") as zf:
            names = set(zf.namelist())
            expected_db_name = "collection.anki2" if fmt == "anki2" else "collection.anki21"
            assert expected_db_name in names
            assert "media" in names
            media_map = json.loads(zf.read("media").decode("utf-8"))
            assert len(media_map) == 2
            for zip_key in media_map:
                assert zip_key in names
            extracted = ctx.temp_path(f"out_{fmt}.sqlite")
            extracted.write_bytes(zf.read(expected_db_name))
            summary = oracles.assert_schema_v18_pure(extracted, require_defaults=True)
            assert summary["notes"] == 3
            assert summary["cards"] == 3

    # 2. anki21b v3 using real driver zstd + proto3
    v3_apkg = fixtures.build_apkg_bytes(
        ctx.work_dir,
        fmt="anki21b",
        seed=3030,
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
        include_revlog=True,
        include_graves=True,
    )
    with zipfile.ZipFile(io.BytesIO(v3_apkg), "r") as zf:
        meta_raw = zf.read("meta")
        meta = fixtures.decode_package_metadata(meta_raw)
        assert meta["version"] == 3
        db_raw = driver_client.zstd_decompress(zf.read("collection.anki21b"))
        v3_sqlite = ctx.temp_path("out_v3.sqlite")
        v3_sqlite.write_bytes(db_raw)
        summary = oracles.assert_schema_v18_pure(v3_sqlite, require_defaults=True)
        assert summary["notes"] == 2
        assert summary["revlog"] == 1
        assert summary["graves"] == 1

        media_entries_raw = driver_client.zstd_decompress(zf.read("media"))
        entries = fixtures.decode_media_entries(media_entries_raw)
        assert len(entries) == 2
        for entry in entries:
            blob = driver_client.zstd_decompress(zf.read(entry["legacy_zip_filename"]))
            assert len(blob) == entry["size"]
            assert hashlib.sha1(blob).digest() == entry["sha1"]

    # 3. Verify the csum oracle follows upstream: tags stripped, media filenames and
    #    [sound:] references kept.
    assert oracles.strip_html("<b>食</b>べる<img src='x.png'>[sound:a.mp3]") == "食べる x.png [sound:a.mp3]"
    assert oracles.strip_html("a&amp;b&nbsp;c<!-- x --><style>p{}</style>") == "a&b c"
    assert oracles.compute_anki_csum("<b>食べる</b>") == oracles.compute_anki_csum("食べる")


@e2e_case(
    case_id="SELF-05",
    tier=0,
    feature="SELF",
    desc="Schema v18 violation detection, sidecar isolation oracle, and corrupt fixture builders",
)
def test_oracle_violation_detection_and_sidecar_isolation(ctx: E2EContext) -> None:
    base_db = ctx.temp_path("base.sqlite")
    fixtures.build_schema_v18_sqlite_bytes(base_db, seed=55)
    oracles.assert_schema_v18_pure(base_db, require_defaults=True)

    # Extra Mata table must be caught.
    polluted_db = ctx.temp_path("polluted.sqlite")
    polluted_db.write_bytes(base_db.read_bytes())
    conn = oracles.connect_anki(str(polluted_db))
    conn.execute("CREATE TABLE mata_leak (id INTEGER PRIMARY KEY) STRICT")
    conn.commit()
    conn.close()
    try:
        oracles.assert_schema_v18_pure(polluted_db)
        raise AssertionError("expected assert_schema_v18_pure to reject extra table")
    except oracles.OracleAssertionError:
        pass

    # Wrong col.ver must be caught.
    bad_ver_db = ctx.temp_path("bad_ver.sqlite")
    bad_ver_db.write_bytes(base_db.read_bytes())
    conn = oracles.connect_anki(str(bad_ver_db))
    conn.execute("UPDATE col SET ver = 17")
    conn.commit()
    conn.close()
    try:
        oracles.assert_schema_v18_pure(bad_ver_db)
        raise AssertionError("expected assert_schema_v18_pure to reject col.ver=17")
    except oracles.OracleAssertionError:
        pass

    # Valid sidecar isolation check.
    sidecar_db = ctx.temp_path("mata_state.db")
    sc = oracles.connect_anki(str(sidecar_db))
    sc.executescript(
        """
        CREATE TABLE mata_meta (key TEXT NOT NULL PRIMARY KEY, val TEXT NOT NULL) WITHOUT ROWID, STRICT;
        CREATE TABLE rwkv_states (scope_kind INTEGER NOT NULL, scope_id INTEGER NOT NULL, model_hash TEXT NOT NULL, last_revlog_id INTEGER NOT NULL, state_blob BLOB NOT NULL, PRIMARY KEY (scope_kind, scope_id)) WITHOUT ROWID, STRICT;
        CREATE TABLE undo_checkpoints (checkpoint_id INTEGER PRIMARY KEY AUTOINCREMENT, revlog_id INTEGER NOT NULL, card_id INTEGER NOT NULL, snapshot_json TEXT NOT NULL) STRICT;
        """
    )
    sc.commit()
    sc.close()
    sc_counts = oracles.assert_sidecar_isolated(base_db, sidecar_db)
    assert sc_counts == {"rwkv_states": 0, "undo_checkpoints": 0, "mata_meta": 0}

    # Corrupt apkg generators produce distinct payloads.
    assert fixtures.build_corrupt_apkg("empty", ctx.work_dir) == b""
    assert len(fixtures.build_corrupt_apkg("v3_bad_media_sha1", ctx.work_dir)) > 0


@e2e_case(
    case_id="SELF-06",
    tier=0,
    feature="SELF",
    desc="FSRS-5 19-parameter reference equations match fsrs5_vectors.json",
)
def test_fsrs5_reference_oracle_vectors(ctx: E2EContext) -> None:
    vec_path = ctx.e2e_root / "fixtures" / "rwkv" / "fsrs5_vectors.json"
    vectors = json.loads(vec_path.read_text("utf-8"))
    tol = 1e-9

    assert list(oracles.FSRS5_DEFAULT_WEIGHTS) == vectors["default_weights"]
    ident = vectors["forgetting_curve_identity"]
    r_val = oracles.fsrs5_retrievability(ident["elapsed_days"], ident["stability"])
    assert abs(r_val - ident["expected_retrievability"]) < tol

    for rating_str, expected in vectors["init_by_rating"].items():
        step = oracles.fsrs5_reference_step(None, int(rating_str), 0.0)
        assert abs(step["stability"] - expected["stability"]) < tol
        assert abs(step["difficulty"] - expected["difficulty"]) < tol
        assert abs(step["interval_days"] - expected["interval_days"]) < tol

    state = None
    for item in vectors["review_sequence"]:
        step = oracles.fsrs5_reference_step(state, item["rating"], item["elapsed_days"])
        assert abs(step["stability"] - item["expected_stability"]) < tol
        assert abs(step["difficulty"] - item["expected_difficulty"]) < tol
        assert abs(step["retrievability"] - item["expected_retrievability"]) < tol
        assert abs(step["interval_days"] - item["expected_interval_days"]) < tol
        state = (step["stability"], step["difficulty"])

    # Difficulty clamping under 25 repeated Easy / Again reviews.
    s_d = (step["stability"], step["difficulty"])
    for _ in range(25):
        out_easy = oracles.fsrs5_reference_step(s_d, 4, 5.0)
        assert 1.0 <= out_easy["difficulty"] <= 10.0
        s_d = (out_easy["stability"], out_easy["difficulty"])
    for _ in range(25):
        out_again = oracles.fsrs5_reference_step(s_d, 1, 5.0)
        assert 1.0 <= out_again["difficulty"] <= 10.0
        s_d = (out_again["stability"], out_again["difficulty"])


@e2e_case(
    case_id="SELF-07",
    tier=0,
    feature="SELF",
    desc="Loopback HTTP client (CORS/PNA + JSON-RPC + zstd Sync v11) & ManagedProcess teardown",
)
def test_http_client_and_process_teardown(ctx: E2EContext) -> None:
    class MockHandler(BaseHTTPRequestHandler):
        def log_message(self, fmt: str, *args) -> None:
            return

        def do_OPTIONS(self) -> None:
            origin = self.headers.get("Origin", "*")
            self.send_response(204)
            self.send_header("Access-Control-Allow-Origin", origin)
            self.send_header("Access-Control-Allow-Methods", "POST, OPTIONS")
            self.send_header("Access-Control-Allow-Headers", "Content-Type")
            self.send_header("Access-Control-Allow-Private-Network", "true")
            self.end_headers()

        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length)
            if self.path == "/sync/hostKey":
                sync_hdr = json.loads(self.headers.get("anki-sync", "{}"))
                assert sync_hdr.get("v") == 11
                payload = json.loads(driver_client.zstd_decompress(raw).decode("utf-8"))
                resp_bytes = driver_client.zstd_compress(
                    json.dumps({"key": f"hkey-{payload['u']}"}).encode("utf-8")
                )
                self.send_response(200)
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Length", str(len(resp_bytes)))
                self.end_headers()
                self.wfile.write(resp_bytes)
                return

            req = json.loads(raw.decode("utf-8"))
            if req.get("action") == "version":
                body = json.dumps({"result": 6, "error": None}).encode("utf-8")
            else:
                body = json.dumps({"result": None, "error": "unsupported action"}).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Access-Control-Allow-Origin", self.headers.get("Origin", "*"))
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    port = process.allocate_ephemeral_port()
    server = ThreadingHTTPServer(("127.0.0.1", port), MockHandler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        assert process.wait_for_tcp("127.0.0.1", port, timeout_secs=5.0)
        st, hdrs, _ = http_client.ankiconnect_options(
            "127.0.0.1", port, origin="chrome-extension://yomitan"
        )
        assert st in (200, 204)
        oracles.assert_cors_pna_headers(hdrs, expected_origin="chrome-extension://yomitan")

        st, _, body = http_client.ankiconnect_post(
            "127.0.0.1", port, "version", {}, origin="chrome-extension://yomitan"
        )
        assert oracles.assert_ankiconnect_ok(st, body) == 6

        st, _, err_body = http_client.ankiconnect_post("127.0.0.1", port, "unknownAction")
        oracles.assert_ankiconnect_error(st, err_body, expected_substr="unsupported")

        sync = http_client.SyncHttpClient(
            "127.0.0.1",
            port,
            compress_fn=driver_client.zstd_compress,
            decompress_fn=driver_client.zstd_decompress,
        )
        s_code, s_body = sync.host_key("alice", "secret")
        assert s_code == 200
        assert s_body == {"key": "hkey-alice"}
        assert sync.hkey == "hkey-alice"
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=2.0)

    # Verify ManagedProcess clean SIGTERM teardown.
    with process.ManagedProcess(
        [sys.executable, "-c", "import time; time.sleep(30)"],
        ctx.make_subdir("proc_logs"),
        name="sleeper",
    ) as proc:
        assert proc.poll() is None
    assert proc.poll() is not None


@e2e_case(
    case_id="SELF-08",
    tier=0,
    feature="SELF",
    desc="Committed offline Yomitan, Hoshi Reader, and RWKV fixture files parse cleanly",
)
def test_committed_offline_fixtures_valid(ctx: E2EContext) -> None:
    yomitan = json.loads(
        (ctx.e2e_root / "fixtures" / "ankiconnect" / "yomitan_corpus.json").read_text("utf-8")
    )
    assert len(yomitan["steps"]) >= 10
    assert any(s.get("action") == "multi" for s in yomitan["steps"])

    hoshi = json.loads(
        (ctx.e2e_root / "fixtures" / "ankiconnect" / "hoshi_reader_corpus.json").read_text("utf-8")
    )
    assert len(hoshi["notes"]) >= 2
    assert len(hoshi["duplicate_scope_checks"]) == 2

    rwkv_spec = json.loads(
        (ctx.e2e_root / "fixtures" / "rwkv" / "rwkv_spec_vectors.json").read_text("utf-8")
    )
    assert set(rwkv_spec["weight_formats"]) == {"F32", "Int8", "T24"}
    assert rwkv_spec["tolerances"]["F32"] <= 1e-4


@e2e_case(
    case_id="SELF-09",
    tier=0,
    feature="SELF",
    desc="Runner CLI rejects empty filters/missing tiers with non-zero exit code",
)
def test_runner_cli_exit_code_semantics(ctx: E2EContext) -> None:
    run_bin = str(ctx.e2e_root / "run")

    # --self-test --list must succeed and enumerate all SELF-* cases.
    rc, out, err, _ = process.run_cli([run_bin, "--self-test", "--list"])
    assert rc == 0, f"--self-test --list failed: {err}"
    assert "SELF-01" in out and "SELF-09" in out

    # Nonexistent filter must exit non-zero (never treat 0 tests as PASS).
    rc_empty, _, _, _ = process.run_cli(
        [run_bin, "--self-test", "--filter", "__NONEXISTENT_CASE_XYZ__"]
    )
    assert rc_empty != 0, "expected non-zero exit when 0 tests match filter"
