"""Builds and invokes the isolated Rust driver (`e2e/driver/`)."""

from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import subprocess
from typing import Any, Dict, Iterable, Optional, Tuple


REPO_ROOT = Path(__file__).resolve().parent.parent.parent
DRIVER_MANIFEST = REPO_ROOT / "e2e" / "driver" / "Cargo.toml"
E2E_TARGET_DIR = REPO_ROOT / "output" / "e2e" / "target"

_BUILT_BINS: Dict[Tuple[str, ...], Path] = {}


class DriverError(RuntimeError):
    """Raised when the driver process fails to build or execute."""


class DriverApiError(RuntimeError):
    """Raised when a driver JSON command returns `ok: false` and `check=True`."""

    def __init__(self, error_kind: str, message: str) -> None:
        self.error_kind = error_kind
        self.message = message
        super().__init__(f"{error_kind}: {message}")


def _normalize_features(features: Iterable[str]) -> Tuple[str, ...]:
    cleaned = sorted({f.strip() for f in features if f and f.strip()})
    return tuple(cleaned)


def _feature_bin_path(feat_key: Tuple[str, ...]) -> Path:
    slug = "default" if not feat_key else "__".join(feat_key)
    return E2E_TARGET_DIR / "debug" / f"mata-e2e-driver--{slug}"


def ensure_driver_built(features: Iterable[str] = ()) -> Path:
    """Compiles `e2e/driver` offline into `output/e2e/target` and returns binary path."""
    feat_key = _normalize_features(features)
    cached_bin = _BUILT_BINS.get(feat_key)
    if cached_bin is not None and cached_bin.is_file():
        return cached_bin

    E2E_TARGET_DIR.mkdir(parents=True, exist_ok=True)
    cmd = [
        "cargo",
        "build",
        "--manifest-path",
        str(DRIVER_MANIFEST),
        "--offline",
    ]
    if feat_key:
        cmd.extend(["--features", ",".join(feat_key)])

    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(E2E_TARGET_DIR)
    env["CARGO_TERM_COLOR"] = "never"

    proc = subprocess.run(
        cmd,
        cwd=str(REPO_ROOT),
        env=env,
        capture_output=True,
        text=True,
        timeout=300,
    )
    if proc.returncode != 0:
        raise DriverError(
            f"failed to build e2e/driver (features={feat_key}, rc={proc.returncode}):\n"
            f"stdout:\n{proc.stdout}\nstderr:\n{proc.stderr}"
        )

    bin_path = E2E_TARGET_DIR / "debug" / "mata-e2e-driver"
    if not bin_path.is_file():
        raise DriverError(f"expected driver binary at {bin_path} after build")

    # Copy into a feature-tagged path so building `default` never clobbers `core-api`
    # or `scheduler-api` binaries cached within the same test runner process.
    tagged_bin = _feature_bin_path(feat_key)
    tmp_tagged = tagged_bin.with_suffix(".tmp")
    shutil.copy2(bin_path, tmp_tagged)
    os.replace(tmp_tagged, tagged_bin)

    _BUILT_BINS[feat_key] = tagged_bin
    return tagged_bin


def run_driver_bytes(
    subcommand: str,
    args: Iterable[str] = (),
    stdin_bytes: Optional[bytes] = None,
    features: Iterable[str] = (),
    timeout: int = 60,
) -> subprocess.CompletedProcess:
    bin_path = ensure_driver_built(features=features)
    cmd = [str(bin_path), subcommand, *args]
    return subprocess.run(
        cmd,
        cwd=str(REPO_ROOT),
        input=stdin_bytes,
        capture_output=True,
        timeout=timeout,
    )


def zstd_compress(data: bytes, level: int = 3) -> bytes:
    proc = run_driver_bytes(
        "zstd-compress",
        args=["--level", str(level)],
        stdin_bytes=data,
    )
    if proc.returncode != 0:
        raise DriverError(
            f"zstd-compress failed (rc={proc.returncode}): {proc.stderr.decode('utf-8', 'replace')}"
        )
    return proc.stdout


def zstd_decompress(data: bytes, max_bytes: int = 64 * 1024 * 1024) -> bytes:
    proc = run_driver_bytes(
        "zstd-decompress",
        args=["--max-bytes", str(max_bytes)],
        stdin_bytes=data,
    )
    if proc.returncode != 0:
        raise DriverError(
            f"zstd-decompress failed (rc={proc.returncode}): {proc.stderr.decode('utf-8', 'replace')}"
        )
    return proc.stdout


def call_json(
    subcommand: str,
    payload: Optional[Dict[str, Any]] = None,
    features: Iterable[str] = (),
    check: bool = True,
    timeout: int = 60,
) -> Dict[str, Any]:
    stdin_bytes = b"" if payload is None else json.dumps(payload).encode("utf-8")
    proc = run_driver_bytes(
        subcommand,
        stdin_bytes=stdin_bytes,
        features=features,
        timeout=timeout,
    )
    stdout_str = proc.stdout.decode("utf-8", "replace").strip()
    stderr_str = proc.stderr.decode("utf-8", "replace").strip()
    if proc.returncode != 0:
        raise DriverError(
            f"driver `{subcommand}` exited {proc.returncode}: stdout={stdout_str!r} stderr={stderr_str!r}"
        )
    try:
        parsed = json.loads(stdout_str)
    except json.JSONDecodeError as exc:
        raise DriverError(
            f"driver `{subcommand}` returned invalid JSON: {exc}; raw={stdout_str!r}"
        ) from exc

    if not isinstance(parsed, dict) or "ok" not in parsed:
        raise DriverError(f"driver `{subcommand}` returned malformed envelope: {parsed!r}")

    if not parsed["ok"] and check:
        raise DriverApiError(
            parsed.get("error_kind", "UnknownError"),
            parsed.get("error", ""),
        )
    return parsed


def self_test() -> Dict[str, Any]:
    resp = call_json("self-test", payload=None, features=(), check=True)
    return resp["result"]
