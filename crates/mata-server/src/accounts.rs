//! Persistent sync accounts (`<data-dir>/accounts.json`).
//!
//! Only the administrator CLI (`mata-server user ...`) writes the file; the
//! running server never does. The server re-reads it whenever its identity
//! (mtime, size, inode) changes, so `user add`, `user passwd` and
//! `user remove` take effect on the next request without a restart. Writes
//! are atomic renames, so the server never observes a half-written file.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{PoisonError, RwLock};
use std::time::SystemTime;

use mata_sync::auth::{Account, AccountRegistry, PBKDF2_SHA256_ITERATIONS, execute_login_plan};
use mata_sync::{SyncError, SyncResult};

use crate::platform::OsRng;

pub const ACCOUNTS_FILE: &str = "accounts.json";

/// Identity of the file contents as seen through metadata. An atomic rename
/// always produces a new inode, so even same-mtime rewrites are noticed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
    inode: u64,
}

fn stamp(path: &Path) -> Result<Option<FileStamp>, String> {
    match fs::metadata(path) {
        Ok(meta) => {
            #[cfg(unix)]
            let inode = std::os::unix::fs::MetadataExt::ino(&meta);
            #[cfg(not(unix))]
            let inode = 0;
            Ok(Some(FileStamp {
                modified: meta.modified().ok(),
                len: meta.len(),
                inode,
            }))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("stat {}: {err}", path.display())),
    }
}

fn read_registry(path: &Path) -> Result<AccountRegistry, String> {
    match fs::read(path) {
        Ok(bytes) => {
            let accounts: Vec<Account> = serde_json::from_slice(&bytes)
                .map_err(|err| format!("parse {}: {err}", path.display()))?;
            Ok(AccountRegistry::from_accounts(accounts))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(AccountRegistry::new()),
        Err(err) => Err(format!("read {}: {err}", path.display())),
    }
}

struct Loaded {
    stamp: Option<FileStamp>,
    registry: AccountRegistry,
}

/// Read-only view used by the running server.
pub struct Accounts {
    path: PathBuf,
    loaded: RwLock<Loaded>,
}

impl Accounts {
    pub fn load(data_dir: &Path) -> Result<Self, String> {
        let path = data_dir.join(ACCOUNTS_FILE);
        let stamp = stamp(&path)?;
        let registry = read_registry(&path)?;
        Ok(Self {
            path,
            loaded: RwLock::new(Loaded { stamp, registry }),
        })
    }

    /// Re-reads the file if it changed since the last load. A file that fails
    /// to parse keeps the previous registry (and is logged) rather than locking
    /// every user out because of an operator's hand edit.
    fn refresh(&self) {
        let current = match stamp(&self.path) {
            Ok(current) => current,
            Err(msg) => {
                tracing::error!(error = %msg, "accounts file");
                return;
            }
        };
        {
            let loaded = self.loaded.read().unwrap_or_else(PoisonError::into_inner);
            if loaded.stamp == current {
                return;
            }
        }
        match read_registry(&self.path) {
            Ok(registry) => {
                let mut loaded = self.loaded.write().unwrap_or_else(PoisonError::into_inner);
                *loaded = Loaded {
                    stamp: current,
                    registry,
                };
            }
            Err(msg) => tracing::warn!(error = %msg, "keeping previous accounts"),
        }
    }

    pub fn user_for_host_key(&self, host_key: &str) -> Option<String> {
        self.refresh();
        let loaded = self.loaded.read().unwrap_or_else(PoisonError::into_inner);
        loaded
            .registry
            .user_for_host_key(host_key)
            .map(str::to_string)
    }

    pub fn has_user(&self, username: &str) -> bool {
        self.refresh();
        let loaded = self.loaded.read().unwrap_or_else(PoisonError::into_inner);
        loaded.registry.has_user(username)
    }

    /// Verifies credentials and returns the user's host key. Unknown users
    /// are rejected. Blocking: PBKDF2 is deliberately slow, so call this off
    /// the async runtime.
    pub fn login_blocking(&self, username: &str, password: &str) -> SyncResult<String> {
        self.refresh();
        let mut rng = OsRng::open().map_err(SyncError::Internal)?;
        let plan = {
            let loaded = self.loaded.read().unwrap_or_else(PoisonError::into_inner);
            loaded.registry.plan_login(username, password)?
        };
        execute_login_plan(plan, password, &mut rng, PBKDF2_SHA256_ITERATIONS)
    }
}

/// Exclusive lock for administrator edits, so two concurrent `user` commands
/// cannot lose each other's changes. Released on drop; a lock left behind by
/// a crashed command is reported with the path to remove.
struct EditLock {
    path: PathBuf,
}

impl EditLock {
    fn acquire(accounts_path: &Path) -> Result<Self, String> {
        let path = accounts_path.with_extension("json.lock");
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => Ok(Self { path }),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Err(format!(
                "{} exists: another `mata-server user` command is running, or one \
                 crashed (remove the file if so)",
                path.display()
            )),
            Err(err) => Err(format!("create {}: {err}", path.display())),
        }
    }
}

