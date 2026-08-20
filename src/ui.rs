//! Views. Plain iced defaults on purpose — this is a payer, not a showcase.
//! ponytail: no theming, no animation, no custom widgets.

use iced::widget::{
    Space, button, checkbox, column, container, row, rule, scrollable, text, text_input,
};
use iced::{Element, Fill, Length};

use crate::app::{App, Message, OnboardStep};
use crate::ledger::PayState;
use crate::secrets::Secret;

pub fn onboarding(app: &App, step: OnboardStep) -> Element<'_, Message> {
    let body = match step {
        OnboardStep::Key => key_step(app),
        OnboardStep::Wallet => wallet_step(app),
    };
    container(column![text("Magic Carpet").size(28), body].spacing(20))
        .padding(24)
        .into()
}

fn key_step(app: &App) -> Element<'_, Message> {
    column![
        text("Step 1 of 2 — your Nostr identity").size(18),
        text(
            "The key stays on this machine, in the OS keychain. \
             It is never sent to the Magic Carpet server."
        ),
        Space::new().height(8),
        text_input("nsec1…", app.nsec_input.expose())
            .secure(true)
            .on_input(|v| Message::NsecInput(Secret::new(v))),
        row![
            button("Use this nsec").on_press(Message::SaveNsec),
            button("Generate a new key").on_press(Message::GenerateKey),
        ]
        .spacing(12),
        Space::new().height(8),
        text(
            "A brand new identity has rank 0 everywhere and cannot claim anything \
             until someone vouches for it. Send your npub to a voucher first."
        ),
        text(&app.status),
    ]
    .spacing(10)
    .max_width(620)
    .into()
}

fn wallet_step(app: &App) -> Element<'_, Message> {
    column![
        text("Step 2 of 2 — your Lightning wallet").size(18),
        text("Paste a wallet connection you already have:"),
        text_input("nostr+walletconnect://…", app.nwc_input.expose())
            .secure(true)
            .on_input(|v| Message::NwcInput(Secret::new(v))),
        button("Connect this wallet").on_press(Message::SaveNwc),
        Space::new().height(12),
        rule::horizontal(1),
        Space::new().height(12),
        text("Or let the app open a hosted Coinos wallet for you:"),
        text("Coinos holds the funds. Keep small balances there."),
        button("Create a Coinos wallet").on_press(Message::CreateCoinosWallet),
        Space::new().height(12),
        text(&app.status),
    ]
    .spacing(10)
    .max_width(620)
    .into()
}

pub fn home(app: &App) -> Element<'_, Message> {
    let wallet_line = match (&app.config.lightning_address, app.balance_sats) {
        (Some(address), Some(sats)) => format!("{address} — {sats} sats"),
        (Some(address), None) => format!("{address} — balance unknown"),
        (None, Some(sats)) => format!("{sats} sats"),
        (None, None) => "no wallet connected".to_string(),
    };

    // Onboarding tells a new identity to send its npub to a voucher, and the
    // status line that showed it is overwritten the moment the relay connects.
    // It belongs on screen permanently, with a way to get it onto the
    // clipboard — reading 63 bech32 characters off a label is not a plan.
    let identity_row = row![
        text(match &app.config.npub {
            Some(npub) => format!("You are {npub}"),
            None => "No identity loaded".to_string(),
        })
        .size(12)
        .width(Fill),
        button(text("Copy npub").size(12)).on_press(Message::CopyNpub),
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center);

    let controls = column![
        checkbox(app.config.auto_pay_enabled)
            .label("Auto-pay is armed")
            .on_toggle(Message::ToggleKillSwitch),
        text("Unchecking this halts every payment at once."),
        Space::new().height(8),
        row![
            text("Per payment (sats)"),
            text_input("1000", &app.per_payment_input).on_input(Message::PerPaymentInput),
            text("Per day (sats)"),
            text_input("5000", &app.daily_input).on_input(Message::DailyInput),
        ]
        .spacing(8)
        .align_y(iced::Alignment::Center),
        row![
            text("Rank author pubkey (hex)"),
            text_input("64 hex characters", &app.rank_author_input)
                .on_input(Message::RankAuthorInput),
        ]
        .spacing(8)
        .align_y(iced::Alignment::Center),
        button("Save settings").on_press(Message::SaveSettings),
    ]
    .spacing(8);

    let mut list = column![].spacing(12);
    if app.bounties.is_empty() {
        list = list.push(text("No bounties found for this npub yet."));
    }
    for bounty in &app.bounties {
        list = list.push(bounty_card(app, bounty));
    }

    // Shown on every visit, not just once: a custodial account the user never
    // wrote down is one lost keychain away from a stranded balance.
    let account_line = match &app.config.wallet_username {
        Some(username) => text(format!(
            "Coinos account \"{username}\" — password saved in your keychain under \"coinos-login\". Copy both somewhere safe."
        ))
        .size(12),
        None => text("").size(12),
    };

    column![
        header(app, "Bounties"),
        identity_row,
        text(wallet_line),
        account_line,
        row![
            button("Refresh").on_press(Message::RefreshBounties),
            button("Check balance").on_press(Message::RefreshBalance),
            button("Write my lightning address to my profile").on_press(Message::WriteLud16),
        ]
        .spacing(8),
        text(&app.status),
        rule::horizontal(1),
        controls,
        rule::horizontal(1),
        scrollable(list).height(Fill),
    ]
    .spacing(12)
    .padding(24)
    .into()
}

