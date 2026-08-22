//! Non-secret settings, stored as plain JSON in the platform config dir.
//! Anything in here is safe to read, print, and put in a bug report. Secrets
//! live in `secrets.rs`.

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub const INSTANCE_RELAY: &str = "wss://magic-carpet.brainstorm.world/relay";
pub const API_BASE: &str = "https://magic-carpet.brainstorm.world";

/// Strike and other providers only publish a kind-9735 receipt to relays they
/// already know. A zap request that tags only our own relay gets paid and never
/// receipted — this exact bug cost a rehearsal on 2026-08-07. Keep the public
/// relays in the list.
pub const DEFAULT_ZAP_RELAYS: [&str; 4] = [
    INSTANCE_RELAY,
    "wss://relay.damus.io",
    "wss://nos.lol",
    "wss://relay.primal.net",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Relay the watcher subscribes to for claims and rank scores.
    pub relay_url: String,
    /// Base URL of the Magic Carpet instance REST API.
    pub api_base: String,
    /// Relays tagged in the kind-9734 zap request, so receipts can find us.
    pub zap_relays: Vec<String>,
    /// Hex pubkey whose kind-30382 score events this app trusts for rank.
    pub rank_author: String,
    /// Used when a bounty carries no `auto_pay_min_rank`.
    pub min_rank_default: u64,
    pub per_payment_limit_sats: u64,
    pub daily_limit_sats: u64,
    /// Global kill switch. False halts every payment immediately.
    pub auto_pay_enabled: bool,
    /// Auto-pay is on per bounty unless paused here. Issuing a bounty is
    /// already the intent to pay claims on it, so an id absent from this set
    /// pays; unchecking a bounty in the UI records the exception.
    pub auto_pay_paused_bounties: BTreeSet<String>,
    /// The user's own npub. Public, so it belongs here and not in the keychain.
    pub npub: Option<String>,
    /// Lightning address of the connected wallet, for display and kind-0.
    pub lightning_address: Option<String>,
    /// Account name for a wallet this app created. The matching password is in
    /// the keychain; this half is here so the UI can show it after onboarding.
    pub wallet_username: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            relay_url: INSTANCE_RELAY.to_string(),
            api_base: API_BASE.to_string(),
            zap_relays: DEFAULT_ZAP_RELAYS.iter().map(|s| s.to_string()).collect(),
            rank_author: String::new(),
            min_rank_default: 2,
            per_payment_limit_sats: 1_000,
            daily_limit_sats: 5_000,
            // The app exists to pay unattended, so it starts armed. A fresh
            // install is still gated by the rank-author requirement and the
            // spending caps, and the kill switch halts everything at once.
            auto_pay_enabled: true,
            auto_pay_paused_bounties: BTreeSet::new(),
            npub: None,
            lightning_address: None,
            wallet_username: None,
        }
    }
}

impl Config {
    pub fn auto_pay_on(&self, bounty_id: &str) -> bool {
        self.auto_pay_enabled && !self.auto_pay_paused_bounties.contains(bounty_id)
    }

    pub fn toggle_bounty(&mut self, bounty_id: &str, on: bool) {
        if on {
            self.auto_pay_paused_bounties.remove(bounty_id);
        } else {
            self.auto_pay_paused_bounties.insert(bounty_id.to_string());
        }
    }

    /// The zap request must always carry the instance relay; without it the
    /// bridge has nowhere to import the receipt from.
    pub fn effective_zap_relays(&self) -> Vec<String> {
        let mut relays = self.zap_relays.clone();
        if !relays.iter().any(|r| r == &self.relay_url) {
            relays.insert(0, self.relay_url.clone());
        }
        relays
    }

    pub fn load() -> Self {
        let path = config_path();
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = config_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)?;
        // Write-then-rename: a crash mid-write must not leave a truncated file
        // that resets every limit back to the default on next launch.
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, &path)
    }
}

pub fn data_dir() -> PathBuf {
    directories::ProjectDirs::from("world", "MagicCarpet", "magic-carpet-desktop")
        .map(|d| d.data_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".magic-carpet"))
}

pub fn config_path() -> PathBuf {
    directories::ProjectDirs::from("world", "MagicCarpet", "magic-carpet-desktop")
        .map(|d| d.config_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".magic-carpet"))
        .join("config.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_relay_is_always_tagged_in_zap_requests() {
        let cfg = Config {
            zap_relays: vec!["wss://relay.damus.io".into()],
            ..Config::default()
        };
        let relays = cfg.effective_zap_relays();
        assert!(relays.contains(&INSTANCE_RELAY.to_string()));
        assert_eq!(relays.len(), 2);
    }

    #[test]
    fn auto_pay_defaults_on_and_pausing_is_the_exception() {
        let mut cfg = Config::default();
        assert!(cfg.auto_pay_on("b1"), "a fresh install is armed");
        cfg.toggle_bounty("b1", false);
        assert!(!cfg.auto_pay_on("b1"), "pausing a bounty sticks");
        assert!(cfg.auto_pay_on("b2"), "other bounties stay armed");
        cfg.toggle_bounty("b1", true);
        assert!(cfg.auto_pay_on("b1"), "unpausing restores payment");
        cfg.auto_pay_enabled = false;
        assert!(!cfg.auto_pay_on("b2"), "the kill switch still halts everything");
    }
}
