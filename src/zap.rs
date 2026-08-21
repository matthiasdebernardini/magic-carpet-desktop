//! NIP-57 zap flow, hand-rolled. rust-nostr removed its bundled zapper on
//! purpose, and the tag layout here has to match what the Magic Carpet server
//! validates, not a generic zapper's idea of one.
//!
//! Reference: magic-carpet-v2/src/lib/zap-node.js `buildZapRequest` (:97-123)
//! and `mintZapInvoice` (:125-168).

use std::net::IpAddr;
use std::str::FromStr;

use lightning_invoice::Bolt11Invoice;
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
    /// The claimant controls the server that mints this invoice. If the amount
    /// does not match what the limits were checked against, the invoice is an
    /// attempt to spend more than was authorized.
    #[error("{0}")]
    AmountMismatch(String),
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

/// The client every LNURL call must go through. Redirects are not followed:
/// a 302 is how an audited https host hands the request to somewhere that was
/// never checked.
///
/// ponytail: no lud06/LNURL-bech32 input, https only.
pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .unwrap_or_default()
}

/// Refuse to fetch anything that is not a public https endpoint.
///
/// The lightning address comes from a claimant's profile and the callback URL
/// comes from that claimant's own server, so both are attacker-chosen. Without
/// this the app is a request forwarder into whatever the user's machine can
/// reach. Ported from `checkReceivingTarget` / `checkCallbackUrl` in
/// magic-carpet-v2/src/lib/zap-node.js:80-95.
pub async fn guard_url(raw: &str) -> Result<reqwest::Url, ZapError> {
    let url =
        reqwest::Url::parse(raw).map_err(|e| ZapError::Lnurl(format!("not a usable url: {e}")))?;
    if url.scheme() != "https" {
        return Err(ZapError::Lnurl(format!(
            "{} is not https, so the zap request would travel in the clear",
            url.scheme()
        )));
    }
    let host = url
        .host_str()
        .ok_or_else(|| ZapError::Lnurl("url has no host".into()))?
        .to_string();

    // A literal IP skips DNS entirely, so it is the cheapest way to aim this
    // at localhost. Reject the form outright rather than only its contents.
    if IpAddr::from_str(host.trim_matches(['[', ']'])).is_ok() {
        return Err(ZapError::Lnurl(
            "a bare IP address is not an acceptable lightning address host".into(),
        ));
    }

    let port = url.port_or_known_default().unwrap_or(443);
    let resolved = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|e| ZapError::Lnurl(format!("{host} does not resolve: {e}")))?;
    let mut any = false;
    for address in resolved {
        any = true;
        if !is_public(&address.ip()) {
            return Err(ZapError::Lnurl(format!(
                "{host} resolves to {}, which is not a public address",
                address.ip()
            )));
        }
    }
    if !any {
        return Err(ZapError::Lnurl(format!("{host} resolves to nothing")));
    }
    Ok(url)
}

/// True only for addresses that can be reached from the open internet.
/// `is_global` is still unstable, so the ranges are spelled out.
pub fn is_public(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
                // 100.64.0.0/10 carrier-grade NAT, and 0.0.0.0/8.
                || (v4.octets()[0] == 100 && (64..128).contains(&v4.octets()[1]))
                || v4.octets()[0] == 0)
        }
        IpAddr::V6(v6) => {
            let segments = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // fc00::/7 unique local, fe80::/10 link local.
                || (segments[0] & 0xfe00) == 0xfc00
                || (segments[0] & 0xffc0) == 0xfe80
                // ::ffff:0:0/96 IPv4-mapped, which would smuggle 127.0.0.1 in.
                || v6.to_ipv4_mapped().is_some())
        }
    }
}

/// Resolve a lightning address, then ask its callback for a zap invoice.
/// Two HTTP calls, per LUD-06/LUD-16 and NIP-57.
pub async fn fetch_zap_invoice(
    http: &reqwest::Client,
    lud16: &str,
    amount_sats: u64,
    zap_request: &Event,
) -> Result<String, ZapError> {
    let url = guard_url(&lnurlp_url(lud16)?).await?;
    let response = http
        .get(url.clone())
        .send()
        .await
        .map_err(|e| ZapError::Lnurl(e.to_string()))?;
    if response.status().is_redirection() {
        return Err(ZapError::Lnurl(format!(
            "{url} redirected ({}), and redirects are not followed",
            response.status()
        )));
    }
    let data: LnurlPayData = response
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

    let callback = with_zap_params(
        guard_url(&data.callback).await?,
        amount_msats,
        &zap_request.as_json(),
    );

    let response = http
        .get(callback)
        .send()
        .await
        .map_err(|e| ZapError::Lnurl(e.to_string()))?;
    if response.status().is_redirection() {
        return Err(ZapError::Lnurl(format!(
            "the LNURL callback redirected ({}), and redirects are not followed",
            response.status()
        )));
    }
    let invoice: InvoiceResponse = response
        .json()
        .await
        .map_err(|e| ZapError::Lnurl(format!("malformed invoice response: {e}")))?;

    let bolt11 = invoice.pr.ok_or_else(|| {
        ZapError::Lnurl(
            invoice
                .reason
                .unwrap_or_else(|| "LNURL callback returned no invoice".to_string()),
        )
    })?;

    verify_invoice_amount(&bolt11, amount_sats)?;
    Ok(bolt11)
}

