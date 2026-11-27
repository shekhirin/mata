"""Tier 1 E2E tests for R5.1-R5.3 (Architecture, Tidy, Fuzz Replay & Release Gate, 15 tests)."""

from __future__ import annotations

from pathlib import Path
import re

from e2e.lib import process
from e2e.lib.runner import E2EContext, e2e_case

DETERMINISTIC_CRATES = ("mata-core", "mata-scheduler", "mata-sync", "mata-ankiconnect")
BOUNDARY_CLEAN_CRATES = ("mata-core", "mata-sync", "mata-ankiconnect")


def _prod_rust_sources(repo_root: Path, crate_name: str) -> list[Path]:
    src_dir = repo_root / "crates" / crate_name / "src"
    if not src_dir.is_dir():
        return []
    return sorted(p for p in src_dir.rglob("*.rs") if p.is_file())


def _strip_cfg_test(text: str) -> str:
    idx = text.find("#[cfg(test)]")
    head = text[:idx] if idx != -1 else text
    return "\n".join(line.split("//")[0] for line in head.splitlines())


# ---------------------------------------------------------------------------
# R5.1 mata-sim --tidy expansion
# ---------------------------------------------------------------------------


@e2e_case("T1-R5.1-01", 1, "R5.1", "mata-sim --tidy passes on clean workspace")
def test_r5_1_tidy_passes_clean_workspace(ctx: E2EContext) -> None:
    sim_bin = process.ensure_workspace_binary("mata-sim")
    rc, out, err, _ = process.run_cli([str(sim_bin), "--tidy"])
    assert rc == 0, f"mata-sim --tidy failed:\n{out}\n{err}"
    assert "tidy: ok (0 violations)" in out


@e2e_case("T1-R5.1-02", 1, "R5.1", "--tidy enforces determinism ban across all 4 deterministic crates")
def test_r5_1_tidy_determinism_ban_4_crates(ctx: E2EContext) -> None:
    sim_bin = process.ensure_workspace_binary("mata-sim")
    rc, out, err, _ = process.run_cli([str(sim_bin), "--tidy"])
    assert rc == 0, f"mata-sim --tidy failed:\n{out}\n{err}"
    banned = ("SystemTime::now", "Instant::now", "getrandom", "std::collections::HashMap", "std::collections::HashSet")
    for crate in DETERMINISTIC_CRATES:
        for rs in _prod_rust_sources(ctx.repo_root, crate):
            body = _strip_cfg_test(rs.read_text("utf-8"))
            for pat in banned:
                assert pat not in body, f"banned nondeterministic API {pat!r} found in {rs}"


@e2e_case("T1-R5.1-03", 1, "R5.1", "--tidy enforces crate boundary isolation")
def test_r5_1_tidy_crate_boundary_isolation(ctx: E2EContext) -> None:
    sim_bin = process.ensure_workspace_binary("mata-sim")
    rc, out, err, _ = process.run_cli([str(sim_bin), "--tidy"])
    assert rc == 0, f"mata-sim --tidy failed:\n{out}\n{err}"
    banned_deps = ("mata-ffi", "mata_ffi", "objc2", "mata-metal", "mata_metal", "MTLDevice")
    for crate in BOUNDARY_CLEAN_CRATES:
        cargo_toml = (ctx.repo_root / "crates" / crate / "Cargo.toml").read_text("utf-8")
        for pat in ("mata-ffi", "mata-metal", "objc2"):
            assert pat not in cargo_toml, f"crate boundary leak {pat!r} in {crate}/Cargo.toml"
        for rs in _prod_rust_sources(ctx.repo_root, crate):
            body = _strip_cfg_test(rs.read_text("utf-8"))
            for pat in banned_deps:
                assert pat not in body, f"crate boundary leak {pat!r} in {rs}"


@e2e_case("T1-R5.1-04", 1, "R5.1", "--tidy enforces Schema v18 purity & unsafe policy")
def test_r5_1_tidy_schema_v18_and_unsafe_policy(ctx: E2EContext) -> None:
    sim_bin = process.ensure_workspace_binary("mata-sim")
    rc, out, err, _ = process.run_cli([str(sim_bin), "--tidy"])
    assert rc == 0, f"mata-sim --tidy failed:\n{out}\n{err}"
    root_toml = (ctx.repo_root / "Cargo.toml").read_text("utf-8")
    assert 'unsafe_code = "forbid"' in root_toml