impl Drop for EditLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Applies one administrator edit under the lock and persists the result.
pub fn edit<T>(
    data_dir: &Path,
    change: impl FnOnce(&mut AccountRegistry, &mut OsRng) -> SyncResult<T>,
) -> Result<T, String> {
    fs::create_dir_all(data_dir).map_err(|err| format!("create {}: {err}", data_dir.display()))?;
    let path = data_dir.join(ACCOUNTS_FILE);
    let _lock = EditLock::acquire(&path)?;
    let mut registry = read_registry(&path)?;
    let mut rng = OsRng::open()?;
    let out = change(&mut registry, &mut rng).map_err(|err| err.to_string())?;
    let accounts: Vec<Account> = registry.accounts().cloned().collect();
    persist(&path, &accounts)?;
    Ok(out)
}

pub fn list(data_dir: &Path) -> Result<Vec<String>, String> {
    let registry = read_registry(&data_dir.join(ACCOUNTS_FILE))?;
    Ok(registry.accounts().map(|a| a.username.clone()).collect())
}

/// Atomic replace (write temp file, then rename) so a crash never leaves a
/// truncated account file; owner-only permissions since it holds host keys.
fn persist(path: &Path, accounts: &[Account]) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(accounts).map_err(|err| err.to_string())?;
    let tmp = path.with_extension("json.tmp");
    {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp)
            .map_err(|err| format!("write {}: {err}", tmp.display()))?;
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|err| format!("write {}: {err}", tmp.display()))?;
    }
    fs::rename(&tmp, path).map_err(|err| format!("rename {}: {err}", tmp.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mata-accounts-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    // PBKDF2 at production strength takes ~0.5 s per hash; these tests pay it
    // a handful of times to exercise the real login path end to end.
    #[test]
    fn server_sees_admin_edits_without_restart() -> Result<(), String> {
        let dir = temp_dir("reload");
        let accounts = Accounts::load(&dir)?;
        assert!(accounts.login_blocking("alice", "pw").is_err());

        edit(&dir, |reg, rng| {
            reg.add_user("alice", "pw", rng, PBKDF2_SHA256_ITERATIONS)
        })?;
        let key = accounts
            .login_blocking("alice", "pw")
            .map_err(|e| e.to_string())?;
        assert_eq!(accounts.user_for_host_key(&key).as_deref(), Some("alice"));

        edit(&dir, |reg, _| reg.remove_user("alice"))?;
        assert_eq!(accounts.user_for_host_key(&key), None);
        assert!(!accounts.has_user("alice"));
        assert_eq!(list(&dir)?, Vec::<String>::new());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join(ACCOUNTS_FILE))
                .map_err(|e| e.to_string())?
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn concurrent_edit_is_refused_while_locked() -> Result<(), String> {
        let dir = temp_dir("lock");
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let _held = EditLock::acquire(&dir.join(ACCOUNTS_FILE))?;
        let err = edit(&dir, |reg, rng| reg.add_user("bob", "pw", rng, 1))
            .err()
            .unwrap_or_default();
        assert!(err.contains("another `mata-server user` command"), "{err}");
        drop(_held);
        edit(&dir, |reg, rng| reg.add_user("bob", "pw", rng, 1))?;
        assert_eq!(list(&dir)?, vec!["bob".to_string()]);
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
