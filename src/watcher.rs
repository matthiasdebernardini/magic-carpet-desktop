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
use crate::ledger::{Ledger, PayState, Record, check_limits};
use crate::pay::{LightningPayer, NwcPayer, PayError};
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
    let recorded = {
        let l = ledger.lock().unwrap();
        l.get(&claim_address).map(|r| r.state)
    };
    if let Some(state) = recorded
        && state.spent()
    {
        return done(state, format!("already {} locally", state.label()));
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
                .find(|c| c.claim_address.as_deref() == Some(claim_address.as_str()))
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

    // 5. Spending limits, enforced against this app's own ledger.
    let verdict = {
        let l = ledger.lock().unwrap();
        check_limits(
            &l,
            amount_sats,
            ctx.per_payment_limit_sats,
            ctx.daily_limit_sats,
            now(),
        )
    };
    if let Some(reason) = verdict.reason() {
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

    // 6. Where the sats go.
    let Some(lud16) = crate::relay::fetch_lud16(&ctx.client, &claimant_pk).await else {
        return record_and_return(
            &ledger,
            &bounty,
            &claim_event_id,
            &claim_address,
            &claimant_hex,
            amount_sats,
            PayState::Failed,
            "the claimant's profile has no lightning address",
            Some(rank),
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
        Err(e) => {
            return record_and_return(
                &ledger,
                &bounty,
                &claim_event_id,
                &claim_address,
                &claimant_hex,
                amount_sats,
                PayState::Failed,
                &e.to_string(),
                Some(rank),
            );
        }
    };

    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .unwrap_or_default();
    let bolt11 = match zap::fetch_zap_invoice(&http, &lud16, amount_sats, &zap_request).await {
        Ok(invoice) => invoice,
        Err(e) => {
            return record_and_return(
                &ledger,
                &bounty,
                &claim_event_id,
                &claim_address,
                &claimant_hex,
                amount_sats,
                PayState::Failed,
                &e.to_string(),
                Some(rank),
            );
        }
    };

    // Best effort. This endpoint is a server prerequisite that has not shipped;
    // a 404 is expected and must not stop the payment.
    ctx.api
        .payment_intent(&bounty.id, &claim_event_id, amount_sats)
        .await;

    // 7. Persist the invoice BEFORE handing it to the wallet. After this write
    //    a thrown error can no longer be read as "nothing happened".
    {
        let mut l = ledger.lock().unwrap();
        let mut record = new_record(
            &bounty,
            &claim_event_id,
            &claim_address,
            &claimant_hex,
            amount_sats,
        );
        record.state = PayState::Paying;
        record.bolt11 = Some(bolt11.clone());
        record.claimant_rank = Some(rank);
        let _ = l.upsert(record);
    }

    let payer = match NwcPayer::connect(&ctx.nwc_uri) {
        Ok(p) => p,
        Err(e) => {
            let _ =
                ledger
                    .lock()
                    .unwrap()
                    .set_state(&claim_address, PayState::Failed, now(), |r| {
                        r.reason = Some(e.to_string())
                    });
            return done(PayState::Failed, e.to_string());
        }
    };

    match payer.pay_bolt11(&bolt11).await {
        Ok(preimage) => {
            let _ = ledger
                .lock()
                .unwrap()
                .set_state(&claim_address, PayState::Paid, now(), |r| {
                    r.preimage = Some(preimage.0.clone());
                    r.reason = None;
                });
            ctx.api
                .payment_result(&bounty.id, &claim_event_id, "paid", Some(&preimage.0), None)
                .await;
            done(
                PayState::Paid,
                format!("paid {amount_sats} sats to {lud16}"),
            )
        }
        Err(PayError::Refused(reason)) => {
            // The wallet said no. Nothing left the account.
            let _ =
                ledger
                    .lock()
                    .unwrap()
                    .set_state(&claim_address, PayState::Failed, now(), |r| {
                        r.reason = Some(reason.clone())
                    });
            ctx.api
                .payment_result(&bounty.id, &claim_event_id, "failed", None, Some(&reason))
                .await;
            done(PayState::Failed, reason)
        }
        Err(e) => {
            // No answer. The send may have landed. Staying in `paying` keeps the
            // sats accounted for and stops a retry from double-paying.
            let reason = format!("{e} — cannot tell whether the sats left; left as paying");
            let _ =
                ledger
                    .lock()
                    .unwrap()
                    .set_state(&claim_address, PayState::Paying, now(), |r| {
                        r.reason = Some(reason.clone())
                    });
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
    let _ = ledger.lock().unwrap().upsert(record);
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
