//! Everything that talks to a Nostr relay: the claim watcher, the trustless
//! rank check, and the kind-0 edit.

use std::time::Duration;

use nostr_sdk::prelude::*;

/// Claims are kind-39999, tagged `["z", "<list_coordinate>"]`, authored by the
/// claimant. Confirmed against magic-carpet-v2/src/db/autoPay.js
/// `stableClaimAddress` (:318), which rejects anything with a different kind or
/// with a `z` tag count other than exactly one.
pub const CLAIM_KIND: u16 = 39999;
/// NIP-85 trusted assertion. The rank lives in a `["rank", "<number>"]` tag.
/// Confirmed against magic-carpet-v2/src/lib/trust-rank.js `fetchStrfryTaRank`.
pub const SCORE_KIND: u16 = 30382;
/// NIP-57 zap receipt. Decoration on a payment that already settled.
pub const RECEIPT_KIND: u16 = 9735;
/// How long the provider's whole feed may be silent before it is a dead feed.
/// Age of any single score means nothing — providers republish only changed
/// scores (Trusted Assertions § Replacement) — so freshness is judged at the
/// feed level only. ponytail: one fixed window, not per-bounty.
pub const MAX_FEED_SILENCE_SECONDS: u64 = 30 * 24 * 60 * 60;

#[derive(thiserror::Error, Debug)]
pub enum RelayError {
    #[error("relay url is not valid: {0}")]
    BadUrl(String),
    #[error("relay error: {0}")]
    Relay(String),
    #[error("profile error: {0}")]
    Profile(String),
}

/// The stable identity of a claim: its addressable coordinate,
/// `39999:<claimant>:<d>`. Kind-39999 is replaceable, so the event id alone is
/// not an identity — but the `d` tag names the claimed item, so one claimant
/// adding a second item to the same list is a second claim, not a replacement.
/// Keying on the list (`z`) instead would make every item after the first look
/// already paid.
pub fn claim_address(event: &Event) -> Option<String> {
    if event.kind.as_u16() != CLAIM_KIND {
        return None;
    }
    let items: Vec<&str> = event
        .tags
        .iter()
        .map(|t| t.as_slice())
        .filter(|t| t.first().map(String::as_str) == Some("d"))
        .filter_map(|t| t.get(1).map(String::as_str))
        .collect();
    // Exactly one, like any addressable event. Two `d` tags is not a claim.
    match items.as_slice() {
        [item] if !item.is_empty() => Some(format!(
            "{CLAIM_KIND}:{}:{item}",
            event.pubkey.to_hex()
        )),
        _ => None,
    }
}

pub fn claim_coordinate(event: &Event) -> Option<String> {
    event
        .tags
        .iter()
        .map(|t| t.as_slice())
        .find(|t| t.first().map(String::as_str) == Some("z"))
        .and_then(|t| t.get(1))
        .cloned()
}

pub async fn connect(urls: &[String]) -> Result<Client, RelayError> {
    let client = Client::default();
    for url in urls {
        client
            .add_relay(url.as_str())
            .await
            .map_err(|e| RelayError::BadUrl(format!("{url}: {e}")))?;
    }
    client.connect().await;
    Ok(client)
}

/// Live claims on the coordinates the user issues bounties against.
/// `since` keeps the initial burst small; the subscription then stays open, so
/// a new claim arrives as fast as the relay pushes it. No polling.
pub async fn subscribe_claims(
    client: &Client,
    coordinates: &[String],
    since: Timestamp,
) -> Result<(), RelayError> {
    if coordinates.is_empty() {
        return Ok(());
    }
    let filter = Filter::new()
        .kind(Kind::Custom(CLAIM_KIND))
        .custom_tags(SingleLetterTag::LOWERCASE_Z, coordinates.iter().cloned())
        .since(since);
    client
        .subscribe(filter)
        .await
        .map_err(|e| RelayError::Relay(e.to_string()))?;
    Ok(())
}

