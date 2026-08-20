//! NIP-57 zap flow, hand-rolled. rust-nostr removed its bundled zapper on
//! purpose, and the tag layout here has to match what the Magic Carpet server
//! validates, not a generic zapper's idea of one.
//!
//! Reference: magic-carpet-v2/src/lib/zap-node.js `buildZapRequest` (:97-123)
//! and `mintZapInvoice` (:125-168).

use nostr_sdk::prelude::*;
use serde::Deserialize;

#[derive(thiserror::Error, Debug)]
pub enum ZapError {
    #[error("{0}")]
    Invalid(String),
    #[error("lightning address lookup failed: {0}")]
    Lnurl(String),
    #[error("could not sign the zap request: {0}")]
    Sign(String),
}

/// Builds the kind-9734 the server expects. Tag order matches zap-node.js so a
/// diff against the server implementation stays readable.
///
/// The `relays` tag is load-bearing: a wallet provider only publishes the
/// kind-9735 receipt to relays named here, and it will not publish to a relay
/// it has never heard of. Dropping the public relays from this list is what
/// produced the receipt-less rehearsal on 2026-08-07.
pub fn build_zap_request(
    keys: &Keys,
    recipient_pubkey_hex: &str,
    amount_sats: u64,
    claim_event_id: &str,
    list_coordinate: Option<&str>,
    relays: &[String],
) -> Result<Event, ZapError> {
    if !is_hex64(recipient_pubkey_hex) {
        return Err(ZapError::Invalid(
            "recipient pubkey must be 64 hex characters".into(),
        ));
    }
    if !is_hex64(claim_event_id) {
        return Err(ZapError::Invalid(
            "claim event id must be 64 hex characters".into(),
        ));
    }
    if amount_sats == 0 {
        return Err(ZapError::Invalid("amount must be above zero".into()));
    }
    if relays.is_empty() {
        return Err(ZapError::Invalid(
            "a zap request with no relays tag can never be receipted".into(),
        ));
    }

    let mut tags: Vec<Tag> = vec![
        raw_tag(["p", recipient_pubkey_hex])?,
        raw_tag(["e", claim_event_id])?,
    ];
    if let Some(coordinate) = list_coordinate {
        tags.push(raw_tag(["a", coordinate])?);
    }
    tags.push(raw_tag(["amount", &(amount_sats * 1000).to_string()])?);

    let mut relay_tag: Vec<String> = vec!["relays".to_string()];
    relay_tag.extend(relays.iter().cloned());
    tags.push(Tag::parse(relay_tag).map_err(|e| ZapError::Invalid(e.to_string()))?);

    EventBuilder::new(Kind::ZapRequest, "")
        .tags(tags)
        .finalize(keys)
        .map_err(|e| ZapError::Sign(e.to_string()))
}

fn raw_tag<'a>(parts: impl IntoIterator<Item = &'a str>) -> Result<Tag, ZapError> {
    Tag::parse(parts.into_iter().map(str::to_string).collect::<Vec<_>>())
        .map_err(|e| ZapError::Invalid(e.to_string()))
}

fn is_hex64(value: &str) -> bool {
    value.len() == 64 && value.chars().all(|c| c.is_ascii_hexdigit())
}

/// `user@domain` -> `https://domain/.well-known/lnurlp/user`
pub fn lnurlp_url(lud16: &str) -> Result<String, ZapError> {
    let (user, domain) = lud16
        .split_once('@')
        .ok_or_else(|| ZapError::Invalid(format!("not a lightning address: {lud16}")))?;
    if user.is_empty() || domain.is_empty() || domain.contains('/') {
        return Err(ZapError::Invalid(format!(
            "not a lightning address: {lud16}"
        )));
    }
    Ok(format!("https://{domain}/.well-known/lnurlp/{user}"))
}