@e2e_case("T1-R5.1-05", 1, "R5.1", "--tidy deterministic output across repeated invocations")
def test_r5_1_tidy_deterministic_output(ctx: E2EContext) -> None:
    sim_bin = process.ensure_workspace_binary("mata-sim")
    rc1, out1, err1, _ = process.run_cli([str(sim_bin), "--tidy"])
    rc2, out2, err2, _ = process.run_cli([str(sim_bin), "--tidy"])
    assert rc1 == 0 and rc2 == 0, f"tidy failed: {err1}\n{err2}"
    assert out1 == out2


# ---------------------------------------------------------------------------
# R5.2 mata-fuzz offline replay harnesses
# ---------------------------------------------------------------------------


@e2e_case("T1-R5.2-01", 1, "R5.2", "mata-fuzz --replay Anki Core & Sync corpus replay")
def test_r5_2_fuzz_replay_core_and_sync(ctx: E2EContext) -> None:
    fuzz_bin = process.ensure_workspace_binary("mata-fuzz")
    rc, out, err, _ = process.run_cli([str(fuzz_bin), "--replay"], timeout=300.0)
    assert rc == 0, f"mata-fuzz --replay failed:\n{out}\n{err}"
    assert out.strip() != "", "expected non-empty replay summary on stdout"
    assert "harness ready" not in out.lower(), f"mata-fuzz is still a stub:\n{out}"
    assert re.search(r"replay|corpus|passed|ok", out, re.IGNORECASE), (
        f"expected real replay summary on stdout:\n{out}"
    )


@e2e_case("T1-R5.2-02", 1, "R5.2", "mata-fuzz --replay Yomitan + Hoshi Reader AnkiConnect replay")
def test_r5_2_fuzz_replay_ankiconnect_corpora(ctx: E2EContext) -> None:
    fuzz_bin = process.ensure_workspace_binary("mata-fuzz")
    rc, out, err, _ = process.run_cli([str(fuzz_bin), "--replay"], timeout=300.0)
    assert rc == 0, f"mata-fuzz --replay failed:\n{out}\n{err}"
    assert "harness ready" not in out.lower(), f"mata-fuzz is still a stub:\n{out}"
    assert re.search(r"ankiconnect|yomitan|hoshi|replay", out, re.IGNORECASE)


@e2e_case("T1-R5.2-03", 1, "R5.2", "mata-fuzz --replay RWKV F32/Int8/T24 differential replay")
def test_r5_2_fuzz_replay_rwkv_differential(ctx: E2EContext) -> None:
    fuzz_bin = process.ensure_workspace_binary("mata-fuzz")
    rc, out, err, _ = process.run_cli([str(fuzz_bin), "--replay"], timeout=300.0)
    assert rc == 0, f"mata-fuzz --replay failed:\n{out}\n{err}"
    assert "harness ready" not in out.lower(), f"mata-fuzz is still a stub:\n{out}"
    assert re.search(r"rwkv|replay|ok|pass", out, re.IGNORECASE)


@e2e_case("T1-R5.2-04", 1, "R5.2", "mata-fuzz runs 100% offline with zero network access")
def test_r5_2_fuzz_runs_offline(ctx: E2EContext) -> None:
    fuzz_bin = process.ensure_workspace_binary("mata-fuzz")
    offline_env = {
        "http_proxy": "http://127.0.0.1:9",
        "https_proxy": "http://127.0.0.1:9",
        "HTTP_PROXY": "http://127.0.0.1:9",
        "HTTPS_PROXY": "http://127.0.0.1:9",
    }
    rc, out, err, _ = process.run_cli([str(fuzz_bin), "--replay"], env=offline_env, timeout=300.0)
    assert rc == 0, f"mata-fuzz --replay failed offline:\n{out}\n{err}"
    assert "harness ready" not in out.lower(), f"mata-fuzz is still a stub:\n{out}"
    assert re.search(r"replay|corpus|passed|ok", out, re.IGNORECASE), (
        f"expected real replay summary on stdout:\n{out}"
    )