/// The web-of-trust gate, checked locally.
///
/// The server asserts a rank; this app does not take its word for it. The
/// kind-30382 score is a signed event, so the signature is verified here and
/// the rank is read out of the event itself. An unsigned or wrongly-authored
/// score yields `None`, which the caller treats as rank 0.
pub async fn fetch_rank(
    client: &Client,
    rank_author: &PublicKey,
    subject: &PublicKey,
) -> Option<u64> {
    // The subject lives in the `d` tag — that is what makes a kind-30382
    // replaceable per subject — and Brainstorm publishes no `p` tag at all, so
    // a `#p` filter alone matches nothing there. Other providers key on `p`
    // instead. Both filters go out in the one request and the relay returns
    // the union; `fetch_events` yields a set, so an event matching both
    // arrives once. Nothing here is trusted: every event is still verified
    // after the fetch.
    let by_identifier = Filter::new()
        .kind(Kind::Custom(SCORE_KIND))
        .author(*rank_author)
        .identifier(subject.to_hex())
        .limit(8);
    let by_pubkey = Filter::new()
        .kind(Kind::Custom(SCORE_KIND))
        .author(*rank_author)
        .pubkey(*subject)
        .limit(8);
    let events: Vec<Event> = client
        .fetch_events([by_identifier, by_pubkey])
        .timeout(Duration::from_secs(15))
        .await
        .ok()?
        .into_iter()
        .collect();
    rank_from_scores(&events, rank_author, subject)
}

/// What the provider's feed says about itself. `Silent` and `Unreadable` both
/// refuse a payment, but they are not the same fact and must not be reported
/// as if they were.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedHealth {
    /// The provider published inside the window.
    Alive,
    /// The relay answered, and the provider has published nothing for a month.
    Silent,
    /// The relay could not be asked. This says nothing about the provider.
    Unreadable,
}

/// Newest event from the provider, any subject. Providers republish only
/// changed scores, so one old score is not staleness — but a provider that has
/// published nothing at all for a month is a dead feed, and no score from it
/// should authorize a payment (Trusted Assertions § Replacement: freshness is
/// judged at the level of the whole set, never per event).
pub async fn provider_feed_health(client: &Client, rank_author: &PublicKey) -> FeedHealth {
    let filter = Filter::new()
        .kind(Kind::Custom(SCORE_KIND))
        .author(*rank_author)
        .limit(1);
    let Ok(events) = client
        .fetch_events(filter)
        .timeout(Duration::from_secs(15))
        .await
    else {
        // A timeout or a dropped socket is our failure, not the provider's.
        // Folding it into "published nothing in 30 days" would put our own
        // network trouble in the user's log as someone else's fault.
        return FeedHealth::Unreadable;
    };
    feed_health(
        events.into_iter().map(|e| e.created_at).max(),
        Timestamp::now(),
    )
}

/// Split out from the network call so the trust rules can be tested.
pub fn feed_health(newest: Option<Timestamp>, now: Timestamp) -> FeedHealth {
    match newest {
        Some(at) if now.as_secs().saturating_sub(at.as_secs()) <= MAX_FEED_SILENCE_SECONDS => {
            FeedHealth::Alive
        }
        // No events at all counts as silent: the relay answered and held
        // nothing from this provider.
        _ => FeedHealth::Silent,
    }
}

/// Pick the newest score, then read its rank.
///
/// Taking the highest rank across events is the same as never demoting anyone:
/// a relay only has to still hold yesterday's score for a revoked claimant to
/// keep getting paid. kind-30382 is replaceable and the server reads exactly
/// one newest event (magic-carpet-v2/src/lib/trust-rank.js:59), so newest wins
/// here too, with the event id as a deterministic tiebreak.
///
/// No age filter here: a TA is current until replaced or deleted, and reading
/// an old `created_at` as staleness is exactly what the spec forbids. Dead
/// feeds are handled by `provider_feed_health`.
pub fn rank_from_scores(
    events: &[Event],
    rank_author: &PublicKey,
    subject: &PublicKey,
) -> Option<u64> {
    events
        .iter()
        .filter(|event| rank_from_score_event(event, rank_author, subject).is_some())
        .max_by_key(|event| (event.created_at, event.id.to_hex()))
        .and_then(|event| rank_from_score_event(event, rank_author, subject))
}

