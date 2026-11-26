"""Subprocess management, cargo binary discovery, ephemeral loopback ports, and teardown."""

from __future__ import annotations

import os
from pathlib import Path
import signal
import socket
import subprocess
import time
from typing import Dict, Iterable, List, Mapping, Optional, Sequence, Tuple


REPO_ROOT = Path(__file__).resolve().parent.parent.parent


class ProcessError(RuntimeError):
    """Raised when a managed subprocess fails to build, start, or stop cleanly."""


def allocate_ephemeral_port(host: str = "127.0.0.1") -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        sock.bind((host, 0))
        return int(sock.getsockname()[1])


def is_tcp_listening(host: str, port: int, timeout: float = 0.25) -> bool:
    try:
        with socket.create_connection((host, port), timeout=timeout):
            return True
    except OSError:
        return False


def wait_for_tcp(
    host: str,
    port: int,
    *,
    timeout_secs: float = 15.0,
    proc: Optional[subprocess.Popen] = None,
) -> bool:
    deadline = time.monotonic() + timeout_secs
    while time.monotonic() < deadline:
        if proc is not None and proc.poll() is not None:
            return False
        if is_tcp_listening(host, port, timeout=0.2):
            return True
        time.sleep(0.05)
    return False


def run_cli(
    cmd: Sequence[str],
    *,
    cwd: Optional[Path] = None,
    env: Optional[Dict[str, str]] = None,
    stdin_bytes: Optional[bytes] = None,
    timeout: float = 120.0,
) -> Tuple[int, str, str, int]:
    merged_env = os.environ.copy()
    merged_env.setdefault("CARGO_TERM_COLOR", "never")
    if env:
        merged_env.update(env)

    t0 = time.monotonic()
    proc = subprocess.run(
        list(cmd),
        cwd=str(cwd or REPO_ROOT),
        env=merged_env,
        input=stdin_bytes,
        capture_output=True,
        timeout=timeout,
    )
    elapsed_ms = int(round((time.monotonic() - t0) * 1000.0))
    return (
        proc.returncode,
        proc.stdout.decode("utf-8", "replace"),
        proc.stderr.decode("utf-8", "replace"),
        elapsed_ms,
    )


_WORKSPACE_BINS: Dict[Tuple[str, str], Path] = {}


def ensure_workspace_binary(
    package: str,
    binary_name: Optional[str] = None,
    *,
    profile: str = "fast",
    offline: bool = True,
) -> Path:
    """Builds a workspace binary via cargo and returns its executable path."""
    bin_name = binary_name or package
    cache_key = (package, bin_name, profile)
    if cache_key in _WORKSPACE_BINS and _WORKSPACE_BINS[cache_key].is_file():
        return _WORKSPACE_BINS[cache_key]

    cmd = ["cargo", "build"]
    if (REPO_ROOT / "Cargo.lock").is_file():
        cmd.append("--locked")
    if offline:
        cmd.append("--offline")
    cmd.extend(["--profile", profile, "-p", package, "--bin", bin_name])

    rc, stdout, stderr, _ = run_cli(cmd, cwd=REPO_ROOT, timeout=300.0)
    if rc != 0:
        raise ProcessError(
            f"failed to build workspace binary {package}/{bin_name} (rc={rc}):\n"
            f"stdout:\n{stdout}\nstderr:\n{stderr}"
        )

    profile_dir = "debug" if profile == "dev" else profile
    bin_path = REPO_ROOT / "target" / profile_dir / bin_name
    if not bin_path.is_file():
        raise ProcessError(f"built binary not found at {bin_path}")
    _WORKSPACE_BINS[cache_key] = bin_path
    return bin_path


class ManagedProcess:
    """Context-managed subprocess with stdout/stderr log files and clean SIGTERM->SIGKILL teardown."""

    def __init__(
        self,
        cmd: Sequence[str],
        log_dir: Path,
        *,
        name: str = "proc",
        cwd: Optional[Path] = None,
        env: Optional[Dict[str, str]] = None,
    ) -> None:
        self.cmd = list(cmd)
        self.log_dir = log_dir
        self.name = name
        self.cwd = cwd or REPO_ROOT
        self.env = env
        self.stdout_path = log_dir / f"{name}.stdout.log"
        self.stderr_path = log_dir / f"{name}.stderr.log"
        self.proc: Optional[subprocess.Popen] = None
        self._stdout_f = None
        self._stderr_f = None

    def start(self) -> "ManagedProcess":
        self.log_dir.mkdir(parents=True, exist_ok=True)
        self._stdout_f = self.stdout_path.open("wb")
        self._stderr_f = self.stderr_path.open("wb")
        merged_env = os.environ.copy()
        if self.env:
            merged_env.update(self.env)
        self.proc = subprocess.Popen(
            self.cmd,
            cwd=str(self.cwd),
            env=merged_env,
            stdout=self._stdout_f,
            stderr=self._stderr_f,
        )
        return self

    def poll(self) -> Optional[int]:
        if self.proc is None:
            return None
        return self.proc.poll()

    def stop(self, timeout_secs: float = 5.0) -> Optional[int]:
        if self.proc is None:
            return None
        try:
            if self.proc.poll() is None:
                self.proc.send_signal(signal.SIGTERM)
                try:
                    self.proc.wait(timeout=timeout_secs)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
                    self.proc.wait(timeout=timeout_secs)
            return self.proc.returncode
        finally:
            if self._stdout_f is not None:
                self._stdout_f.close()
                self._stdout_f = None
            if self._stderr_f is not None:
                self._stderr_f.close()
                self._stderr_f = None

    def read_logs(self) -> Tuple[str, str]:
        out = self.stdout_path.read_text("utf-8", "replace") if self.stdout_path.is_file() else ""
        err = self.stderr_path.read_text("utf-8", "replace") if self.stderr_path.is_file() else ""
        return out, err

    def __enter__(self) -> "ManagedProcess":
        return self.start()

    def __exit__(self, exc_type, exc, tb) -> None:
        self.stop()


