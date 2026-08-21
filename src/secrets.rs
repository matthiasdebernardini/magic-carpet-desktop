//! Secret storage. The nsec and the NWC URI are bearer credentials: they live
//! in the OS keychain and nowhere else.
//!
//! Every secret leaves this module wrapped in [`Secret`], which has a `Debug`
//! impl that prints a placeholder. That is the whole point — a stray
//! `{:?}` anywhere in the app, or a secret embedded in an error chain, cannot
//! leak the value into a log line.

use keyring::Entry;

const SERVICE: &str = "magic-carpet-desktop";
const NSEC_KEY: &str = "nostr-nsec";
const NWC_KEY: &str = "nwc-uri";
const WALLET_LOGIN_KEY: &str = "coinos-login";

#[derive(thiserror::Error, Debug)]
pub enum SecretError {
    #[error("OS keychain unavailable: {0}")]
    Keyring(String),
}

/// A string that refuses to print itself.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn empty() -> Self {
        Self(String::new())
    }

    /// The only way out. Call sites should pass the result straight to a
    /// parser or a network client, never to a formatter.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

impl std::fmt::Display for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Surfaces a missing or locked OS credential store at startup instead of at
/// the first save, when the user has already typed their nsec.
pub fn store_available() -> Result<(), SecretError> {
    Entry::store_status()
        .as_ref()
        .copied()
        .map_err(|e| SecretError::Keyring(e.to_string()))
}

fn entry(key: &str) -> Result<Entry, SecretError> {
    Entry::new(SERVICE, key).map_err(|e| SecretError::Keyring(e.to_string()))
}

fn store(key: &str, value: &Secret) -> Result<(), SecretError> {
    entry(key)?
        .set_password(value.expose())
        .map_err(|e| SecretError::Keyring(e.to_string()))
}

fn load(key: &str) -> Result<Option<Secret>, SecretError> {
    match entry(key)?.get_password() {
        Ok(value) => Ok(Some(Secret::new(value))),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(SecretError::Keyring(e.to_string())),
    }
}

pub fn store_nsec(nsec: &Secret) -> Result<(), SecretError> {
    store(NSEC_KEY, nsec)
}

pub fn load_nsec() -> Result<Option<Secret>, SecretError> {
    load(NSEC_KEY)
}

pub fn store_nwc_uri(uri: &Secret) -> Result<(), SecretError> {
    store(NWC_KEY, uri)
}

pub fn load_nwc_uri() -> Result<Option<Secret>, SecretError> {
    load(NWC_KEY)
}

/// The password for a wallet this app created. Without it the account is
/// unreachable from anywhere else the moment the NWC entry is lost, which
/// would strand whatever balance is on it.
pub fn store_wallet_login(username: &str, password: &Secret) -> Result<(), SecretError> {
    store(
        WALLET_LOGIN_KEY,
        &Secret::new(format!("{username}:{}", password.expose())),
    )
}

/// Drop a saved wallet login. Used when the signup it was saved for is known
/// to have failed, so the entry describes an account that does not exist.
pub fn forget_wallet_login() -> Result<(), SecretError> {
    // ast-grep-ignore: match-result-verbose
    match entry(WALLET_LOGIN_KEY)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(SecretError::Keyring(e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_never_prints_its_value() {
        let s = Secret::new("nsec1verysecretvalue");
        assert_eq!(format!("{s:?}"), "Secret(<redacted>)");
        assert_eq!(format!("{s}"), "<redacted>");
        // Nested in a struct, the derived Debug still goes through ours.
        #[derive(Debug)]
        #[allow(dead_code)]
        struct Holder {
            key: Secret,
        }
        let printed = format!("{:?}", Holder { key: s });
        assert!(!printed.contains("verysecret"), "leaked: {printed}");
    }
}