fn bounty_card<'a>(app: &'a App, bounty: &'a crate::api::Bounty) -> Element<'a, Message> {
    let id = bounty.id.clone();
    let armed = app.config.auto_pay_bounties.contains(&bounty.id);

    let mut card = column![
        row![
            text(format!("{} sats — {}", bounty.amount_sats, bounty.criteria)).width(Fill),
            checkbox(armed)
                .label("auto-pay")
                .on_toggle(move |on| Message::ToggleBounty(id.clone(), on)),
        ]
        .spacing(8)
        .align_y(iced::Alignment::Center),
        text(format!(
            "{} · minimum rank {} · {}{}",
            bounty.derived_status.as_deref().unwrap_or(&bounty.status),
            bounty.min_rank(app.config.min_rank_default),
            bounty.id,
            if bounty.server_auto_pay() {
                " · the server also auto-pays this bounty"
            } else {
                ""
            }
        ))
        .size(12),
    ]
    .spacing(4);

    let listed: Vec<&str> = app
        .claims
        .get(&bounty.id)
        .into_iter()
        .flatten()
        .filter_map(|c| c.claim_address.as_deref())
        .collect();
    for claim in app.claims.get(&bounty.id).into_iter().flatten() {
        card = card.push(text(claim_line(app, claim)).size(12));
    }

    // The API hides claims below its own trust threshold, so anything the
    // relay showed us that the API left out is a gated claim. Say why.
    let min_rank = bounty.min_rank(app.config.min_rank_default);
    for (address, seen) in app.seen_claims.get(&bounty.id).into_iter().flatten() {
        if listed.contains(&address.as_str()) {
            continue;
        }
        let line = match seen.rank {
            Some(rank) if rank < min_rank => format!(
                "claim by {} — rank {rank}, below this bounty's minimum of {min_rank}, not paying",
                short(&seen.claimant)
            ),
            Some(rank) => format!(
                "claim by {} — rank {rank}, seen on the relay, not yet listed by the server",
                short(&seen.claimant)
            ),
            None => format!("claim by {} — checking rank", short(&seen.claimant)),
        };
        card = card.push(text(line).size(12));
    }

    container(card)
        .padding(12)
        .width(Length::Fill)
        .style(container::bordered_box)
        .into()
}

/// A claim the app refused must say so with its rank. Silent drops are the
/// exact failure this app exists to remove.
fn claim_line(app: &App, claim: &crate::api::Claim) -> String {
    let who = short(&claim.event.pubkey);
    let what = claim.event.content.trim();
    let answer = if what.is_empty() {
        String::new()
    } else {
        format!(" \"{what}\"")
    };
    let local = claim
        .claim_address
        .as_deref()
        .and_then(|address| app.ledger.lock().ok()?.get(address).cloned());

    match local {
        Some(record) => {
            let rank = record
                .claimant_rank
                .map(|r| format!("rank {r}, "))
                .unwrap_or_default();
            let state = record.state.label();
            let detail = match record.reason {
                Some(reason) => reason,
                None if record.state == PayState::Paid => record
                    .preimage
                    .map(|p| format!("preimage {}", short(&p)))
                    .unwrap_or_default(),
                None => String::new(),
            };
            let separator = if detail.is_empty() { "" } else { ", " };
            format!("claim by {who}{answer} — {rank}{state}{separator}{detail}")
        }
        None => {
            let server_reason = claim
                .auto_payment
                .as_ref()
                .and_then(|p| p.reason.clone())
                .map(|r| format!(" ({r})"))
                .unwrap_or_default();
            format!(
                "claim by {who}{answer} — {}{server_reason}",
                claim.payment_status.as_deref().unwrap_or("unknown")
            )
        }
    }
}

pub fn payments(app: &App) -> Element<'_, Message> {
    let records = app.ledger.lock().map(|l| l.records()).unwrap_or_default();

    let mut list = column![].spacing(8);
    if records.is_empty() {
        list = list.push(text("Nothing paid or refused yet."));
    }
    for record in records {
        let line = column![
            text(format!(
                "{} — {} sats to {}",
                record.state.label(),
                record.amount_sats,
                short(&record.claimant_pubkey)
            )),
            text(format!(
                "bounty {} · claim {}{}",
                record.bounty_id,
                short(&record.claim_event_id),
                record
                    .claimant_rank
                    .map(|r| format!(" · rank {r}"))
                    .unwrap_or_default()
            ))
            .size(12),
            text(
                record
                    .preimage
                    .map(|p| format!("preimage {p}"))
                    .or(record.reason)
                    .unwrap_or_default()
            )
            .size(12),
        ]
        .spacing(2);
        list = list.push(container(line).padding(8).style(container::bordered_box));
    }

    column![header(app, "Payments"), scrollable(list).height(Fill)]
        .spacing(12)
        .padding(24)
        .into()
}

fn header<'a>(_app: &'a App, title: &'a str) -> Element<'a, Message> {
    row![
        text(title).size(24).width(Fill),
        button("Bounties").on_press(Message::ShowHome),
        button("Payments").on_press(Message::ShowPayments),
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center)
    .into()
}

fn short(value: &str) -> String {
    if value.len() <= 12 {
        value.to_string()
    } else {
        format!("{}…", &value[..12])
    }
}