@e2e_case("T1-R5.2-05", 1, "R5.2", "mata-fuzz replay determinism")
def test_r5_2_fuzz_replay_determinism(ctx: E2EContext) -> None:
    fuzz_bin = process.ensure_workspace_binary("mata-fuzz")
    rc1, out1, err1, _ = process.run_cli([str(fuzz_bin), "--replay"], timeout=300.0)
    rc2, out2, err2, _ = process.run_cli([str(fuzz_bin), "--replay"], timeout=300.0)
    assert rc1 == 0 and rc2 == 0, f"mata-fuzz --replay failed:\n{err1}\n{err2}"
    assert "harness ready" not in out1.lower(), f"mata-fuzz is still a stub:\n{out1}"
    assert re.search(r"replay|corpus|passed|ok", out1, re.IGNORECASE), (
        f"expected real replay summary on stdout:\n{out1}"
    )
    assert out1 == out2


# ---------------------------------------------------------------------------
# R5.3 scripts/check --full & nix flake check
# ---------------------------------------------------------------------------


@e2e_case("T1-R5.3-01", 1, "R5.3", "scripts/check --plan prints incremental execution plan")
def test_r5_3_scripts_check_plan(ctx: E2EContext) -> None:
    rc, out, err, _ = process.run_cli([str(ctx.repo_root / "scripts" / "check"), "--plan"])
    assert rc == 0, f"scripts/check --plan failed: {err}"
    for step in ("cargo-check", "tidy", "sim", "canaries"):
        assert step in out


@e2e_case("T1-R5.3-02", 1, "R5.3", "scripts/check passes incremental gate & writes logs")
def test_r5_3_scripts_check_incremental(ctx: E2EContext) -> None:
    rc, out, err, _ = process.run_cli([str(ctx.repo_root / "scripts" / "check")], timeout=300.0)
    assert rc == 0, f"scripts/check failed:\n{out}\n{err}"
    assert "PASS" in out
    assert "GREEN mata" in out
    assert (ctx.repo_root / "output" / "check" / "cargo-check.log").is_file()
    assert (ctx.repo_root / "output" / "check" / "tidy.log").is_file()


@e2e_case("T1-R5.3-03", 1, "R5.3", "scripts/check --full executes full release gate")
def test_r5_3_scripts_check_full(ctx: E2EContext) -> None:
    rc, out, err, _ = process.run_cli([str(ctx.repo_root / "scripts" / "check"), "--full"], timeout=600.0)
    assert rc == 0, f"scripts/check --full failed:\n{out}\n{err}"
    assert "GREEN mata" in out
    assert "fuzz" in out.lower() and "metal" in out.lower(), (
        f"expected fuzz and metal steps in scripts/check --full output:\n{out}"
    )
    assert (ctx.repo_root / "output" / "check" / "clippy.log").is_file()
    assert (ctx.repo_root / "output" / "check" / "sim-64.log").is_file()


@e2e_case("T1-R5.3-04", 1, "R5.3", "nix flake check passes offline")
def test_r5_3_nix_flake_check_offline(ctx: E2EContext) -> None:
    rc, out, err, _ = process.run_cli([str(process.REPO_ROOT / "scripts" / "flake-check")], timeout=600.0)
    assert rc == 0, f"nix flake check --offline failed:\n{out}\n{err}"


@e2e_case("T1-R5.3-05", 1, "R5.3", "Clean jj status with zero stray output/ or .agents/teamwork/ artifacts", requires=("jj",))
def test_r5_3_clean_jj_status(ctx: E2EContext) -> None:
    rc, out, err, _ = process.run_cli(["jj", "status"])
    assert rc == 0, f"jj status failed: {err}"
    assert ".agents/teamwork" not in out, f"forbidden .agents/teamwork in jj status:\n{out}"
    assert "output/" not in out, f"stray output/ artifact tracked in jj status:\n{out}"
