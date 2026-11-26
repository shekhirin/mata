//! Sync accounts: salted PBKDF2 password hashes and persistent host keys.

use std::collections::BTreeMap;

use mata_core::Rng;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::error::{SyncError, SyncResult};

/// PBKDF2-HMAC-SHA256 iterations for new password hashes (OWASP 2023
/// recommendation, also the `pbkdf2` crate's `RECOMMENDED_ROUNDS`).
pub const PBKDF2_SHA256_ITERATIONS: u32 = 600_000;

const SALT_BYTES: usize = 16;
const DIGEST_BYTES: usize = 32;
const HOST_KEY_BYTES: usize = 32;

/// RFC 5321 caps an e-mail address (the usual Anki username) at 254 bytes.
pub const USERNAME_BYTES_MAX: usize = 254;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn random_bytes<const N: usize>(rng: &mut dyn Rng) -> [u8; N] {
    let mut out = [0u8; N];
    for chunk in out.chunks_mut(8) {
        let word = rng.next_u64().to_le_bytes();
        chunk.copy_from_slice(&word[..chunk.len()]);
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasswordHash {
    pub iterations: u32,
    pub salt_hex: String,
    pub digest_hex: String,
}

impl PasswordHash {
    pub fn new(password: &str, rng: &mut dyn Rng, iterations: u32) -> Self {
        let salt: [u8; SALT_BYTES] = random_bytes(rng);
        Self {
            iterations,
            salt_hex: hex(&salt),
            digest_hex: hex(&derive(password, &salt, iterations)),
        }
    }

    pub fn verify(&self, password: &str) -> bool {
        let Some(salt) = unhex(&self.salt_hex) else {
            return false;
        };
        let candidate = hex(&derive(password, &salt, self.iterations));
        constant_time_eq(candidate.as_bytes(), self.digest_hex.as_bytes())
    }
}

fn derive(password: &str, salt: &[u8], iterations: u32) -> [u8; DIGEST_BYTES] {
    let mut out = [0u8; DIGEST_BYTES];
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, iterations, &mut out);
    out
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub username: String,
    pub password: PasswordHash,
    /// Persistent host key returned by every successful `hostKey` call.
    pub host_key: String,
}

/// Whether `hostKey` may create an account for an unknown username.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationPolicy {
    /// First successful `hostKey` for a username creates the account.
    Open,
    /// Only pre-existing accounts may log in.
    Closed,
}

/// Normalizes a username: ASCII-lowercased (Anki usernames are e-mail
/// addresses, case-insensitive in practice) and restricted to characters that
/// are safe as a directory name on every supported filesystem.
pub fn normalize_username(raw: &str) -> SyncResult<String> {
    let name = raw.trim().to_ascii_lowercase();
    if name.is_empty() {
        return Err(SyncError::BadRequest(
            "username cannot be empty".to_string(),
        ));
    }
    if name.len() > USERNAME_BYTES_MAX {
        return Err(SyncError::BadRequest(format!(
            "username exceeds {USERNAME_BYTES_MAX} bytes"
        )));
    }
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@' | '+');
    if name.starts_with('.') || !name.chars().all(allowed) {
        return Err(SyncError::BadRequest(format!(
            "invalid username {raw:?}: use letters, digits and . _ - @ +, not starting with '.'"
        )));
    }
    Ok(name)
}

/// What a credential check needs, cloned out so the expensive hash runs
/// without holding any lock on the registry.
#[derive(Debug, Clone)]
pub enum LoginPlan {
    Verify { username: String, account: Account },
    Register { username: String },
    Reject,
}

#[derive(Debug, Clone)]
pub struct AccountRegistry {
    accounts: BTreeMap<String, Account>,
    by_host_key: BTreeMap<String, String>,
}

impl Default for AccountRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl AccountRegistry {
    pub fn new() -> Self {
        Self {
            accounts: BTreeMap::new(),
            by_host_key: BTreeMap::new(),
        }
    }

    pub fn from_accounts(accounts: Vec<Account>) -> Self {
        let mut registry = Self::new();
        for account in accounts {
            registry.insert(account);
        }
        registry
    }

    pub fn accounts(&self) -> impl Iterator<Item = &Account> {
        self.accounts.values()
    }

    fn insert(&mut self, account: Account) {
        self.by_host_key
            .insert(account.host_key.clone(), account.username.clone());
        self.accounts.insert(account.username.clone(), account);
    }

    pub fn account(&self, username: &str) -> Option<&Account> {
        self.accounts.get(username)
    }

    pub fn has_user(&self, username: &str) -> bool {
        self.accounts.contains_key(username)
    }

    pub fn user_for_host_key(&self, host_key: &str) -> Option<&str> {
        self.by_host_key.get(host_key).map(String::as_str)
    }

