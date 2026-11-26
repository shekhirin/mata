//! Persistent sync accounts (`<data-dir>/accounts.json`).

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{PoisonError, RwLock};

use mata_sync::auth::{
    Account, AccountRegistry, LoginVerdict, PBKDF2_SHA256_ITERATIONS, RegistrationPolicy,
    execute_login_plan,
};
use mata_sync::{SyncError, SyncResult};

use crate::platform::OsRng;

/// The registry is read on every request (host key lookup) and written only
/// when an account is created, so a read-mostly lock fits.
pub struct Accounts {
    path: PathBuf,
    policy: RegistrationPolicy,
    registry: RwLock<AccountRegistry>,
}

impl Accounts {
    pub fn load(path: PathBuf, policy: RegistrationPolicy) -> Result<Self, String> {
        let registry = match fs::read(&path) {
            Ok(bytes) => {
                let accounts: Vec<Account> = serde_json::from_slice(&bytes)
                    .map_err(|err| format!("parse {}: {err}", path.display()))?;
                AccountRegistry::from_accounts(accounts)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => AccountRegistry::new(),
            Err(err) => return Err(format!("read {}: {err}", path.display())),
        };
        Ok(Self {
            path,
            policy,
            registry: RwLock::new(registry),
        })
    }

    pub fn user_for_host_key(&self, host_key: &str) -> Option<String> {
        let registry = self.registry.read().unwrap_or_else(PoisonError::into_inner);
        registry.user_for_host_key(host_key).map(str::to_string)
    }

    pub fn has_user(&self, username: &str) -> bool {
        let registry = self.registry.read().unwrap_or_else(PoisonError::into_inner);
        registry.has_user(username)
    }

    /// Verifies (or registers) credentials and returns the user's host key.
    /// Blocking: PBKDF2 is deliberately slow, so call this off the async runtime.
    pub fn login_blocking(&self, username: &str, password: &str) -> SyncResult<String> {
        let mut rng = OsRng::open().map_err(SyncError::Internal)?;
        let plan = {
            let registry = self.registry.read().unwrap_or_else(PoisonError::into_inner);
            registry.plan_login(username, password, self.policy)?
        };
        match execute_login_plan(plan, password, &mut rng, PBKDF2_SHA256_ITERATIONS)? {
            LoginVerdict::Existing { host_key } => Ok(host_key),
            LoginVerdict::Register {
                username,
                password: hash,
            } => {
                let mut registry = self
                    .registry
                    .write()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some(winner) = registry.account(&username).cloned() {
                    // A concurrent login registered the name first; its
                    // password decides.
                    drop(registry);
                    return if winner.password.verify(password) {
                        Ok(winner.host_key)
                    } else {
                        Err(SyncError::Forbidden)
                    };
                }
                let key = registry.register(&username, hash, &mut rng)?;
                let accounts: Vec<Account> = registry.accounts().cloned().collect();
                self.persist(&accounts).map_err(SyncError::Internal)?;
                Ok(key)
            }
        }
    }

    /// Atomic replace (write temp file, then rename) so a crash never leaves a
    /// truncated account file; owner-only permissions since it holds host keys.
    fn persist(&self, accounts: &[Account]) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(accounts).map_err(|err| err.to_string())?;
        let tmp = self.path.with_extension("json.tmp");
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
        fs::rename(&tmp, &self.path).map_err(|err| format!("rename {}: {err}", tmp.display()))
    }
}
