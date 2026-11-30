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

fn validate_password(password: &str) -> SyncResult<()> {
    if password.is_empty() {
        return Err(SyncError::BadRequest(
            "password cannot be empty".to_string(),
        ));
    }
    Ok(())
}

/// What a credential check needs, cloned out so the expensive hash runs
/// without holding any lock on the registry.
#[derive(Debug, Clone)]
pub enum LoginPlan {
    Verify {
        account: Account,
    },
    /// Unknown user: still burns a full hash so timing does not reveal
    /// whether the account exists.
    Reject,
}

/// Accounts are created only by an administrator ([`AccountRegistry::add_user`]);
/// `hostKey` never registers, so a reachable server cannot be used to create
/// accounts.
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
    ///
    /// A name or password no account could have is rejected like a wrong one (403
    /// after the same hash), as upstream does: `hostKey` answers only whether the
    /// credentials match, and a 400 would tell a client which half was malformed.
    pub fn plan_login(&self, raw_username: &str, password: &str) -> SyncResult<LoginPlan> {
        let account = validate_password(password)
            .and_then(|()| normalize_username(raw_username))
            .ok()
            .and_then(|username| self.accounts.get(&username));
        Ok(match account {
            Some(account) => LoginPlan::Verify {
                account: account.clone(),
            },
            None => LoginPlan::Reject,
        })
    }

    /// Creates an account and returns its normalized name. Fails if it exists.
    pub fn add_user(
        &mut self,
        raw_username: &str,
        password: &str,
        rng: &mut dyn Rng,
        iterations: u32,
    ) -> SyncResult<String> {
        validate_password(password)?;
        let username = normalize_username(raw_username)?;
        if self.accounts.contains_key(&username) {
            return Err(SyncError::BadRequest(format!(
                "user {username:?} already exists"
            )));
        }
        let password = PasswordHash::new(password, rng, iterations);
        let host_key = new_host_key(rng);
        self.insert(Account {
            username: username.clone(),
            password,
            host_key,
        });
        Ok(username)
    }

    /// Replaces the password and rotates the host key, so devices logged in
    /// with the old password must log in again.
    pub fn set_password(
        &mut self,
        raw_username: &str,
        password: &str,
        rng: &mut dyn Rng,
        iterations: u32,
    ) -> SyncResult<String> {
        validate_password(password)?;
        let username = normalize_username(raw_username)?;
        let Some(old) = self.accounts.get(&username) else {
            return Err(SyncError::BadRequest(format!("no such user {username:?}")));
        };
        let old_key = old.host_key.clone();
        self.by_host_key.remove(&old_key);
        self.insert(Account {
            username: username.clone(),
            password: PasswordHash::new(password, rng, iterations),
            host_key: new_host_key(rng),
        });
        Ok(username)
    }

    /// Deletes the account and invalidates its host key. The user's
    /// collection and media on disk are left for the operator to remove.
    pub fn remove_user(&mut self, raw_username: &str) -> SyncResult<String> {
        let username = normalize_username(raw_username)?;
        let Some(account) = self.accounts.remove(&username) else {
            return Err(SyncError::BadRequest(format!("no such user {username:?}")));
        };
        self.by_host_key.remove(&account.host_key);
        Ok(username)
    }
}

fn new_host_key(rng: &mut dyn Rng) -> String {
    let key: [u8; HOST_KEY_BYTES] = random_bytes(rng);
    hex(&key)
}

/// Executes a [`LoginPlan`] (CPU-heavy; run off async executors) and returns
/// the account's host key.
pub fn execute_login_plan(
    plan: LoginPlan,
    password: &str,
    rng: &mut dyn Rng,
    iterations: u32,
) -> SyncResult<String> {
    match plan {
        LoginPlan::Verify { account } => {
            if account.password.verify(password) {
                Ok(account.host_key)
            } else {
                Err(SyncError::Forbidden)
            }
        }
        LoginPlan::Reject => {
            let salt: [u8; SALT_BYTES] = random_bytes(rng);
            let _ = derive(password, &salt, iterations);
            Err(SyncError::Forbidden)
        }
    }
}

/// Single-threaded convenience used by the simulator and tests.
pub fn login(
    registry: &AccountRegistry,
    username: &str,
    password: &str,
    rng: &mut dyn Rng,
    iterations: u32,
) -> SyncResult<String> {
    let plan = registry.plan_login(username, password)?;
    execute_login_plan(plan, password, rng, iterations)
}

