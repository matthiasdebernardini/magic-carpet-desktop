//! The auto-payer. One claim in, one outcome out.
//!
//! State machine: due -> paying -> paid -> receipt_seen. The receipt is the
//! last step and it is optional; nothing downgrades a paid record.
//!
//! Guardrail order matters. Cheap local refusals run before anything touches
//! the network, and the self-claim check runs before the rank check, because
//! the trust graph scores an identity at 100 against itself.

use std::sync::{Arc, Mutex};

use nostr_sdk::prelude::*;

use crate::api::{Api, Bounty};
use crate::ledger::{Ledger, PayState, Record};
use crate::pay::{LightningPayer, NwcPayer, PayError};
use crate::relay::FeedHealth;
use crate::secrets::Secret;
use crate::zap;

pub struct PayContext {
    pub api: Api,
    pub keys: Keys,
    pub nwc_uri: Secret,
    pub client: Arc<Client>,
    pub rank_author: Option<PublicKey>,
    pub zap_relays: Vec<String>,
    pub min_rank_default: u64,
    pub per_payment_limit_sats: u64,
    pub daily_limit_sats: u64,
}

#[derive(Debug, Clone)]
pub struct Attempt {
    pub bounty_id: String,
    pub claim_address: String,
    pub state: PayState,
    pub detail: String,
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

/// Pay one claim, or explain why not. Never panics, never retries by itself.
pub async fn pay_claim(
    ctx: Arc<PayContext>,
    ledger: Arc<Mutex<Ledger>>,
    bounty: Bounty,
    claim_event_id: String,
    claim_address: String,
    claimant_hex: String,
    amount_sats: u64,
) -> Attempt {
    let done = |state: PayState, detail: String| Attempt {
        bounty_id: bounty.id.clone(),
        claim_address: claim_address.clone(),
        state,
        detail,
    };

    // 1. Our own ledger is the first authority on double-pay. A record in a
    //    spent state means the sats may already be gone.
    // The guard is scoped to this block on purpose: a MutexGuard alive across
    // an await would make this future !Send and iced could not run it.
    let Ok((by_address, by_event)) = ledger.lock().map(|l| {
        (
            l.get(&claim_address).map(|r| r.state),
            // The claim address has changed shape once, so a payment made
            // before that change is filed under a key this one can never
            // match. The claim event id is stable across the rename.
            l.spent_state_for_event(&claim_event_id),
        )
    }) else {
        // A poisoned log cannot prove this claim is unpaid, so it is not paid.
        return done(PayState::Failed, "the payment log is unreadable".into());
    };
    if let Some(state) = by_address
        && state.spent()
    {
        return done(state, format!("already {} locally", state.label()));
    }
    if let Some(state) = by_event {
        return done(
            state,
            format!(
                "already {} locally, under an earlier claim address",
                state.label()
            ),
        );
    }

    // 2. Never pay yourself. Must run before the rank check: rank(x, x) is 100.
    if claimant_hex.eq_ignore_ascii_case(&bounty.issuer_pubkey) {
        return record_and_return(
            &ledger,
            &bounty,
            &claim_event_id,
            &claim_address,
            &claimant_hex,
            amount_sats,
            PayState::Blocked,
            "the claimant is the issuer",
            None,
        );
    }

    // 3. The server may have paid this already through its own watcher.
    match ctx.api.bounty(&bounty.id).await {
        Ok(detail) => {
            if !detail.bounty.is_open() {
                return done(PayState::Blocked, "the bounty is no longer open".into());
            }
            let server_claim = detail
                .claims
                .iter()
                .find(|c| c.effective_address().as_deref() == Some(claim_address.as_str()))
                .or_else(|| detail.claims.iter().find(|c| c.event.id == claim_event_id));
            match server_claim {
                Some(c) if c.already_handled() => {
                    return done(PayState::Paid, "the server already paid this claim".into());
                }
                Some(c) if !c.is_payable() => {
                    return done(
                        PayState::Blocked,
                        format!(
                            "the server does not list this claim as payable ({})",
                            c.payment_status.as_deref().unwrap_or("unknown")
                        ),
                    );
                }
                _ => {}
            }
        }
        // A server that cannot be reached is not permission to spend.
        Err(e) => {
            return done(
                PayState::Failed,
                format!("could not read bounty state: {e}"),
            );
        }
    }

    // 4. Web of trust, verified locally against a signed kind-30382.
    let min_rank = bounty.min_rank(ctx.min_rank_default);
    let Some(rank_author) = ctx.rank_author else {
        return done(
            PayState::Blocked,
            "no rank author configured, so no claim can be trusted".into(),
        );
    };
    // A dead provider feed is an infrastructure fact, not a judgment on this
    // claimant. Refuse with the real reason — and without a ledger record, so
    // payment resumes on its own once the feed can be read again.
    match crate::relay::provider_feed_health(&ctx.client, &rank_author).await {
        FeedHealth::Alive => {}
        FeedHealth::Silent => {
            return done(
                PayState::Blocked,
                "the rank provider has published no score in 30 days; not trusting any".into(),
            );
        }
        // Our relay went quiet, which says nothing about the provider. Naming
        // them here would accuse them of something we never observed.
        FeedHealth::Unreadable => {
            return done(
                PayState::Blocked,
                "could not read the rank provider's feed from the relay; not trusting any rank"
                    .into(),
            );
        }
    }
    let Ok(claimant_pk) = PublicKey::from_hex(&claimant_hex) else {
        return done(PayState::Failed, "claimant pubkey is not valid hex".into());
    };
    let rank = crate::relay::fetch_rank(&ctx.client, &rank_author, &claimant_pk)
        .await
        .unwrap_or(0);
    if rank < min_rank {
        return record_and_return(
            &ledger,
            &bounty,
            &claim_event_id,
            &claim_address,
            &claimant_hex,
            amount_sats,
            PayState::Blocked,
            &format!("rank {rank}, below this bounty's minimum of {min_rank}"),
            Some(rank),
        );
    }

    // 5. Check the limits and take the budget in one step, BEFORE the network
    //    round trips below. Checking here and reserving after the invoice was
    //    minted would let every claim dispatched in the same batch pass a cap
    //    that fits one of them. Everything from here on must release the
    //    reservation on the way out.
    let reservation = {
        let Ok(mut l) = ledger.lock() else {
            return done(PayState::Failed, "the payment log is unreadable".into());
        };
        l.reserve(
            new_record(
                &bounty,
                &claim_event_id,
                &claim_address,
                &claimant_hex,
                amount_sats,
            ),
            ctx.per_payment_limit_sats,
            ctx.daily_limit_sats,
            now(),
        )
    };
    if let Err(verdict) = reservation {
        let reason = verdict.reason().unwrap_or_default();
        return record_and_return(
            &ledger,
            &bounty,
            &claim_event_id,
            &claim_address,
            &claimant_hex,
            amount_sats,
            PayState::Blocked,
            &reason,
            Some(rank),
        );
    }

    // Nothing has been sent yet, so any exit from here to the wallet call hands
    // the budget back.
    let release = |state: PayState, reason: String| -> Attempt {
        if let Ok(mut l) = ledger.lock() {
            let _ = l.set_state(&claim_address, state, now(), |r| {
                r.reason = Some(reason.clone());
                r.claimant_rank = Some(rank);
            });
        }
        Attempt {
            bounty_id: bounty.id.clone(),
            claim_address: claim_address.clone(),
            state,
            detail: reason,
        }
    };

    // 6. Where the sats go.
    let Some(lud16) = crate::relay::fetch_lud16(&ctx.client, &claimant_pk).await else {
        return release(
            PayState::Failed,
            "the claimant's profile has no lightning address".into(),
        );
    };

    let zap_request = match zap::build_zap_request(
        &ctx.keys,
        &claimant_hex,
        amount_sats,
        &claim_event_id,
        Some(&bounty.list_coordinate),
        &ctx.zap_relays,
    ) {
        Ok(event) => event,
        Err(e) => return release(PayState::Failed, e.to_string()),
    };

    // 7. Mint the invoice. fetch_zap_invoice checks its amount against
    //    amount_sats before returning, so what comes back is what was
    //    authorized at step 5.
    let http = zap::http_client();
    let bolt11 = match zap::fetch_zap_invoice(&http, &lud16, amount_sats, &zap_request).await {
        Ok(invoice) => invoice,
        Err(e) => return release(PayState::Failed, e.to_string()),
    };

    // Best effort. This endpoint is a server prerequisite that has not shipped;
    // a 404 is expected and must not stop the payment.
    // ponytail: any error is ignored, not just 404.
    ctx.api
        .payment_intent(&bounty.id, &claim_event_id, amount_sats)
        .await;

    // 8. Record the invoice BEFORE handing it to the wallet. After this write
    //    a thrown error can no longer be read as "nothing happened".
    if let Ok(mut l) = ledger.lock() {
        let _ = l.set_state(&claim_address, PayState::Paying, now(), |r| {
            r.bolt11 = Some(bolt11.clone());
            r.claimant_rank = Some(rank);
        });
    }

    let payer = match NwcPayer::connect(&ctx.nwc_uri) {
        Ok(p) => p,
        Err(e) => return release(PayState::Failed, e.to_string()),
    };

    match payer.pay_bolt11(&bolt11).await {
        Ok(preimage) => {
            if let Ok(mut l) = ledger.lock() {
                let _ = l.set_state(&claim_address, PayState::Paid, now(), |r| {
                    r.preimage = Some(preimage.0.clone());
                    r.reason = None;
                });
            }
            ctx.api
                .payment_result(&bounty.id, &claim_event_id, "paid", Some(&preimage.0), None)
                .await;
            done(
                PayState::Paid,
                format!("paid {amount_sats} sats to {lud16}"),
            )
        }
        Err(PayError::Refused(reason)) => {
            // The wallet answered with a NIP-47 error, so nothing left the
            // account and the reservation goes back.
            if let Ok(mut l) = ledger.lock() {
                let _ = l.set_state(&claim_address, PayState::Failed, now(), |r| {
                    r.reason = Some(reason.clone())
                });
            }
            ctx.api
                .payment_result(&bounty.id, &claim_event_id, "failed", None, Some(&reason))
                .await;
            done(PayState::Failed, reason)
        }
        Err(e) => {
            // No answer. The send may have landed. Staying in `paying` keeps the
            // sats accounted for and stops a retry from double-paying.
            let reason = format!("{e} — cannot tell whether the sats left; left as paying");
            if let Ok(mut l) = ledger.lock() {
                let _ = l.set_state(&claim_address, PayState::Paying, now(), |r| {
                    r.reason = Some(reason.clone())
                });
            }
            ctx.api
                .payment_result(&bounty.id, &claim_event_id, "paying", None, Some(&reason))
                .await;
            done(PayState::Paying, reason)
        }
    }
}

fn new_record(
    bounty: &Bounty,
    claim_event_id: &str,
    claim_address: &str,
    claimant_hex: &str,
    amount_sats: u64,
) -> Record {
    let ts = now();
    Record {
        claim_event_id: claim_event_id.to_string(),
        claim_address: claim_address.to_string(),
        bounty_id: bounty.id.clone(),
        claimant_pubkey: claimant_hex.to_string(),
        amount_sats,
        state: PayState::Due,
        bolt11: None,
        preimage: None,
        reason: None,
        claimant_rank: None,
        created_at: ts,
        updated_at: ts,
    }
}

#[allow(clippy::too_many_arguments)]
fn record_and_return(
    ledger: &Arc<Mutex<Ledger>>,
    bounty: &Bounty,
    claim_event_id: &str,
    claim_address: &str,
    claimant_hex: &str,
    amount_sats: u64,
    state: PayState,
    reason: &str,
    rank: Option<u64>,
) -> Attempt {
    let mut record = new_record(
        bounty,
        claim_event_id,
        claim_address,
        claimant_hex,
        amount_sats,
    );
    record.state = state;
    record.reason = Some(reason.to_string());
    record.claimant_rank = rank;
    if let Ok(mut l) = ledger.lock() {
        let _ = l.upsert(record);
    }
    Attempt {
        bounty_id: bounty.id.to_string(),
        claim_address: claim_address.to_string(),
        state,
        detail: reason.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use crate::ledger::PayState;

    #[test]
    fn state_machine_never_walks_backwards_from_paid() {
        // The receipt decorates a paid record; it is not a second settlement,
        // and its absence is not a failure.
        let progression = [
            PayState::Due,
            PayState::Paying,
            PayState::Paid,
            PayState::ReceiptSeen,
        ];
        for pair in progression.windows(2) {
            let (from, to) = (pair[0], pair[1]);
            assert!(
                !from.spent() || to.spent(),
                "{:?} -> {:?} would un-spend a payment",
                from,
                to
            );
        }
        // Only the two terminal refusals are unspent, and neither follows paid.
        assert!(!PayState::Failed.spent());
        assert!(!PayState::Blocked.spent());
    }
}