/// Split out from the network call so the trust rules can be tested.
pub fn rank_from_score_event(
    event: &Event,
    rank_author: &PublicKey,
    subject: &PublicKey,
) -> Option<u64> {
    if event.kind.as_u16() != SCORE_KIND {
        return None;
    }
    // A relay can serve anything. Only a score the configured rank author
    // actually signed counts.
    if &event.pubkey != rank_author {
        return None;
    }
    if event.verify().is_err() {
        return None;
    }
    // The score must name this subject, otherwise a high rank for someone else
    // would authorize a payment.
    //
    // The `d` tag is the subject of a replaceable per-subject score, so when
    // the event has one it decides alone: an event with `d`=A and `p`=B is A's
    // score and must not also pay B. Accepting either tag let one signed event
    // authorize two people. Only a provider that publishes no `d` at all falls
    // back to `p`.
    let tag_values = |name: &str| -> Vec<&str> {
        event
            .tags
            .iter()
            .map(|t| t.as_slice())
            .filter(|t| t.first().map(String::as_str) == Some(name))
            .filter_map(|t| t.get(1).map(String::as_str))
            .collect()
    };
    let subject_hex = subject.to_hex();
    let subjects = tag_values("d");
    let names_subject = if subjects.is_empty() {
        tag_values("p").contains(&subject_hex.as_str())
    } else {
        // Exactly one, like any addressable event. Two `d` tags name no single
        // subject, so the event authorizes nobody.
        matches!(subjects.as_slice(), [only] if *only == subject_hex)
    };
    if !names_subject {
        return None;
    }
    event
        .tags
        .iter()
        .map(|t| t.as_slice())
        .find(|t| t.first().map(String::as_str) == Some("rank"))
        .and_then(|t| t.get(1))
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n >= 0.0)
        .map(|n| n as u64)
}

