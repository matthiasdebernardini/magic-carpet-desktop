//! Create a hosted Coinos wallet in two calls. Damus does the same thing, and
//! this follows the shape in coinos-server rather than a guess:
//!
//! - `POST /api/register` — routes/users.ts:173-193. The body must nest the
//!   credentials under a `user` key; a flat body is rejected. The response is
//!   flat and already carries the JWT, so no `/login` round trip is needed.
//!   That matters: `/login` runs a captcha check that a desktop app would fail.
//! - `GET /api/apps` — routes/users.ts:1097-1126. Registration already creates
//!   an NWC connection (lib/register.ts:79-92), so the URI is waiting there.
//!
//! ponytail: one provider, no account recovery, no balance top-up. Someone who
//! outgrows a custodial wallet pastes an Alby Hub URI instead.

use rand::Rng;
use serde::Deserialize;

use crate::secrets::Secret;

const BASE: &str = "https://coinos.io/api";
const USER_AGENT: &str = concat!("magic-carpet-desktop/", env!("CARGO_PKG_VERSION"));

#[derive(thiserror::Error, Debug)]
pub enum CoinosError {
    #[error("could not reach coinos.io: {0}")]
    Http(String),
    /// Coinos answers registration failures with plain text, not JSON, so the
    /// body is passed through as-is.
    #[error("coinos refused the signup: {0}")]
    Refused(String),
    #[error("coinos did not return a wallet connection")]
    NoWallet,
}

impl CoinosError {
    /// True only when coinos answered and said no.
    ///
    /// The caller saves the account password before registering, because a
    /// signup that succeeds and then fails to report back would otherwise
    /// strand an account nobody can reach. That trade only holds while the
    /// outcome is unknown — once the server has refused outright, the saved
    /// login describes nothing and should go.
    ///
    /// `NoWallet` is NOT a definite failure: registration succeeded and the
    /// account exists, we just could not read its wallet connection back.
    pub fn account_definitely_not_created(&self) -> bool {
        matches!(self, CoinosError::Refused(_))
    }
}

pub struct NewWallet {
    pub username: String,
    /// Bearer secret. Straight into the keychain, never onto disk or a log.
    pub nwc_uri: Secret,
    pub lightning_address: String,
}

#[derive(Deserialize)]
struct RegisterResponse {
    token: String,
}

#[derive(Deserialize)]
struct App {
    #[serde(default)]
    nwc: Option<String>,
}

/// Coinos requires 2-24 letters or digits and lowercases the name itself
/// (lib/register.ts:13,20-24). A random suffix keeps signup from colliding
/// with an existing account, which returns an error rather than a login.
pub fn suggest_username() -> String {
    let mut rng = rand::rng();
    let suffix: String = (0..8)
        .map(|_| {
            let alphabet = b"abcdefghijkmnpqrstuvwxyz23456789";
            alphabet[rng.random_range(0..alphabet.len())] as char
        })
        .collect();
    format!("carpet{suffix}")
}

pub fn generate_password() -> Secret {
    let mut rng = rand::rng();
    let alphabet = b"abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    Secret::new(
        (0..32)
            .map(|_| alphabet[rng.random_range(0..alphabet.len())] as char)
            .collect::<String>(),
    )
}

pub async fn create_wallet(username: &str, password: &Secret) -> Result<NewWallet, CoinosError> {
    let http = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| CoinosError::Http(e.to_string()))?;

    let resp = http
        .post(format!("{BASE}/register"))
        .json(&serde_json::json!({
            "user": { "username": username, "password": password.expose() }
        }))
        .send()
        .await
        .map_err(|e| CoinosError::Http(e.to_string()))?;

    if !resp.status().is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(CoinosError::Refused(body));
    }
    let registered: RegisterResponse = resp
        .json()
        .await
        .map_err(|e| CoinosError::Http(format!("unexpected signup response: {e}")))?;

    let apps: Vec<App> = http
        .get(format!("{BASE}/apps"))
        .bearer_auth(&registered.token)
        .send()
        .await
        .map_err(|e| CoinosError::Http(e.to_string()))?
        .json()
        .await
        .map_err(|e| CoinosError::Http(format!("unexpected wallet response: {e}")))?;

    let uri = apps
        .into_iter()
        .find_map(|app| app.nwc)
        .ok_or(CoinosError::NoWallet)?;

    // The server puts the real address in the URI's lud16 parameter. Read it
    // from there instead of assuming the host, and fall back only if absent.
    let lightning_address = lud16_from_nwc(&uri).unwrap_or_else(|| format!("{username}@coinos.io"));

    Ok(NewWallet {
        username: username.to_string(),
        nwc_uri: Secret::new(uri),
        lightning_address,
    })
}

fn lud16_from_nwc(uri: &str) -> Option<String> {
    let query = uri.split_once('?')?.1;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == "lud16").then(|| percent_decode(value))
    })
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) => {
                        out.push(byte);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lightning_address_comes_from_the_uri_not_a_guess() {
        let uri = "nostr+walletconnect://abc?relay=wss%3A%2F%2Frelay.coinos.io&secret=deadbeef&lud16=carpetab12cd%40coinos.io";
        assert_eq!(
            lud16_from_nwc(uri),
            Some("carpetab12cd@coinos.io".to_string())
        );
        assert_eq!(lud16_from_nwc("nostr+walletconnect://abc"), None);
    }

    #[test]
    fn only_an_outright_refusal_means_there_is_no_account() {
        // The saved login is only safe to delete when we know no account was
        // created. Getting this wrong in either direction either strands an
        // account or throws away the password to a real one.
        assert!(
            CoinosError::Refused("username taken".into()).account_definitely_not_created(),
            "coinos answered and said no, so nothing was created"
        );
        assert!(
            !CoinosError::Http("connection reset".into()).account_definitely_not_created(),
            "a dropped connection may still have created the account"
        );
        assert!(
            !CoinosError::NoWallet.account_definitely_not_created(),
            "registration succeeded; only the wallet lookup failed"
        );
    }

    #[test]
    fn suggested_username_passes_the_servers_own_rule() {
        // lib/register.ts:20-24 — letters and digits only, 2 to 24 characters.
        for _ in 0..50 {
            let name = suggest_username();
            assert!(name.len() >= 2 && name.len() <= 24, "bad length: {name}");
            assert!(
                name.chars().all(|c| c.is_ascii_alphanumeric()),
                "bad characters: {name}"
            );
            assert!(!name.contains("undefined"));
        }
    }
}
