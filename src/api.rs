//! Read-only client for the Magic Carpet instance REST API, plus the two
//! payment-coordination endpoints that do not exist on the server yet.
//!
//! Field names mirror the server's SQLite columns exactly (see
//! magic-carpet-v2/src/db/bounties.js and src/api/bounties.js). The API is the
//! cross-check on paid state; the relay is the live signal.

use serde::{Deserialize, Serialize};

use crate::relay::CLAIM_KIND;

#[derive(thiserror::Error, Debug)]
pub enum ApiError {
    #[error("http error: {0}")]
    Http(String),
    #[error("api returned {0}")]
    Status(u16),
    #[error("could not read api response: {0}")]
    Decode(String),
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Bounty {
    pub id: String,
    pub issuer_pubkey: String,
    pub list_coordinate: String,
    pub amount_sats: u64,
    #[serde(default)]
    pub criteria: String,
    /// The server runs its own auto-payer. If it is on for the same bounty,
    /// both payers can race the same claim.
    #[serde(default)]
    pub auto_pay: Option<serde_json::Value>,
    #[serde(default)]
    pub auto_pay_min_rank: Option<u64>,
    #[serde(default)]
    pub status: String,
    #[serde(rename = "derivedStatus", default)]
    pub derived_status: Option<String>,
}

impl Bounty {
    pub fn min_rank(&self, fallback: u64) -> u64 {
        self.auto_pay_min_rank.unwrap_or(fallback)
    }

    pub fn is_open(&self) -> bool {
        self.derived_status.as_deref().unwrap_or(&self.status) == "open"
    }