    /// Decides how to check a login (cheap; safe to call under a lock).
    pub fn plan_login(
        &self,
        raw_username: &str,
        password: &str,
        policy: RegistrationPolicy,
    ) -> SyncResult<LoginPlan> {
        if password.is_empty() {
            return Err(SyncError::BadRequest(
                "password cannot be empty".to_string(),
            ));
        }
        let username = normalize_username(raw_username)?;
        Ok(match (self.accounts.get(&username), policy) {
            (Some(account), _) => LoginPlan::Verify {
                username,
                account: account.clone(),
            },
            (None, RegistrationPolicy::Open) => LoginPlan::Register { username },
            (None, RegistrationPolicy::Closed) => LoginPlan::Reject,
        })
    }

    /// Registers a new account (if the name is still free) and returns its key.
    pub fn register(
        &mut self,
        username: &str,
        password: PasswordHash,
        rng: &mut dyn Rng,
    ) -> SyncResult<String> {
        if self.accounts.contains_key(username) {
            // Callers re-check under their write lock; reaching this means a
            // concurrent registration won the name.
            return Err(SyncError::Forbidden);
        }
        let key: [u8; HOST_KEY_BYTES] = random_bytes(rng);
        let host_key = hex(&key);
        self.insert(Account {
            username: username.to_string(),
            password,
            host_key: host_key.clone(),
        });
        Ok(host_key)
    }
}

/// Executes a [`LoginPlan`] (CPU-heavy; run off async executors). Returns the
/// host key for existing accounts, or the password hash to register.
pub fn execute_login_plan(
    plan: LoginPlan,
    password: &str,
    rng: &mut dyn Rng,
    iterations: u32,
) -> SyncResult<LoginVerdict> {
    match plan {
        LoginPlan::Verify { account, .. } => {
            if account.password.verify(password) {
                Ok(LoginVerdict::Existing {
                    host_key: account.host_key,
                })
            } else {
                Err(SyncError::Forbidden)
            }
        }
        LoginPlan::Register { username } => Ok(LoginVerdict::Register {
            username,
            password: PasswordHash::new(password, rng, iterations),
        }),
        LoginPlan::Reject => {
            // Burn the same work as a real verification so timing does not
            // reveal whether the account exists.
            let salt: [u8; SALT_BYTES] = random_bytes(rng);
            let _ = derive(password, &salt, iterations);
            Err(SyncError::Forbidden)
        }
    }
}

#[derive(Debug, Clone)]
pub enum LoginVerdict {
    Existing {
        host_key: String,
    },
    Register {
        username: String,
        password: PasswordHash,
    },
}

/// Single-threaded convenience used by the simulator and tests.
pub fn login(
    registry: &mut AccountRegistry,
    username: &str,
    password: &str,
    policy: RegistrationPolicy,
    rng: &mut dyn Rng,
    iterations: u32,
) -> SyncResult<String> {
    let plan = registry.plan_login(username, password, policy)?;
    match execute_login_plan(plan, password, rng, iterations)? {
        LoginVerdict::Existing { host_key } => Ok(host_key),
        LoginVerdict::Register { username, password } => {
            registry.register(&username, password, rng)
        }
    }
}

#[cfg(test)]
mod tests {
    use mata_core::DeterministicRng;

    use super::*;

    // Few iterations keep unit tests fast; production uses PBKDF2_SHA256_ITERATIONS.
    const TEST_ITERATIONS: u32 = 2;

    #[test]
    fn open_registration_then_verify() -> SyncResult<()> {
        let mut rng = DeterministicRng::from_seed(1);
        let mut reg = AccountRegistry::new();
        let open = RegistrationPolicy::Open;
        let key = login(
            &mut reg,
            "Alice@Example.com",
            "pw",
            open,
            &mut rng,
            TEST_ITERATIONS,
        )?;
        assert_eq!(reg.user_for_host_key(&key), Some("alice@example.com"));
        assert_eq!(
            login(
                &mut reg,
                "alice@example.com",
                "pw",
                open,
                &mut rng,
                TEST_ITERATIONS
            )?,
            key
        );
        assert!(matches!(
            login(
                &mut reg,
                "alice@example.com",
                "nope",
                open,
                &mut rng,
                TEST_ITERATIONS
            ),
            Err(SyncError::Forbidden)
        ));
        Ok(())
    }

    #[test]
    fn closed_registration_and_bad_names() {
        let mut rng = DeterministicRng::from_seed(2);
        let mut reg = AccountRegistry::new();
        let closed = RegistrationPolicy::Closed;
        assert!(matches!(
            login(&mut reg, "bob", "pw", closed, &mut rng, TEST_ITERATIONS),
            Err(SyncError::Forbidden)
        ));
        for bad in ["", "../x", ".hidden", "a/b"] {
            assert!(normalize_username(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn registry_roundtrips_through_json() -> SyncResult<()> {
        let mut rng = DeterministicRng::from_seed(3);
        let mut reg = AccountRegistry::new();
        let key = login(
            &mut reg,
            "carol",
            "pw",
            RegistrationPolicy::Open,
            &mut rng,
            TEST_ITERATIONS,
        )?;
        let accounts: Vec<Account> = reg.accounts().cloned().collect();
        let json = serde_json::to_string(&accounts)?;
        let back = AccountRegistry::from_accounts(serde_json::from_str(&json)?);
        assert_eq!(back.user_for_host_key(&key), Some("carol"));
        Ok(())
    }
}