#[derive(Debug, Clone, Deserialize)]
pub struct LnurlPayData {
    pub callback: String,
    #[serde(rename = "allowsNostr", default)]
    pub allows_nostr: bool,
    #[serde(rename = "minSendable", default)]
    pub min_sendable: Option<u64>,
    #[serde(rename = "maxSendable", default)]
    pub max_sendable: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
struct InvoiceResponse {
    #[serde(default)]
    pr: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

/// Resolve a lightning address, then ask its callback for a zap invoice.
/// Two HTTP calls, per LUD-06/LUD-16 and NIP-57.
pub async fn fetch_zap_invoice(
    http: &reqwest::Client,
    lud16: &str,
    amount_sats: u64,
    zap_request: &Event,
) -> Result<String, ZapError> {
    let url = lnurlp_url(lud16)?;
    let data: LnurlPayData = http
        .get(&url)
        .send()
        .await
        .map_err(|e| ZapError::Lnurl(e.to_string()))?
        .json()
        .await
        .map_err(|e| ZapError::Lnurl(format!("malformed LNURL response from {url}: {e}")))?;

    if !data.allows_nostr {
        return Err(ZapError::Lnurl(format!(
            "{lud16} does not accept nostr zaps, so no receipt could ever be issued"
        )));
    }

    let amount_msats = amount_sats * 1000;
    if let Some(min) = data.min_sendable
        && amount_msats < min
    {
        return Err(ZapError::Lnurl(format!(
            "{amount_sats} sats is below the {} sat minimum for {lud16}",
            min.div_ceil(1000)
        )));
    }
    if let Some(max) = data.max_sendable
        && amount_msats > max
    {
        return Err(ZapError::Lnurl(format!(
            "{amount_sats} sats is above the {} sat maximum for {lud16}",
            max / 1000
        )));
    }

    let callback = reqwest::Url::parse_with_params(
        &data.callback,
        &[
            ("amount", amount_msats.to_string()),
            ("nostr", zap_request.as_json()),
        ],
    )
    .map_err(|e| ZapError::Lnurl(format!("bad callback url: {e}")))?;

    let invoice: InvoiceResponse = http
        .get(callback)
        .send()
        .await
        .map_err(|e| ZapError::Lnurl(e.to_string()))?
        .json()
        .await
        .map_err(|e| ZapError::Lnurl(format!("malformed invoice response: {e}")))?;

    invoice.pr.ok_or_else(|| {
        ZapError::Lnurl(
            invoice
                .reason
                .unwrap_or_else(|| "LNURL callback returned no invoice".to_string()),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag_values<'a>(event: &'a Event, name: &str) -> Option<Vec<&'a str>> {
        event
            .tags
            .iter()
            .map(|t| t.as_slice())
            .find(|t| t.first().map(String::as_str) == Some(name))
            .map(|t| t.iter().map(String::as_str).collect())
    }

    #[test]
    fn zap_request_matches_the_shape_the_server_validates() {
        let keys = Keys::generate();
        let recipient = "873c826000000000000000000000000000000000000000000000000000000000";
        let claim = "054f643c00000000000000000000000000000000000000000000000000000000";
        let relays = vec![
            "wss://magic-carpet.brainstorm.world/relay".to_string(),
            "wss://relay.damus.io".to_string(),
        ];
        let event = build_zap_request(&keys, recipient, 100, claim, Some("30003:aa:list"), &relays)
            .unwrap();

        assert_eq!(event.kind, Kind::ZapRequest);
        assert_eq!(event.kind.as_u16(), 9734);
        assert_eq!(event.content, "");
        assert_eq!(event.pubkey, keys.public_key());
        assert!(event.verify().is_ok(), "must be a valid signed event");

        assert_eq!(tag_values(&event, "p").unwrap(), vec!["p", recipient]);
        assert_eq!(tag_values(&event, "e").unwrap(), vec!["e", claim]);
        assert_eq!(tag_values(&event, "a").unwrap(), vec!["a", "30003:aa:list"]);
        // Amount is millisats, as a string.
        assert_eq!(
            tag_values(&event, "amount").unwrap(),
            vec!["amount", "100000"]
        );
        // One relays tag holding every url, not one tag per relay.
        assert_eq!(
            tag_values(&event, "relays").unwrap(),
            vec![
                "relays",
                "wss://magic-carpet.brainstorm.world/relay",
                "wss://relay.damus.io"
            ]
        );
    }

    #[test]
    fn a_zap_request_with_no_relays_is_refused() {
        let keys = Keys::generate();
        let recipient = "873c826000000000000000000000000000000000000000000000000000000000";
        let claim = "054f643c00000000000000000000000000000000000000000000000000000000";
        assert!(build_zap_request(&keys, recipient, 100, claim, None, &[]).is_err());
    }

    #[test]
    fn lightning_address_becomes_a_well_known_url() {
        assert_eq!(
            lnurlp_url("m_f_debern@strike.me").unwrap(),
            "https://strike.me/.well-known/lnurlp/m_f_debern"
        );
        assert!(lnurlp_url("not-an-address").is_err());
        assert!(lnurlp_url("@strike.me").is_err());
    }
}