    /// SQLite writes booleans as 0/1 and the API passes them straight through.
    pub fn server_auto_pay(&self) -> bool {
        match &self.auto_pay {
            Some(serde_json::Value::Bool(b)) => *b,
            Some(serde_json::Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
            _ => false,
        }
    }
}

/// The claim event as the relay stores it. Kept as raw JSON fields so a tag
/// layout change on the server side shows up as data, not a parse failure.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RawEvent {
    pub id: String,
    pub pubkey: String,
    #[serde(default)]
    pub kind: Option<u16>,
    #[serde(default)]
    pub tags: Vec<Vec<String>>,
    /// What the claimant submitted. Worth showing next to the payment state.
    #[serde(default)]
    pub content: String,
}

/// 64 lowercase hex characters — the only shape a Nostr pubkey has on the wire.
fn is_pubkey_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl RawEvent {
    /// The same stable identity `relay::claim_address` reads off a live event,
    /// rebuilt from the API's copy of the claim: the addressable coordinate
    /// `39999:<claimant>:<d>`. Same rules: a kind-39999 with exactly one
    /// non-empty `d` tag, or it is not a claim.
    fn claim_address(&self) -> Option<String> {
        if self.kind != Some(CLAIM_KIND) {
            return None;
        }
        // The pubkey goes into the address verbatim, and the address is what
        // the ledger keys a payment on. Uppercase would file one claimant
        // under two records — the second getting fresh budget — and a stray
        // `:` would fork the address itself. `relay::claim_address` reads a
        // parsed `PublicKey`, so only this JSON path needs the check.
        if !is_pubkey_hex(&self.pubkey) {
            return None;
        }
        let items: Vec<&str> = self
            .tags
            .iter()
            .filter(|t| t.first().map(String::as_str) == Some("d"))
            .filter_map(|t| t.get(1).map(String::as_str))
            .collect();
        match items.as_slice() {
            [item] if !item.is_empty() => {
                Some(format!("{CLAIM_KIND}:{}:{item}", self.pubkey))
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AutoPaymentRow {
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Claim {
    pub event: RawEvent,
    #[serde(rename = "zapReceipt", default)]
    pub zap_receipt: Option<serde_json::Value>,
    #[serde(rename = "autoPayment", default)]
    pub auto_payment: Option<AutoPaymentRow>,
    #[serde(rename = "claimAddress", default)]
    pub claim_address: Option<String>,
    #[serde(rename = "paymentStatus", default)]
    pub payment_status: Option<String>,
    #[serde(rename = "paymentAmountSats", default)]
    pub payment_amount_sats: Option<u64>,
}

impl Claim {
    /// True when the server already considers this claim settled or in flight.
    /// The desktop payer must never race the server watcher on the same claim.
    pub fn already_handled(&self) -> bool {
        if self.zap_receipt.is_some() {
            return true;
        }
        matches!(
            self.auto_payment.as_ref().and_then(|p| p.state.as_deref()),
            Some("attempting" | "paid" | "settled" | "paid_unreceipted")
        )
    }

    pub fn is_payable(&self) -> bool {
        self.payment_status.as_deref() == Some("payable")
    }

    /// The server's `claimAddress` when it sends one. The v0.1 server does not
    /// yet, and a payable claim silently skipped over a missing field is the
    /// exact failure this app exists to remove, so derive it from the event.
    pub fn effective_address(&self) -> Option<String> {
        self.claim_address
            .clone()
            .or_else(|| self.event.claim_address())
    }
}

#[derive(Debug, Clone, Deserialize)]
struct BountyListResponse {
    #[serde(default)]
    bounties: Vec<Bounty>,
}

#[derive(Debug, Clone, Deserialize)]
struct BountyDetailResponse {
    bounty: Bounty,
    #[serde(default)]
    claims: Vec<Claim>,
}

#[derive(Debug, Clone)]
pub struct BountyDetail {
    pub bounty: Bounty,
    pub claims: Vec<Claim>,
}

#[derive(Debug, Clone)]
pub struct Api {
    base: String,
    http: reqwest::Client,
}

impl Api {
    pub fn new(base: impl Into<String>) -> Self {
        Self {
            base: base.into().trim_end_matches('/').to_string(),
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(20))
                .build()
                .unwrap_or_default(),
        }
    }

    async fn get_json<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T, ApiError> {
        let url = format!("{}{path}", self.base);
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| ApiError::Http(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(ApiError::Status(resp.status().as_u16()));
        }
        resp.json::<T>()
            .await
            .map_err(|e| ApiError::Decode(e.to_string()))
    }

    /// Every bounty this issuer owns, open or not. This endpoint needs no
    /// session, so v0.1 skips the kind-22242 login flow entirely.
    pub async fn bounties_by_issuer(&self, issuer_hex: &str) -> Result<Vec<Bounty>, ApiError> {
        let resp: BountyListResponse = self
            .get_json(&format!("/api/bounties?status=all&issuer={issuer_hex}"))
            .await?;
        Ok(resp.bounties)
    }

    pub async fn bounty(&self, id: &str) -> Result<BountyDetail, ApiError> {
        let resp: BountyDetailResponse = self.get_json(&format!("/api/bounties/{id}")).await?;
        Ok(BountyDetail {
            bounty: resp.bounty,
            claims: resp.claims,
        })
    }

    /// Announce intent before spending, so the server watcher can stand down.
    ///
    /// The endpoint is a P0 server prerequisite that has not shipped. A 404 is
    /// the expected answer today and must not stop the payment: the happy path
    /// works without it, because `acceptedZapPubkeysForBounty` already accepts
    /// issuer-signed receipts.
    pub async fn payment_intent(&self, bounty_id: &str, claim_event_id: &str, amount_sats: u64) {
        self.post_optional(
            &format!("/api/bounties/{bounty_id}/payment-intent"),
            serde_json::json!({
                "claimEventId": claim_event_id,
                "amountSats": amount_sats,
                "payer": "desktop",
            }),
        )
        .await;
    }

    /// Report the outcome so a receipt that never lands still leaves a record.
    /// Same 404 tolerance as `payment_intent`.
    pub async fn payment_result(
        &self,
        bounty_id: &str,
        claim_event_id: &str,
        state: &str,
        preimage: Option<&str>,
        reason: Option<&str>,
    ) {
        self.post_optional(
            &format!("/api/bounties/{bounty_id}/payment-result"),
            serde_json::json!({
                "claimEventId": claim_event_id,
                "state": state,
                "preimage": preimage,
                "reason": reason,
                "payer": "desktop",
            }),
        )
        .await;
    }

    async fn post_optional(&self, path: &str, body: serde_json::Value) {
        let url = format!("{}{path}", self.base);
        let _ = self.http.post(&url).json(&body).send().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claim_in_flight_on_the_server_is_not_ours_to_pay() {
        let raw = r#"{
            "event": {"id":"a","pubkey":"b","kind":39999,"created_at":1,"tags":[["z","30003:aa:bb"]],"content":""},
            "zapReceipt": null,
            "autoPayment": {"state":"attempting","reason":null,"amount_sats":100},
            "claimAddress": "39999:b:30003:aa:bb",
            "paymentStatus": "attempting"
        }"#;
        let claim: Claim = serde_json::from_str(raw).unwrap();
        assert!(claim.already_handled());
        assert!(!claim.is_payable());
    }

    #[test]
    fn untouched_payable_claim_is_ours() {
        let raw = r#"{
            "event": {"id":"a","pubkey":"b","kind":39999,"created_at":1,"tags":[],"content":""},
            "paymentStatus": "payable",
            "paymentAmountSats": 100
        }"#;
        let claim: Claim = serde_json::from_str(raw).unwrap();
        assert!(!claim.already_handled());
        assert!(claim.is_payable());
    }

    #[test]
    fn bounty_min_rank_falls_back_when_the_server_omits_it() {
        let b: Bounty = serde_json::from_str(
            r#"{"id":"x","issuer_pubkey":"aa","list_coordinate":"30003:aa:bb","amount_sats":100}"#,
        )
        .unwrap();
        assert_eq!(b.min_rank(2), 2);
        assert!(!b.server_auto_pay());
    }

    /// A pubkey has one shape on the wire, and the fixtures use it: the
    /// derivation now refuses anything else, so a placeholder would make these
    /// tests pass for the wrong reason.
    const CLAIMANT: &str = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef";

    #[test]
    fn a_payable_claim_without_a_server_address_derives_the_stable_identity() {
        let raw = format!(
            r#"{{
            "event": {{"id":"a","pubkey":"{CLAIMANT}","kind":39999,"tags":[["d","x"],["z","39998:aa:list"]],"content":""}},
            "paymentStatus": "payable",
            "paymentAmountSats": 10
        }}"#
        );
        let claim: Claim = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            claim.effective_address().as_deref(),
            Some(format!("39999:{CLAIMANT}:x").as_str())
        );

        // The address is a ledger key. The same key shouted back in uppercase
        // would file one claimant under two records, and the second would draw
        // fresh budget, so it is not a pubkey.
        let shouty = raw.replace(CLAIMANT, &CLAIMANT.to_uppercase());
        let claim: Claim = serde_json::from_str(&shouty).unwrap();
        assert_eq!(claim.effective_address(), None);
    }

    #[test]
    fn the_servers_claim_address_wins_when_present() {
        let raw = format!(
            r#"{{
            "event": {{"id":"a","pubkey":"{CLAIMANT}","kind":39999,"tags":[["d","x"],["z","39998:aa:list"]],"content":""}},
            "claimAddress": "server-said-this",
            "paymentStatus": "payable"
        }}"#
        );
        let claim: Claim = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            claim.effective_address().as_deref(),
            Some("server-said-this")
        );
    }

    #[test]
    fn a_claim_with_two_d_tags_derives_no_address() {
        let raw = format!(
            r#"{{
            "event": {{"id":"a","pubkey":"{CLAIMANT}","kind":39999,"tags":[["d","one"],["d","two"]],"content":""}},
            "paymentStatus": "payable"
        }}"#
        );
        let claim: Claim = serde_json::from_str(&raw).unwrap();
        assert_eq!(claim.effective_address(), None);
    }
}
