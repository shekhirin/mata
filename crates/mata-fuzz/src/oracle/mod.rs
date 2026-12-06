//! Upstream reference processes for the differential suites: pinned Anki (pylib + its
//! sync server) and the AnkiConnect add-on inside real Anki desktop, installed by
//! `scripts/fetch-oracles` into `output/oracles/` and driven offline over pipes and
//! loopback HTTP.

pub mod canon;
pub mod http;
pub mod tee;

use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub const PINS: &str = include_str!("../../../../oracles/pins.json");
const UV_LOCK: &str = include_str!("../../../../oracles/uv.lock");
pub const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// Anki desktop's cold start (Qt WebEngine, profile, add-on load) takes seconds on a
/// laptop; a minute separates "slow" from "hung" with a wide margin.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(120);
/// The slowest single request is a full sync or package import of a fuzz-sized collection.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(120);
const PROXY_VARS: [&str; 6] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
];
/// Lines of a dead oracle's stderr worth showing in a failure.
const STDERR_TAIL_LINES: usize = 30;

/// The installed oracle environment, verified against the pins this binary was built with.
pub struct OracleEnv {
    root: PathBuf,
    repo: PathBuf,
}

impl OracleEnv {
    /// `MATA_ORACLES_DIR` or `output/oracles`; a missing or stale install is an error, never
    /// a skip: the release gate must not pass without having compared against upstream.
    pub fn locate() -> Result<Self, String> {
        let repo = PathBuf::from(REPO_ROOT);
        let root = std::env::var_os("MATA_ORACLES_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| repo.join("output/oracles"));
        let stamp = std::fs::read_to_string(root.join("stamp")).map_err(|err| {
            format!(
                "no oracle install at {} ({err}); run scripts/fetch-oracles",
                root.display()
            )
        })?;
        let want = hex(&Sha256::digest(format!("{PINS}{UV_LOCK}")));
        if stamp.trim() != want {
            return Err(format!(
                "oracle install at {} is stale (stamp {}, pins {want}); run scripts/fetch-oracles",
                root.display(),
                stamp.trim()
            ));
        }
        Ok(Self { root, repo })
    }

    fn python(&self) -> Command {
        let mut cmd = Command::new(self.root.join("venv/bin/python"));
        // Upstream reads the host timezone for day boundaries (scheduler cutoffs, import
        // due shifts); pinning it keeps results host-independent and matches Mata's
        // offset-less collections, which count days in UTC.
        cmd.arg("-I").env("TZ", "UTC");
        cmd
    }

    /// A clean scratch directory for one suite's oracle state, under ignored `output/`.
    pub fn scratch(&self, name: &str) -> Result<PathBuf, String> {
        let dir = self.repo.join("output/fuzz").join(name);
        if dir.exists() {
            std::fs::remove_dir_all(&dir).map_err(|e| format!("clear {}: {e}", dir.display()))?;
        }
        std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        Ok(dir)
    }

    /// Upstream collection operations over JSON lines (`oracles/anki_oracle.py`).
    pub fn pylib(&self, work: &Path) -> Result<Pylib, String> {
        let mut cmd = self.python();
        cmd.arg(self.repo.join("oracles/anki_oracle.py")).arg(work);
        let mut proc = Proc::spawn("anki_oracle.py", cmd, work)?;
        let stdin = proc.stdin()?;
        Ok(Pylib { proc, stdin })
    }

    /// [`Self::pylib`] with the process clock read from `time_file` through libfaketime
    /// (`MATA_LIBFAKETIME`, set by the dev shell from the pinned `libfaketime`) and with
    /// `ANKI_TEST_MODE`, which turns off upstream's interval fuzz. A missing library is an
    /// error, never a skip.
    pub fn pylib_timed(&self, work: &Path, time_file: &Path) -> Result<Pylib, String> {
        let lib = std::env::var_os("MATA_LIBFAKETIME")
            .map(PathBuf::from)
            .filter(|p| p.is_file())
            .ok_or("MATA_LIBFAKETIME is unset or missing; run inside nix develop")?;
        let mut cmd = self.python();
        cmd.arg(self.repo.join("oracles/anki_oracle.py"))
            .arg(work)
            .env("FAKETIME_TIMESTAMP_FILE", time_file)
            // Re-read the file on every call: the suite moves the clock between requests.
            .env("FAKETIME_NO_CACHE", "1")
            .env("ANKI_TEST_MODE", "1");
        if cfg!(target_os = "macos") {
            cmd.env("DYLD_INSERT_LIBRARIES", &lib)
                .env("DYLD_FORCE_FLAT_NAMESPACE", "1");
        } else {
            cmd.env("LD_PRELOAD", &lib);
        }
        let mut proc = Proc::spawn("anki_oracle.py", cmd, work)?;
        let stdin = proc.stdin()?;
        Ok(Pylib { proc, stdin })
    }

    /// Upstream's sync server (`python -m anki.syncserver`) with one account.
    pub fn sync_server(&self, work: &Path, user: &str, password: &str) -> Result<Server, String> {
        let mut cmd = self.python();
        cmd.args(["-m", "anki.syncserver"])
            .env("SYNC_USER1", format!("{user}:{password}"))
            .env("SYNC_BASE", work.join("server"))
            .env("SYNC_HOST", "127.0.0.1")
            .env("SYNC_PORT", "0")
            .env("NO_COLOR", "1");
        let mut proc = Proc::spawn("anki.syncserver", cmd, work)?;
        let line = proc.wait_line(|l| strip_ansi(l).contains(" listening"))?;
        let addr = parse_addr_after(&strip_ansi(&line), "addr=")?;
        Ok(Server { _proc: proc, addr })
    }

    /// Real Anki desktop, offscreen, with the pinned AnkiConnect add-on installed in a fresh
    /// profile under `work` and `origins` pre-granted.
    pub fn anki_desktop(&self, work: &Path, origins: &[&str]) -> Result<Server, String> {
        let mut cmd = self.python();
        cmd.arg(self.repo.join("oracles/anki_desktop.py"))
            .arg(work.join("base"))
            .arg(self.root.join("anki-connect"))
            .args(origins)
            .env("QT_QPA_PLATFORM", "offscreen");
        let mut proc = Proc::spawn("anki_desktop.py", cmd, work)?;
        let line = proc.wait_line(|l| l.starts_with("READY "))?;
        let port: u16 = line["READY ".len()..]
            .trim()
            .parse()
            .map_err(|e| format!("anki_desktop.py: bad READY line {line:?}: {e}"))?;
        Ok(Server {
            _proc: proc,
            addr: SocketAddr::from(([127, 0, 0, 1], port)),
        })
    }

    /// Mata's own `mata-server`, built next to this binary (`cargo build -p mata-server`).
    pub fn mata_server_bin() -> Result<PathBuf, String> {
        let bin = std::env::current_exe()
            .map_err(|e| format!("current exe: {e}"))?
            .with_file_name("mata-server");
        if !bin.is_file() {
            return Err(format!(
                "{} not built; build it with mata-fuzz (cargo build -p mata-fuzz -p mata-server)",
                bin.display()
            ));
        }
        Ok(bin)
    }

    pub fn mata_server(&self, work: &Path, args: &[&str]) -> Result<MataServer, String> {
        let bin = Self::mata_server_bin()?;
        Ok(MataServer {
            bin,
            data_dir: work.join("mata-server"),
            args: args.iter().map(|s| (*s).to_string()).collect(),
            work: work.to_path_buf(),
        })
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn parse_addr_after(line: &str, marker: &str) -> Result<SocketAddr, String> {
    let rest = line
        .split_once(marker)
        .map(|(_, r)| r)
        .ok_or_else(|| format!("no `{marker}` in {line:?}"))?;
    let token = rest.split_whitespace().next().unwrap_or_default();
    token
        .parse()
        .map_err(|e| format!("bad address {token:?} in {line:?}: {e}"))
}

/// A child process whose stdout lines arrive over a channel (so every wait is bounded)
/// and which is killed when dropped.
struct Proc {
    name: &'static str,
    child: Child,
    lines: Receiver<String>,
    stderr_log: PathBuf,
}

impl Proc {
    fn spawn(name: &'static str, mut cmd: Command, work: &Path) -> Result<Self, String> {
        let stderr_log = work.join(format!("{name}.stderr.log"));
        let stderr = std::fs::File::create(&stderr_log)
            .map_err(|e| format!("create {}: {e}", stderr_log.display()))?;
        // Oracles only talk to loopback servers; upstream's HTTP clients would still route
        // 127.0.0.1 through an inherited proxy (the offline gate sets dead ones).
        for var in PROXY_VARS {
            cmd.env_remove(var);
        }
        let mut child = cmd
            .current_dir(work)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .map_err(|e| format!("spawn {name}: {e}"))?;
        let stdout = child.stdout.take().ok_or("child stdout")?;
        let (tx, lines) = channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            name,
            child,
            lines,
            stderr_log,
        })
    }

    fn stdin(&mut self) -> Result<ChildStdin, String> {
        self.child
            .stdin
            .take()
            .ok_or_else(|| format!("{}: stdin already taken", self.name))
    }

    fn died(&self, why: &str) -> String {
        let tail = std::fs::read_to_string(&self.stderr_log).unwrap_or_default();
        let lines: Vec<&str> = tail.lines().collect();
        let start = lines.len().saturating_sub(STDERR_TAIL_LINES);
        format!(
            "{} {why}; stderr ({}):\n{}",
            self.name,
            self.stderr_log.display(),
            lines[start..].join("\n")
        )
    }

    fn next_line(&self, timeout: Duration) -> Result<String, String> {
        match self.lines.recv_timeout(timeout) {
            Ok(line) => Ok(line),
            Err(RecvTimeoutError::Timeout) => Err(self.died("timed out")),
            Err(RecvTimeoutError::Disconnected) => Err(self.died("exited")),
        }
    }

    fn wait_line(&mut self, done: impl Fn(&str) -> bool) -> Result<String, String> {
        loop {
            let line = self.next_line(STARTUP_TIMEOUT)?;
            if done(&line) {
                return Ok(line);
            }
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// An oracle-side refusal: upstream raised `kind` (its exception class) for this input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
    pub kind: String,
    pub error: String,
}

/// `anki_oracle.py`: one JSON request per line, one reply per line.
pub struct Pylib {
    proc: Proc,
    stdin: ChildStdin,
}

impl Pylib {
    /// `Ok(Err(_))` is upstream rejecting the input; `Err(_)` is the oracle itself failing.
    pub fn call(&mut self, req: &Value) -> Result<Result<Value, Rejection>, String> {
        let line = serde_json::to_string(req).map_err(|e| format!("encode request: {e}"))?;
        writeln!(self.stdin, "{line}")
            .and_then(|()| self.stdin.flush())
            .map_err(|e| self.proc.died(&format!("stdin closed ({e})")))?;
        let reply = self.proc.next_line(REPLY_TIMEOUT)?;
        let reply: Value = serde_json::from_str(&reply)
            .map_err(|e| format!("anki_oracle.py: bad reply {reply:?}: {e}"))?;
        if reply["ok"].as_bool() == Some(true) {
            return Ok(Ok(reply["result"].clone()));
        }
        let kind = reply["kind"].as_str().unwrap_or_default().to_string();
        let error = reply["error"].as_str().unwrap_or_default().to_string();
        // Upstream signals bad input with AnkiException subclasses (and ValueError for
        // ops the oracle cannot express); anything else is a crash in the oracle script.
        if matches!(
            kind.as_str(),
            "KeyError" | "TypeError" | "AttributeError" | "NameError" | "RuntimeError"
        ) {
            return Err(format!(
                "anki_oracle.py failed on {line}: {kind}: {error}\n{}",
                reply["trace"].as_str().unwrap_or_default()
            ));
        }
        Ok(Err(Rejection { kind, error }))
    }

    /// `call` for requests upstream must accept.
    pub fn ok(&mut self, req: Value) -> Result<Value, String> {
        self.call(&req)?
            .map_err(|r| format!("upstream rejected {req}: {}: {}", r.kind, r.error))
    }

    pub fn open(&mut self) -> Result<Value, String> {
        self.ok(json!({"op": "open"}))
    }
}

/// A listening oracle server, killed on drop.
pub struct Server {
    _proc: Proc,
    pub addr: SocketAddr,
}

/// How to start `mata-server`; `start` may be called again after `stop` (a restart keeps
/// `data_dir`).
pub struct MataServer {
    bin: PathBuf,
    data_dir: PathBuf,
    args: Vec<String>,
    work: PathBuf,
}

pub struct RunningMataServer {
    _proc: Proc,
    pub sync: SocketAddr,
    pub ankiconnect: Option<SocketAddr>,
}

impl MataServer {
    pub fn add_user(&self, user: &str, password: &str) -> Result<(), String> {
        let mut child = Command::new(&self.bin)
            .args(["user", "add", user, "--data-dir"])
            .arg(&self.data_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("mata-server user add: {e}"))?;
        child
            .stdin
            .take()
            .ok_or("mata-server stdin")?
            .write_all(format!("{password}\n").as_bytes())
            .map_err(|e| format!("mata-server user add: {e}"))?;
        let out = child
            .wait_with_output()
            .map_err(|e| format!("mata-server user add: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "mata-server user add: {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        Ok(())
    }

    pub fn start(&self) -> Result<RunningMataServer, String> {
        let mut cmd = Command::new(&self.bin);
        cmd.args(["--bind", "127.0.0.1:0", "--data-dir"])
            .arg(&self.data_dir)
            .args(&self.args);
        let mut proc = Proc::spawn("mata-server", cmd, &self.work)?;
        let line = proc.wait_line(|l| l.starts_with("sync listening on "))?;
        let sync = parse_addr_after(&line, "sync listening on ")?;
        let ankiconnect = if self.args.iter().any(|a| a == "--ankiconnect") {
            let line = proc.wait_line(|l| l.starts_with("ankiconnect listening on "))?;
            Some(parse_addr_after(&line, "ankiconnect listening on ")?)
        } else {
            None
        };
        Ok(RunningMataServer {
            _proc: proc,
            sync,
            ankiconnect,
        })
    }
}

/// Writes a suite's full failure list under `output/fuzz/` and returns its path.
pub fn write_log(suite: &str, lines: &[String]) -> String {
    let path = PathBuf::from(REPO_ROOT)
        .join("output/fuzz")
        .join(format!("{}.diff.log", suite.replace('/', "-")));
    let _ = std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")));
    match std::fs::write(&path, lines.join("\n") + "\n") {
        Ok(()) => path.display().to_string(),
        Err(e) => format!("<unwritable {}: {e}>", path.display()),
    }
}