/// The last gate before the wallet. Everything upstream — the rank check, the
/// per-payment limit, the daily cap — was decided against `amount_sats`, and
/// the invoice comes from a server the claimant runs. An invoice for any other
/// amount is not the payment that was authorized.
///
/// Server precedent: `verifyBolt11AmountSats` in
/// magic-carpet-v2/src/lib/zap-node.js:29-43.
pub fn verify_invoice_amount(bolt11: &str, amount_sats: u64) -> Result<(), ZapError> {
    let parsed = Bolt11Invoice::from_str(bolt11)
        .map_err(|e| ZapError::AmountMismatch(format!("invoice does not parse: {e}")))?;
    let expected_msats = amount_sats * 1000;
    match parsed.amount_milli_satoshis() {
        Some(actual) if actual == expected_msats => Ok(()),
        // An amountless invoice lets the wallet choose, which is the same
        // problem as a wrong amount.
        None => Err(ZapError::AmountMismatch(
            "invoice carries no amount, so the wallet would decide how much to send".into(),
        )),
        Some(actual) => Err(ZapError::AmountMismatch(format!(
            "invoice is for {actual} msats, but {expected_msats} msats was authorized"
        ))),
    }
}

/// Set `amount` and `nostr`, replacing any the callback already carried.
/// Appending instead would leave two `amount` values and let the server pick
/// whichever it liked, which is the amount check's whole problem again.
fn with_zap_params(mut url: reqwest::Url, amount_msats: u64, zap_request: &str) -> reqwest::Url {
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| k != "amount" && k != "nostr")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    {
        let mut pairs = url.query_pairs_mut();
        pairs.clear();
        for (k, v) in &kept {
            pairs.append_pair(k, v);
        }
        pairs.append_pair("amount", &amount_msats.to_string());
        pairs.append_pair("nostr", zap_request);
    }
    url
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

    /// Mint a real signed invoice. Hand-copied BOLT11 strings are one typo
    /// away from testing the parser instead of the amount check.
    fn signed_invoice(amount_msats: Option<u64>) -> String {
        use bitcoin::hashes::{Hash, sha256};
        use bitcoin::secp256k1::{Message, Secp256k1, SecretKey};
        use lightning_invoice::{Currency, InvoiceBuilder};

        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0x11; 32]).unwrap();
        let builder = InvoiceBuilder::new(Currency::Bitcoin)
            .description("bounty".into())
            .payment_hash(sha256::Hash::from_slice(&[0x22; 32]).unwrap())
            .payment_secret(lightning_invoice::PaymentSecret([0x33; 32]))
            .current_timestamp()
            .min_final_cltv_expiry_delta(144);
        // ast-grep-ignore: match-option-verbose
        let builder = match amount_msats {
            Some(msats) => builder.amount_milli_satoshis(msats),
            None => builder,
        };
        builder
            .build_signed(|hash: &Message| secp.sign_ecdsa_recoverable(hash, &key))
            .unwrap()
            .to_string()
    }

    #[test]
    fn an_invoice_for_the_wrong_amount_is_refused() {
        // The claimant runs the server that mints this, so the amount the app
        // checked its limits against is the only amount it may pay.
        assert!(verify_invoice_amount(&signed_invoice(Some(100_000)), 100).is_ok());

        let err = verify_invoice_amount(&signed_invoice(Some(500_000_000)), 100).unwrap_err();
        assert!(
            matches!(err, ZapError::AmountMismatch(_)),
            "a 500,000 sat invoice must not pass a 100 sat authorization: {err}"
        );

        // Off by one sat is still off.
        assert!(verify_invoice_amount(&signed_invoice(Some(100_000)), 101).is_err());
        // An amountless invoice lets the wallet pick, which is the same hole.
        assert!(verify_invoice_amount(&signed_invoice(None), 100).is_err());
        assert!(verify_invoice_amount("not an invoice", 100).is_err());
    }

    #[test]
    fn callback_parameters_are_set_not_appended() {
        // A callback that already carries `amount` must end up with exactly
        // one, or the server picks which of the two to honour.
        let url = reqwest::Url::parse("https://example.com/cb?amount=999&id=abc").unwrap();
        let out = with_zap_params(url, 100_000, "{\"kind\":9734}");
        let amounts: Vec<String> = out
            .query_pairs()
            .filter(|(k, _)| k == "amount")
            .map(|(_, v)| v.into_owned())
            .collect();
        assert_eq!(amounts, vec!["100000".to_string()]);
        assert!(out.query_pairs().any(|(k, v)| k == "id" && v == "abc"));
        assert_eq!(out.query_pairs().filter(|(k, _)| k == "nostr").count(), 1);
    }

    #[tokio::test]
    async fn lnurl_targets_that_are_not_public_https_are_refused() {
        assert!(
            guard_url("http://example.com/x").await.is_err(),
            "plain http"
        );
        assert!(
            guard_url("https://127.0.0.1/x").await.is_err(),
            "loopback literal"
        );
        assert!(
            guard_url("https://192.168.1.5/x").await.is_err(),
            "private literal"
        );
        assert!(guard_url("https://[::1]/x").await.is_err(), "ipv6 loopback");
        assert!(guard_url("file:///etc/passwd").await.is_err(), "not https");

        use std::net::{Ipv4Addr, Ipv6Addr};
        assert!(!is_public(&IpAddr::V4(Ipv4Addr::new(169, 254, 1, 1))));
        assert!(!is_public(&IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(!is_public(&IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
        assert!(!is_public(&IpAddr::V6(Ipv6Addr::new(
            0xfd00, 0, 0, 0, 0, 0, 0, 1
        ))));
        assert!(is_public(&IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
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