#[cfg(test)]
mod tests {
    use mata_core::DeterministicRng;

    use super::*;

    // Few iterations keep unit tests fast; production uses PBKDF2_SHA256_ITERATIONS.
    const TEST_ITERATIONS: u32 = 2;

    #[test]
    fn unknown_users_are_rejected() {
        let mut rng = DeterministicRng::from_seed(2);
        let reg = AccountRegistry::new();
        assert!(matches!(
            login(&reg, "bob", "pw", &mut rng, TEST_ITERATIONS),
            Err(SyncError::Forbidden)
        ));
        for bad in ["", "../x", ".hidden", "a/b"] {
            assert!(normalize_username(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn malformed_credentials_are_rejected_like_wrong_ones() -> SyncResult<()> {
        let mut rng = DeterministicRng::from_seed(3);
        let mut reg = AccountRegistry::new();
        reg.add_user("carol", "pw", &mut rng, TEST_ITERATIONS)?;
        for (user, pass) in [("", "pw"), ("../x", "pw"), (".hidden", "pw"), ("carol", "")] {
            assert!(
                matches!(
                    login(&reg, user, pass, &mut rng, TEST_ITERATIONS),
                    Err(SyncError::Forbidden)
                ),
                "{user:?} {pass:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn added_user_logs_in_with_stable_key() -> SyncResult<()> {
        let mut rng = DeterministicRng::from_seed(1);
        let mut reg = AccountRegistry::new();
        let name = reg.add_user("Alice@Example.com", "pw", &mut rng, TEST_ITERATIONS)?;
        assert_eq!(name, "alice@example.com");
        let key = login(&reg, "ALICE@example.com", "pw", &mut rng, TEST_ITERATIONS)?;
        assert_eq!(reg.user_for_host_key(&key), Some("alice@example.com"));
        assert_eq!(
            login(&reg, "alice@example.com", "pw", &mut rng, TEST_ITERATIONS)?,
            key
        );
        assert!(matches!(
            login(&reg, "alice@example.com", "nope", &mut rng, TEST_ITERATIONS),
            Err(SyncError::Forbidden)
        ));
        assert!(
            reg.add_user("alice@example.com", "x", &mut rng, TEST_ITERATIONS)
                .is_err()
        );
        assert!(reg.add_user("eve", "", &mut rng, TEST_ITERATIONS).is_err());
        Ok(())
    }

    #[test]
    fn set_password_rotates_host_key_and_remove_revokes_it() -> SyncResult<()> {
        let mut rng = DeterministicRng::from_seed(4);
        let mut reg = AccountRegistry::new();
        reg.add_user("dan", "old", &mut rng, TEST_ITERATIONS)?;
        let old_key = login(&reg, "dan", "old", &mut rng, TEST_ITERATIONS)?;
        reg.set_password("dan", "new", &mut rng, TEST_ITERATIONS)?;
        assert_eq!(reg.user_for_host_key(&old_key), None);
        assert!(login(&reg, "dan", "old", &mut rng, TEST_ITERATIONS).is_err());
        let new_key = login(&reg, "dan", "new", &mut rng, TEST_ITERATIONS)?;
        assert_ne!(new_key, old_key);
        reg.remove_user("dan")?;
        assert_eq!(reg.user_for_host_key(&new_key), None);
        assert!(login(&reg, "dan", "new", &mut rng, TEST_ITERATIONS).is_err());
        assert!(reg.remove_user("dan").is_err());
        Ok(())
    }

    #[test]
    fn registry_roundtrips_through_json() -> SyncResult<()> {
        let mut rng = DeterministicRng::from_seed(3);
        let mut reg = AccountRegistry::new();
        reg.add_user("carol", "pw", &mut rng, TEST_ITERATIONS)?;
        let key = login(&reg, "carol", "pw", &mut rng, TEST_ITERATIONS)?;
        let accounts: Vec<Account> = reg.accounts().cloned().collect();
        let json = serde_json::to_string(&accounts)?;
        let back = AccountRegistry::from_accounts(serde_json::from_str(&json)?);
        assert_eq!(back.user_for_host_key(&key), Some("carol"));
        Ok(())
    }
}
