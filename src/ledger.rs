//! The local payment log. This file is the only durable record that money
//! left the wallet, so it is written before the send and again after it.
//!
//! Settlement rule: a preimage means paid, full stop. A kind-9735 receipt is
//! decoration that arrives later or never — two `paid_unreceipted` rows on the
//! production server prove receipts can go missing on a payment that landed.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub const DAY_SECONDS: i64 = 24 * 60 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PayState {
    /// A payable claim we intend to pay, no invoice minted yet.
    Due,
    /// An invoice exists and may already have been handed to the wallet.
    /// Anything in this state is "possibly spent" and must never be retried
    /// blind.
    Paying,
    /// Preimage in hand. This is settlement.
    Paid,
    /// Paid, and the zap receipt showed up. Decoration only.
    ReceiptSeen,
    /// Nothing was sent. Safe to retry.
    Failed,
    /// A guardrail said no. Shown in the UI with the reason, never retried
    /// silently.
    Blocked,
}

impl PayState {
    /// States that hold a reward slot and count against the daily cap. A
    /// blocked or failed attempt spent nothing and must not consume budget.
    pub fn spent(self) -> bool {
        matches!(
            self,
            PayState::Paying | PayState::Paid | PayState::ReceiptSeen
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            PayState::Due => "due",
            PayState::Paying => "paying",
            PayState::Paid => "paid",
            PayState::ReceiptSeen => "receipt seen",
            PayState::Failed => "failed",
            PayState::Blocked => "blocked",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub claim_event_id: String,
    /// `39999:<claimant>:<d>` — the claim's addressable coordinate. Kind-39999
    /// is replaceable, so the event id alone would let a replaced claim open a
    /// second reward; the `d` tag keeps two items by one claimant distinct.
    pub claim_address: String,
    pub bounty_id: String,
    pub claimant_pubkey: String,
    pub amount_sats: u64,
    pub state: PayState,
    #[serde(default)]
    pub bolt11: Option<String>,
    #[serde(default)]
    pub preimage: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub claimant_rank: Option<u64>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct LedgerFile {
    #[serde(default)]
    records: Vec<Record>,
}

#[derive(Debug, Clone)]
pub struct Ledger {
    path: PathBuf,
    by_address: HashMap<String, Record>,
}

impl Ledger {
    pub fn load(dir: &std::path::Path) -> Self {
        let path = dir.join("payments.json");
        let file: LedgerFile = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        let by_address = file
            .records
            .into_iter()
            .map(|r| (r.claim_address.clone(), r))
            .collect();
        Self { path, by_address }
    }

    pub fn get(&self, claim_address: &str) -> Option<&Record> {
        self.by_address.get(claim_address)
    }

    /// Newest first, for the payments view.
    pub fn records(&self) -> Vec<Record> {
        let mut all: Vec<Record> = self.by_address.values().cloned().collect();
        all.sort_by_key(|r| std::cmp::Reverse(r.updated_at));
        all
    }

    pub fn upsert(&mut self, record: Record) -> std::io::Result<()> {
        self.by_address.insert(record.claim_address.clone(), record);
        self.flush()
    }

    pub fn set_state(
        &mut self,
        claim_address: &str,
        state: PayState,
        now: i64,
        mutate: impl FnOnce(&mut Record),
    ) -> std::io::Result<()> {
        if let Some(record) = self.by_address.get_mut(claim_address) {
            record.state = state;
            record.updated_at = now;
            mutate(record);
        }
        self.flush()
    }

    /// Check the limits and take the budget in one step.
    ///
    /// Splitting these lets two claims racing each other both read spent=0 and
    /// both pass a cap that fits one. Minting the invoice takes tens of seconds
    /// of network round trips, so the window is wide open in practice. The
    /// reservation is written as `Paying`, which `spent()` already counts, so
    /// the next caller sees the budget gone the moment this returns.
    ///
    /// Reserving before the invoice exists means a failed mint has to release
    /// the budget — the caller downgrades the row to `Failed`.
    pub fn reserve(
        &mut self,
        record: Record,
        per_payment_limit: u64,
        daily_limit: u64,
        now: i64,
    ) -> Result<(), LimitVerdict> {
        let verdict = check_limits(
            self,
            record.amount_sats,
            per_payment_limit,
            daily_limit,
            now,
        );
        if verdict != LimitVerdict::Ok {
            return Err(verdict);
        }
        let mut reserved = record;
        reserved.state = PayState::Paying;
        reserved.updated_at = now;
        let _ = self.upsert(reserved);
        Ok(())
    }

    /// Forget every refused claim.
    ///
    /// `Blocked` is final so a refusal does not re-run on every refresh, but
    /// the thing that caused it — no rank author, a limit set too low — is
    /// usually a setting the user then fixes. Clearing on that edit is what
    /// stops "blocked" from meaning "blocked forever". Nothing spent is
    /// touched.
    pub fn clear_blocked(&mut self) -> std::io::Result<()> {
        self.by_address.retain(|_, r| r.state != PayState::Blocked);
        self.flush()
    }

    pub fn spent_since(&self, since: i64) -> u64 {
        self.by_address
            .values()
            .filter(|r| r.state.spent() && r.created_at >= since)
            .map(|r| r.amount_sats)
            .sum()
    }

    /// Write, fsync, rename, fsync the directory.
    ///
    /// A plain write-then-rename still lets the kernel hold the bytes in cache.
    /// Lose power there and the `Paying` row that was supposed to stop a retry
    /// is simply gone, so the claim gets paid a second time on restart. The
    /// sync is what makes the row a promise rather than a hope.
    fn flush(&self) -> std::io::Result<()> {
        use std::io::Write;

        let parent = self.path.parent();
        if let Some(dir) = parent {
            std::fs::create_dir_all(dir)?;
        }
        let file = LedgerFile {
            records: self.records(),
        };
        let json = serde_json::to_string_pretty(&file)?;

        let tmp = self.path.with_extension("json.tmp");
        {
            let mut handle = std::fs::File::create(&tmp)?;
            restrict_to_owner(&handle)?;
            handle.write_all(json.as_bytes())?;
            handle.sync_all()?;
        }
        std::fs::rename(&tmp, &self.path)?;
        // The rename itself is metadata and needs its own sync.
        if let Some(dir) = parent
            && let Ok(handle) = std::fs::File::open(dir)
        {
            let _ = handle.sync_all();
        }
        Ok(())
    }
}

/// Every preimage the app has ever received lives in this file. Other users on
/// the machine have no business reading it.
#[cfg(unix)]
fn restrict_to_owner(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
}

// ponytail: Windows and friends keep the default ACL.
#[cfg(not(unix))]
fn restrict_to_owner(_file: &std::fs::File) -> std::io::Result<()> {
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LimitVerdict {
    Ok,
    OverPerPayment { limit: u64 },
    OverDaily { limit: u64, spent: u64 },
}

impl LimitVerdict {
    pub fn reason(&self) -> Option<String> {
        match self {
            LimitVerdict::Ok => None,
            LimitVerdict::OverPerPayment { limit } => {
                Some(format!("over the per-payment limit of {limit} sats"))
            }
            LimitVerdict::OverDaily { limit, spent } => Some(format!(
                "over the daily limit: {spent} of {limit} sats already spent"
            )),
        }
    }
}

/// Both limits are checked against this app's own ledger. The server's cap is
/// separate and does not cover a desktop payer.
pub fn check_limits(
    ledger: &Ledger,
    amount_sats: u64,
    per_payment_limit: u64,
    daily_limit: u64,
    now: i64,
) -> LimitVerdict {
    if amount_sats > per_payment_limit {
        return LimitVerdict::OverPerPayment {
            limit: per_payment_limit,
        };
    }
    let spent = ledger.spent_since(now - DAY_SECONDS);
    if spent + amount_sats > daily_limit {
        return LimitVerdict::OverDaily {
            limit: daily_limit,
            spent,
        };
    }
    LimitVerdict::Ok
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ledger_with(records: Vec<Record>) -> Ledger {
        Ledger {
            path: std::env::temp_dir()
                .join("magic-carpet-desktop-tests")
                .join(format!("ledger-{}.json", std::process::id())),
            by_address: records
                .into_iter()
                .map(|r| (r.claim_address.clone(), r))
                .collect(),
        }
    }

    fn record(address: &str, sats: u64, state: PayState, created_at: i64) -> Record {
        Record {
            claim_event_id: format!("event-{address}"),
            claim_address: address.to_string(),
            bounty_id: "b1".into(),
            claimant_pubkey: "cc".into(),
            amount_sats: sats,
            state,
            bolt11: None,
            preimage: None,
            reason: None,
            claimant_rank: None,
            created_at,
            updated_at: created_at,
        }
    }

    #[test]
    fn per_payment_limit_rejects_before_the_daily_check() {
        let ledger = ledger_with(vec![]);
        assert_eq!(
            check_limits(&ledger, 5_000, 1_000, 100_000, 1_000_000),
            LimitVerdict::OverPerPayment { limit: 1_000 }
        );
    }

    #[test]
    fn daily_limit_counts_only_spent_states_inside_the_window() {
        let now = 1_000_000;
        let ledger = ledger_with(vec![
            record("a", 400, PayState::Paid, now - 100),
            // Paying is "possibly spent" and must count.
            record("b", 400, PayState::Paying, now - 200),
            // Failed and blocked spent nothing.
            record("c", 900, PayState::Failed, now - 300),
            record("d", 900, PayState::Blocked, now - 300),
            // Outside the rolling 24h window.
            record("e", 900, PayState::Paid, now - DAY_SECONDS - 1),
        ]);
        assert_eq!(ledger.spent_since(now - DAY_SECONDS), 800);
        assert_eq!(
            check_limits(&ledger, 100, 1_000, 1_000, now),
            LimitVerdict::Ok
        );
        assert_eq!(
            check_limits(&ledger, 300, 1_000, 1_000, now),
            LimitVerdict::OverDaily {
                limit: 1_000,
                spent: 800
            }
        );
    }

    #[test]
    fn a_reservation_takes_the_budget_before_the_next_claim_looks() {
        // Two claims arriving together used to both read spent=0 and both pass
        // a cap that fits one, because the check and the write were separated
        // by the LNURL round trip.
        let now = 1_000_000;
        let mut ledger = ledger_with(vec![]);

        assert_eq!(
            ledger.reserve(record("a", 600, PayState::Due, now), 1_000, 1_000, now),
            Ok(())
        );
        assert_eq!(
            ledger.reserve(record("b", 600, PayState::Due, now), 1_000, 1_000, now),
            Err(LimitVerdict::OverDaily {
                limit: 1_000,
                spent: 600
            }),
            "the second claim must see the first one's budget already gone"
        );

        assert_eq!(ledger.get("a").unwrap().state, PayState::Paying);
        assert!(
            ledger.get("b").is_none(),
            "a refused claim reserves nothing"
        );

        // Releasing the first reservation frees the budget again.
        let _ = ledger.set_state("a", PayState::Failed, now, |_| {});
        assert_eq!(
            ledger.reserve(record("b", 600, PayState::Due, now), 1_000, 1_000, now),
            Ok(())
        );
    }

    #[test]
    fn receipt_is_decoration_not_settlement() {
        // The whole point of the state machine: paid stands on its own.
        assert!(PayState::Paid.spent());
        assert!(PayState::ReceiptSeen.spent());
        assert!(!PayState::Failed.spent());
    }
}