/// The claimant's lightning address, read from their kind-0.
pub async fn fetch_lud16(client: &Client, pubkey: &PublicKey) -> Option<String> {
    let metadata = fetch_metadata(client, pubkey).await.ok()??;
    metadata
        .get("lud16")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// `Ok(None)` means the relays answered and this pubkey has no kind-0.
/// `Err` means we never got an answer — which is NOT the same thing, and the
/// caller must not treat it as "no profile".
async fn fetch_metadata(
    client: &Client,
    pubkey: &PublicKey,
) -> Result<Option<serde_json::Value>, RelayError> {
    let filter = Filter::new().kind(Kind::Metadata).author(*pubkey).limit(1);
    let events = client
        .fetch_events(filter)
        .timeout(Duration::from_secs(15))
        .await
        .map_err(|e| RelayError::Profile(e.to_string()))?;
    let Some(newest) = events.into_iter().max_by_key(|e| e.created_at) else {
        return Ok(None);
    };
    Ok(serde_json::from_str(&newest.content).ok())
}

/// Write `lud16` into the user's kind-0 without touching anything else.
///
/// The same nsec may also live in a browser extension, so this app is not the
/// only writer of this profile. Fetch, merge, re-sign — never build a fresh
/// kind-0 from nothing, or a name and picture set elsewhere disappear.
///
/// `relays` should include the public relays, not only the instance: a profile
/// that lives on one private relay is a profile a wallet provider cannot read,
/// and reading it is the whole point of putting lud16 there.
pub async fn publish_lud16(
    client: &Client,
    keys: &Keys,
    lud16: &str,
    relays: &[String],
) -> Result<(), RelayError> {
    // A timed-out fetch used to look exactly like "this user has no profile",
    // and the merge then published a kind-0 holding nothing but lud16 — wiping
    // the name, picture, and about on every relay that accepted it. Only a
    // confirmed-empty answer may start from a blank profile.
    let existing = fetch_metadata(client, &keys.public_key())
        .await
        .map_err(|e| {
            RelayError::Profile(format!(
                "could not read your current profile ({e}), so it was left alone"
            ))
        })?;
    let mut profile = match existing {
        Some(serde_json::Value::Object(map)) => map,
        Some(_) => {
            return Err(RelayError::Profile(
                "your current profile is not a JSON object, so it was left alone".into(),
            ));
        }
        None => serde_json::Map::new(),
    };
    profile.insert(
        "lud16".to_string(),
        serde_json::Value::String(lud16.to_string()),
    );
    let content = serde_json::Value::Object(profile).to_string();

    let event = EventBuilder::new(Kind::Metadata, content)
        .finalize(keys)
        .map_err(|e| RelayError::Profile(e.to_string()))?;

    // A relay the pool has never heard of cannot be a send target, so add and
    // connect first. A relay that refuses us is not a reason to abandon the
    // others.
    for url in relays {
        if client.add_relay(url.as_str()).await.is_ok() {
            let _ = client.connect_relay(url.as_str()).await;
        }
    }
    client
        .send_event(&event)
        .await
        .map_err(|e| RelayError::Profile(e.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score_event(keys: &Keys, subject: &PublicKey, rank: &str) -> Event {
        score_event_at(keys, subject, rank, Timestamp::now())
    }

    fn score_event_at(keys: &Keys, subject: &PublicKey, rank: &str, at: Timestamp) -> Event {
        // The shape Brainstorm actually publishes: the subject is the `d` tag
        // and nothing else names it.
        EventBuilder::new(Kind::Custom(SCORE_KIND), "")
            .tags([
                Tag::parse(vec!["d".to_string(), subject.to_hex()]).unwrap(),
                Tag::parse(vec!["rank".to_string(), rank.to_string()]).unwrap(),
            ])
            .custom_created_at(at)
            .finalize(keys)
            .unwrap()
    }

    #[test]
    fn a_score_naming_the_subject_only_in_p_still_counts() {
        let author = Keys::generate();
        let subject = Keys::generate().public_key();
        let event = EventBuilder::new(Kind::Custom(SCORE_KIND), "")
            .tags([
                Tag::parse(vec!["p".to_string(), subject.to_hex()]).unwrap(),
                Tag::parse(vec!["rank".to_string(), "7".to_string()]).unwrap(),
            ])
            .custom_created_at(Timestamp::now())
            .finalize(&author)
            .unwrap();
        assert_eq!(
            rank_from_score_event(&event, &author.public_key(), &subject),
            Some(7)
        );
    }

    #[test]
    fn one_score_cannot_name_two_people() {
        // d=A, p=B, signed by the rank author. The `d` tag is what makes a
        // kind-30382 replaceable per subject, so this is A's score. Counting
        // the `p` tag too would let one signed event authorize a payment to
        // somebody the provider never scored.
        let author = Keys::generate();
        let scored = Keys::generate().public_key();
        let bystander = Keys::generate().public_key();
        let event = EventBuilder::new(Kind::Custom(SCORE_KIND), "")
            .tags([
                Tag::parse(vec!["d".to_string(), scored.to_hex()]).unwrap(),
                Tag::parse(vec!["p".to_string(), bystander.to_hex()]).unwrap(),
                Tag::parse(vec!["rank".to_string(), "90".to_string()]).unwrap(),
            ])
            .custom_created_at(Timestamp::now())
            .finalize(&author)
            .unwrap();

        assert_eq!(
            rank_from_score_event(&event, &author.public_key(), &scored),
            Some(90),
            "the d tag names the subject this score is for"
        );
        assert_eq!(
            rank_from_score_event(&event, &author.public_key(), &bystander),
            None,
            "the p tag must not make this a score for someone else"
        );
    }

    #[test]
    fn a_demotion_is_not_undone_by_an_older_score() {
        let author = Keys::generate();
        let subject = Keys::generate().public_key();
        let now = Timestamp::now();

        let old_high = score_event_at(&author, &subject, "80", now - 3_600u64);
        let new_zero = score_event_at(&author, &subject, "0", now);

        // Relay order must not matter, and the higher number must not win.
        for events in [
            vec![old_high.clone(), new_zero.clone()],
            vec![new_zero.clone(), old_high.clone()],
        ] {
            assert_eq!(
                rank_from_scores(&events, &author.public_key(), &subject),
                Some(0),
                "the newest score decides, so a demotion sticks"
            );
        }

        // With only the old score present, it still counts.
        assert_eq!(
            rank_from_scores(&[old_high], &author.public_key(), &subject),
            Some(80)
        );

        // Providers republish only changed scores, so age alone is never
        // staleness: a TA is current until replaced or deleted. The most
        // stable claimants have the oldest scores.
        let ancient = score_event_at(&author, &subject, "90", now - (MAX_FEED_SILENCE_SECONDS + 60));
        assert_eq!(
            rank_from_scores(&[ancient], &author.public_key(), &subject),
            Some(90)
        );
    }

    #[test]
    fn a_provider_is_dead_only_when_the_whole_feed_is_silent() {
        let now = Timestamp::now();
        assert_eq!(
            feed_health(Some(now - 3_600u64), now),
            FeedHealth::Alive,
            "published an hour ago"
        );
        assert_eq!(
            feed_health(Some(now - (MAX_FEED_SILENCE_SECONDS - 60)), now),
            FeedHealth::Alive,
            "just inside the window"
        );
        assert_eq!(
            feed_health(Some(now - (MAX_FEED_SILENCE_SECONDS + 60)), now),
            FeedHealth::Silent,
            "a month of silence"
        );
        assert_eq!(
            feed_health(None, now),
            FeedHealth::Silent,
            "the relay answered and held nothing from this provider"
        );
    }

    #[test]
    fn rank_is_read_only_from_a_score_the_rank_author_signed() {
        let author = Keys::generate();
        let impostor = Keys::generate();
        let subject = Keys::generate().public_key();

        let good = score_event(&author, &subject, "26");
        assert_eq!(
            rank_from_score_event(&good, &author.public_key(), &subject),
            Some(26)
        );

        // Same tags, different signer. The relay would happily serve this.
        let forged = score_event(&impostor, &subject, "100");
        assert_eq!(
            rank_from_score_event(&forged, &author.public_key(), &subject),
            None,
            "a score signed by anyone else must not authorize a payment"
        );

        // A real score for a different person must not carry over.
        let other = Keys::generate().public_key();
        assert_eq!(
            rank_from_score_event(&good, &author.public_key(), &other),
            None
        );
    }

    #[test]
    fn a_tampered_score_fails_signature_verification() {
        let author = Keys::generate();
        let subject = Keys::generate().public_key();
        let mut event = score_event(&author, &subject, "1");
        // Rewrite the rank tag and keep the old signature.
        event.tags = Tags::from_list(vec![
            Tag::parse(vec!["p".to_string(), subject.to_hex()]).unwrap(),
            Tag::parse(vec!["rank".to_string(), "100".to_string()]).unwrap(),
        ]);
        assert_eq!(
            rank_from_score_event(&event, &author.public_key(), &subject),
            None
        );
    }

    #[test]
    fn claim_address_is_the_claims_addressable_coordinate() {
        let keys = Keys::generate();
        let event = EventBuilder::new(Kind::Custom(CLAIM_KIND), "Nashville")
            .tags([
                Tag::parse(vec!["d".to_string(), "bongo-java-1a2b3c4d".to_string()]).unwrap(),
                Tag::parse(vec!["z".to_string(), "30003:aa:list".to_string()]).unwrap(),
            ])
            .finalize(&keys)
            .unwrap();
        assert_eq!(
            claim_address(&event),
            Some(format!(
                "39999:{}:bongo-java-1a2b3c4d",
                keys.public_key().to_hex()
            ))
        );

        // Two items by one claimant on one list are two claims with two
        // addresses. Keying on the list would mark the second already paid.
        let second = EventBuilder::new(Kind::Custom(CLAIM_KIND), "Memphis")
            .tags([
                Tag::parse(vec!["d".to_string(), "eight-and-sand-5e6f7a8b".to_string()]).unwrap(),
                Tag::parse(vec!["z".to_string(), "30003:aa:list".to_string()]).unwrap(),
            ])
            .finalize(&keys)
            .unwrap();
        assert_ne!(claim_address(&event), claim_address(&second));

        // Two d tags is not a claim.
        let ambiguous = EventBuilder::new(Kind::Custom(CLAIM_KIND), "")
            .tags([
                Tag::parse(vec!["d".to_string(), "one".to_string()]).unwrap(),
                Tag::parse(vec!["d".to_string(), "two".to_string()]).unwrap(),
            ])
            .finalize(&keys)
            .unwrap();
        assert_eq!(claim_address(&ambiguous), None);

        let wrong_kind = EventBuilder::new(Kind::TextNote, "")
            .tags([Tag::parse(vec!["d".to_string(), "bongo-java-1a2b3c4d".to_string()]).unwrap()])
            .finalize(&keys)
            .unwrap();
        assert_eq!(claim_address(&wrong_kind), None);
    }
}