class MataServerHandle:
    """Manages a live `mata-server` subprocess with ephemeral loopback ports and restart support."""

    def __init__(
        self,
        data_dir: Path,
        log_dir: Path,
        *,
        enable_ankiconnect: bool = True,
        ankiconnect_user: str = "default",
        extra_args: Optional[Sequence[str]] = None,
        binary_path: Optional[Path] = None,
        startup_timeout_secs: float = 15.0,
        users: Optional[Mapping[str, str]] = None,
    ) -> None:
        self.data_dir = data_dir
        self.log_dir = log_dir
        self.enable_ankiconnect = enable_ankiconnect
        self.ankiconnect_user = ankiconnect_user
        self.extra_args = list(extra_args or [])
        self.binary_path = binary_path
        self.startup_timeout_secs = startup_timeout_secs
        # Sync accounts to create before the first start. Registration is
        # closed, so a test must provision every user it logs in with.
        self.users: Dict[str, str] = dict(users or {})
        self._provisioned: Dict[str, str] = {}
        self.sync_port: int = 0
        self.ankiconnect_port: Optional[int] = None
        self._managed: Optional[ManagedProcess] = None
        self._start_count = 0

    def start(self, max_retries: int = 3) -> "MataServerHandle":
        if self.binary_path is None:
            self.binary_path = ensure_workspace_binary("mata-server")
        self.data_dir.mkdir(parents=True, exist_ok=True)
        for name, password in self.users.items():
            self.ensure_user(name, password)

        last_err = ""
        for attempt in range(max_retries):
            sync_port = allocate_ephemeral_port()
            ac_port = allocate_ephemeral_port() if self.enable_ankiconnect else None
            if ac_port is not None and ac_port == sync_port:
                ac_port = allocate_ephemeral_port()

            cmd: List[str] = [
                str(self.binary_path),
                "--bind",
                f"127.0.0.1:{sync_port}",
                "--data-dir",
                str(self.data_dir),
            ]
            if self.enable_ankiconnect and ac_port is not None:
                cmd.extend(
                    [
                        "--ankiconnect",
                        "--ankiconnect-bind",
                        f"127.0.0.1:{ac_port}",
                        "--ankiconnect-user",
                        self.ankiconnect_user,
                    ]
                )
            cmd.extend(self.extra_args)

            self._start_count += 1
            proc = ManagedProcess(
                cmd,
                self.log_dir,
                name=f"mata-server-{self._start_count}",
            ).start()

            sync_ok = wait_for_tcp(
                "127.0.0.1",
                sync_port,
                timeout_secs=self.startup_timeout_secs,
                proc=proc.proc,
            )
            ac_ok = True
            if sync_ok and ac_port is not None:
                ac_ok = wait_for_tcp(
                    "127.0.0.1",
                    ac_port,
                    timeout_secs=self.startup_timeout_secs,
                    proc=proc.proc,
                )

            if sync_ok and ac_ok:
                self.sync_port = sync_port
                self.ankiconnect_port = ac_port
                self._managed = proc
                return self

            rc = proc.stop()
            stdout, stderr = proc.read_logs()
            last_err = (
                f"attempt {attempt + 1}/{max_retries} failed (rc={rc}):\n"
                f"cmd={' '.join(cmd)}\nstdout:\n{stdout}\nstderr:\n{stderr}"
            )

        raise ProcessError(f"failed to start mata-server:\n{last_err}")

    def ensure_user(self, name: str, password: str) -> None:
        """Creates a sync account via `mata-server user add` (the only way
        accounts come to exist). Idempotent: an existing account keeps its
        original password. Works while the server runs, since it re-reads
        the account file on the next request."""
        if name in self._provisioned:
            return
        if self.binary_path is None:
            self.binary_path = ensure_workspace_binary("mata-server")
        self.data_dir.mkdir(parents=True, exist_ok=True)
        rc, stdout, stderr, _ = run_cli(
            [str(self.binary_path), "user", "add", name, "--data-dir", str(self.data_dir)],
            stdin_bytes=(password + "\n").encode("utf-8"),
            timeout=60.0,
        )
        if rc != 0 and "already exists" not in stderr:
            raise ProcessError(
                f"mata-server user add {name!r} failed (rc={rc}):\nstdout:\n{stdout}\nstderr:\n{stderr}"
            )
        self._provisioned[name] = password

    def stop(self) -> Optional[int]:
        if self._managed is not None:
            rc = self._managed.stop()
            self._managed = None
            return rc
        return None

    def restart(self) -> "MataServerHandle":
        self.stop()
        return self.start()

    def sync_url(self) -> str:
        return f"http://127.0.0.1:{self.sync_port}"

    def ankiconnect_url(self) -> str:
        if self.ankiconnect_port is None:
            raise ProcessError("ankiconnect was not enabled on this MataServerHandle")
        return f"http://127.0.0.1:{self.ankiconnect_port}"

    def read_logs(self) -> Tuple[str, str]:
        if self._managed is not None:
            return self._managed.read_logs()
        return "", ""

    def __enter__(self) -> "MataServerHandle":
        return self.start()

    def __exit__(self, exc_type, exc, tb) -> None:
        self.stop()
