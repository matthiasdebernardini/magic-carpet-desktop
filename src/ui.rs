//! Views. Colour, radius, and every style function live in `theme.rs`.

use iced::widget::{
    Space, button, checkbox, column, container, row, rule, scrollable, text, text_input, toggler,
};
use iced::{Element, Fill, Font, Length};

use crate::app::{App, Message, OnboardStep, Screen};
use crate::ledger::PayState;
use crate::secrets::Secret;
use crate::theme::{self, Chip};

/// Keys, hex ids, sats, and timestamps are read character by character. They
/// get a fixed pitch so a digit never moves under the eye.
const MONO: Font = Font::MONOSPACE;
const MEDIUM: Font = Font {
    weight: iced::font::Weight::Medium,
    ..Font::DEFAULT
};

const PAD: u16 = 22;
const W_LABEL: Length = Length::Fixed(66.0);
const W_WHO: Length = Length::Fixed(118.0);
const W_TIME: Length = Length::Fixed(72.0);
const W_CLAIMANT: Length = Length::Fixed(110.0);
const W_AMOUNT: Length = Length::Fixed(76.0);
const W_STATE: Length = Length::Fixed(180.0);
const W_LIMIT: Length = Length::Fixed(150.0);

// ------------------------------------------------------------- onboarding

pub fn onboarding(app: &App, step: OnboardStep) -> Element<'_, Message> {
    let body = match step {
        OnboardStep::Key => key_step(app),
        OnboardStep::Wallet => wallet_step(app),
    };
    container(container(body).max_width(560).width(Fill))
        .padding(PAD)
        .width(Fill)
        .into()
}

fn key_step(app: &App) -> Element<'_, Message> {
    column![
        step_bars(1),
        kicker("STEP 1 OF 2", theme::ACCENT),
        text("Your Nostr identity").size(24),
        body_text(
            "The key stays on this machine, in the OS keychain. \
             It is never sent to the Magic Carpet server."
        ),
        Space::new().height(2),
        text_input("nsec1…", app.nsec_input.expose())
            .secure(true)
            .font(MONO)
            .size(13)
            .padding([8, 10])
            .style(theme::input_style)
            .on_input(|v| Message::NsecInput(Secret::new(v))),
        row![
            primary("Use this nsec", Message::SaveNsec),
            secondary("Generate a new key", Message::GenerateKey),
        ]
        .spacing(10),
        note(
            "BEFORE YOU GENERATE",
            "A brand new identity has rank 0 everywhere and cannot claim anything \
             until someone vouches for it. Send your npub to a voucher first."
        ),
        status_line(app),
    ]
    .spacing(10)
    .into()
}

fn wallet_step(app: &App) -> Element<'_, Message> {
    column![
        step_bars(2),
        kicker("STEP 2 OF 2", theme::ACCENT),
        text("Your wallet").size(24),
        body_text("Payments come from your own Lightning wallet, connected over NWC."),
        Space::new().height(2),
        text("NWC connection string")
            .size(11)
            .color(theme::NEUTRAL_500),
        text_input("nostr+walletconnect://…", app.nwc_input.expose())
            .secure(true)
            .font(MONO)
            .size(13)
            .padding([8, 10])
            .style(theme::input_style)
            .on_input(|v| Message::NwcInput(Secret::new(v))),
        row![
            primary("Connect this wallet", Message::SaveNwc),
            secondary("Create a Coinos wallet", Message::CreateCoinosWallet),
        ]
        .spacing(10),
        text("Coinos holds the funds. Keep small balances there.")
            .size(11)
            .color(theme::NEUTRAL_500),
        status_line(app),
    ]
    .spacing(10)
    .into()
}

fn step_bars<'a>(done: usize) -> Element<'a, Message> {
    let bar = |lit: bool| {
        container(
            Space::new()
                .width(Length::Fixed(28.0))
                .height(Length::Fixed(3.0)),
        )
        .style(theme::step_bar(lit))
    };
    row![bar(done >= 1), bar(done >= 2)].spacing(6).into()
}

fn note<'a>(head: &'a str, body: &'a str) -> Element<'a, Message> {
    container(column![kicker(head, theme::NEUTRAL_500), body_text(body)].spacing(6))
        .padding(14)
        .width(Fill)
        .style(theme::panel)
        .into()
}

// ------------------------------------------------------------------- home

pub fn home(app: &App) -> Element<'_, Message> {
    let open = app.bounties.iter().filter(|b| b.is_open()).count();

    let mut list = column![].spacing(8);
    if app.bounties.is_empty() {
        list = list.push(
            text("No bounties found for this npub yet.")
                .size(13)
                .color(theme::NEUTRAL_500),
        );
    }
    for bounty in &app.bounties {
        list = list.push(bounty_card(app, bounty));
    }

    let section = row![
        text("Bounties").size(15),
        text(format!("{open} open"))
            .size(11)
            .font(MONO)
            .color(theme::NEUTRAL_600)
            .width(Fill),
        secondary_sm("Refresh", Message::RefreshBounties),
    ]
    .spacing(10)
    .align_y(iced::Alignment::Center);

    column![
        top_bar(Screen::Home),
        identity_rows(app),
        arm_box(app),
        limits(app),
        section,
        scrollable(list).height(Fill),
    ]
    .spacing(10)
    .padding(PAD)
    .into()
}

fn top_bar<'a>(showing: Screen) -> Element<'a, Message> {
    let segment = |label: &'a str, screen: Screen, msg: Message| {
        button(text(label).size(11))
            .padding([5, 12])
            .style(theme::btn_segment(showing == screen))
            .on_press(msg)
    };
    row![
        text("Magic Carpet").size(13).font(MEDIUM).width(Fill),
        container(
            row![
                segment("Bounties", Screen::Home, Message::ShowHome),
                segment("Payments", Screen::Payments, Message::ShowPayments),
                segment("History", Screen::History, Message::ShowHistory),
            ]
            .spacing(2)
        )
        .padding(2)
        .style(theme::segment_group),
    ]
    .align_y(iced::Alignment::Center)
    .into()
}

/// Onboarding tells a new identity to send its npub to a voucher, and the
/// status line that showed it is overwritten the moment the relay connects.
/// The npub belongs on screen permanently, with a way to get it onto the
/// clipboard — reading 63 bech32 characters off a label is not a plan.
fn identity_rows(app: &App) -> Element<'_, Message> {
    let npub = app.config.npub.as_deref().unwrap_or("no identity loaded");

    let you_are = id_row(
        "YOU ARE",
        row![
            text(npub).size(12).font(MONO).width(Fill),
            ghost_sm("Copy npub", Message::CopyNpub),
        ]
        .spacing(8)
        .align_y(iced::Alignment::Center)
        .into(),
    );

    // ast-grep-ignore: match-option-verbose
    let address = match &app.config.lightning_address {
        Some(address) => text(address.as_str()).size(12).font(MONO),
        None => text("no wallet connected")
            .size(12)
            .font(MONO)
            .color(theme::NEUTRAL_500),
    };
    // ast-grep-ignore: match-option-verbose
    let balance: Element<'_, Message> = match app.balance_sats {
        Some(sats) => row![
            text(commas(sats))
                .size(12)
                .font(MONO)
                .color(theme::ACCENT_300),
            text("sats").size(10).color(theme::NEUTRAL_500),
        ]
        .spacing(4)
        .align_y(iced::Alignment::Center)
        .into(),
        None => text("balance unknown")
            .size(11)
            .color(theme::NEUTRAL_600)
            .into(),
    };
    let wallet = id_row(
        "WALLET",
        row![
            address.width(Fill),
            balance,
            ghost_sm("Check balance", Message::RefreshBalance),
        ]
        .spacing(10)
        .align_y(iced::Alignment::Center)
        .into(),
    );

    let armed = app.config.auto_pay_enabled;
    let status = id_row(
        "STATUS",
        row![
            container(
                Space::new()
                    .width(Length::Fixed(7.0))
                    .height(Length::Fixed(7.0))
            )
            .style(theme::dot(armed)),
            text(&app.status)
                .size(12)
                .color(if armed {
                    theme::ACCENT_300
                } else {
                    theme::NEUTRAL_400
                })
                .width(Fill),
            ghost_sm("Copy report", Message::CopyReport),
            ghost_sm("Export bundle", Message::ExportBundle),
        ]
        .spacing(8)
        .align_y(iced::Alignment::Center)
        .into(),
    );

    let mut rows = column![you_are, wallet].spacing(6);

    // Shown on every visit, not just once: a custodial account the user never
    // wrote down is one lost keychain away from a stranded balance.
    if let Some(username) = &app.config.wallet_username {
        rows = rows.push(
            row![
                Space::new().width(W_LABEL),
                text(format!(
                    "Coinos account \"{username}\" — password saved in your keychain under \"coinos-login\". Copy both somewhere safe."
                ))
                .size(11)
                .color(theme::NEUTRAL_500),
            ]
            .spacing(10),
        );
    }

    rows.push(status).into()
}

fn id_row<'a>(label: &'a str, value: Element<'a, Message>) -> Element<'a, Message> {
    row![
        text(label)
            .size(10)
            .font(MONO)
            .color(theme::NEUTRAL_600)
            .width(W_LABEL),
        value,
    ]
    .spacing(10)
    .align_y(iced::Alignment::Center)
    .into()
}

fn arm_box(app: &App) -> Element<'_, Message> {
    let on = app.config.auto_pay_enabled;
    container(
        row![
            toggler(on)
                .size(18)
                .style(theme::toggle_style)
                .on_toggle(Message::ToggleKillSwitch),
            column![
                text("Auto-pay is armed").size(14),
                text("Unchecking this halts every payment at once.")
                    .size(11)
                    .color(theme::NEUTRAL_500),
            ]
            .spacing(2)
            .width(Fill),
            chip(
                if on { Chip::Payable } else { Chip::Muted },
                if on { "armed" } else { "off" }
            ),
        ]
        .spacing(12)
        .align_y(iced::Alignment::Center),
    )
    .padding(14)
    .width(Fill)
    .style(theme::arm_box(on))
    .into()
}

fn limits(app: &App) -> Element<'_, Message> {
    container(
        column![
            kicker("LIMITS", theme::NEUTRAL_500),
            row![
                limit_field(
                    "Per payment (sats)",
                    "1000",
                    &app.per_payment_input,
                    Message::PerPaymentInput,
                    W_LIMIT,
                ),
                limit_field(
                    "Per day (sats)",
                    "5000",
                    &app.daily_input,
                    Message::DailyInput,
                    W_LIMIT,
                ),
                limit_field(
                    "Rank author (hex)",
                    "64 hex characters",
                    &app.rank_author_input,
                    Message::RankAuthorInput,
                    Fill,
                ),
            ]
            .spacing(10),
            row![
                primary_sm("Save settings", Message::SaveSettings),
                secondary_sm(
                    "Write my lightning address to my profile",
                    Message::WriteLud16
                ),
            ]
            .spacing(8),
        ]
        .spacing(10),
    )
    .padding(14)
    .width(Fill)
    .style(theme::panel)
    .into()
}

fn limit_field<'a>(
    label: &'a str,
    placeholder: &'a str,
    value: &'a str,
    on_input: impl Fn(String) -> Message + 'a,
    width: Length,
) -> Element<'a, Message> {
    column![
        text(label).size(11).color(theme::NEUTRAL_500),
        text_input(placeholder, value)
            .font(MONO)
            .size(13)
            .padding([8, 10])
            .style(theme::input_style)
            .on_input(on_input),
    ]
    .spacing(4)
    .width(width)
    .into()
}

// ----------------------------------------------------------- bounty cards

fn bounty_card<'a>(app: &'a App, bounty: &'a crate::api::Bounty) -> Element<'a, Message> {
    let id = bounty.id.clone();
    let armed = app.config.auto_pay_bounties.contains(&bounty.id);
    let state = bounty.derived_status.as_deref().unwrap_or(&bounty.status);
    let min_rank = bounty.min_rank(app.config.min_rank_default);

    let head = row![
        text(bounty.criteria.as_str()).size(14).width(Fill),
        text(commas(bounty.amount_sats))
            .size(15)
            .font(MONO)
            .color(theme::ACCENT_300),
        text("sats").size(11).color(theme::NEUTRAL_500),
    ]
    .spacing(6)
    .align_y(iced::Alignment::Center);

    let mut meta = row![
        chip(
            match state {
                "open" => Chip::Open,
                "fulfilled" => Chip::Done,
                _ => Chip::Muted,
            },
            state
        ),
        text(format!("min rank {min_rank}"))
            .size(11)
            .color(theme::NEUTRAL_500),
        text(short_id(&bounty.id))
            .size(11)
            .font(MONO)
            .color(theme::NEUTRAL_600),
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center);

    // Both payers racing the same claim is worth a badge, not a footnote.
    if bounty.server_auto_pay() {
        meta = meta.push(chip(Chip::Muted, "server pays too"));
    }
    meta = meta.push(Space::new().width(Fill));
    meta = meta.push(
        checkbox(armed)
            .label("auto-pay")
            .size(15)
            .text_size(11)
            .spacing(6)
            .style(theme::check_style)
            .on_toggle(move |on| Message::ToggleBounty(id.clone(), on)),
    );

    let mut card = column![head, meta].spacing(8);

    let listed: Vec<&str> = app
        .claims
        .get(&bounty.id)
        .into_iter()
        .flatten()
        .filter_map(|c| c.claim_address.as_deref())
        .collect();

    let mut views: Vec<ClaimView> = app
        .claims
        .get(&bounty.id)
        .into_iter()
        .flatten()
        .map(|claim| claim_view(app, claim))
        .collect();

    // The API hides claims below its own trust threshold, so anything the
    // relay showed us that the API left out is a gated claim. Say why.
    for (address, seen) in app.seen_claims.get(&bounty.id).into_iter().flatten() {
        if listed.contains(&address.as_str()) {
            continue;
        }
        views.push(seen_view(seen, min_rank));
    }

    if !views.is_empty() {
        card = card.push(rule::horizontal(1).style(theme::divider_rule));
        for view in views {
            card = card.push(claim_row(view));
        }
    }

    container(card)
        .padding([14, 16])
        .width(Fill)
        .style(theme::card)
        .into()
}

/// One claim, ready to draw: who asked, what they answered, and exactly what
/// the app did about it. A refusal always carries its reason — a silent drop
/// is the failure this app exists to remove.
struct ClaimView {
    who: String,
    answer: String,
    chip: Chip,
    label: String,
    /// The line under the chip, and whether it describes a problem.
    detail: Option<(String, bool)>,
}

fn claim_row<'a>(view: ClaimView) -> Element<'a, Message> {
    let mut state = column![chip(view.chip, view.label)].spacing(3);
    if let Some((detail, problem)) = view.detail {
        state = state.push(text(detail).size(11).color(if problem {
            theme::BAD_TEXT
        } else {
            theme::NEUTRAL_500
        }));
    }
    row![
        text(view.who)
            .size(12)
            .font(MONO)
            .color(theme::NEUTRAL_400)
            .width(W_WHO),
        text(view.answer)
            .size(12)
            .color(theme::NEUTRAL_300)
            .width(Fill),
        state,
    ]
    .spacing(10)
    .into()
}

fn claim_view(app: &App, claim: &crate::api::Claim) -> ClaimView {
    let who = short(&claim.event.pubkey);
    let answer = {
        let what = claim.event.content.trim();
        if what.is_empty() {
            String::new()
        } else {
            format!("\"{what}\"")
        }
    };
    let local = claim
        .claim_address
        .as_deref()
        .and_then(|address| app.ledger.lock().ok()?.get(address).cloned());

    match local {
        Some(record) => {
            let (chip, label) = state_chip(record.state);
            let rank = record.claimant_rank.map(|r| format!("rank {r}"));
            let detail = match (record.reason, record.preimage) {
                (Some(reason), _) => Some((with_rank(rank, reason), true)),
                (None, Some(preimage)) if record.state == PayState::Paid => Some((
                    with_rank(rank, format!("preimage {}", short(&preimage))),
                    false,
                )),
                _ => rank.map(|r| (r, false)),
            };
            ClaimView {
                who,
                answer,
                chip,
                label: label.to_string(),
                detail,
            }
        }
        None => {
            let status = claim.payment_status.as_deref().unwrap_or("unknown");
            let (chip, label) = match status {
                "paid" => (Chip::Ok, "paid"),
                "settled" => (Chip::Done, "settled"),
                "paid_unreceipted" => (Chip::Warn, "paid, unreceipted"),
                "failed" => (Chip::Bad, "failed"),
                "rejected" => (Chip::Bad, "rejected"),
                "blocked" => (Chip::Bad, "blocked"),
                "attempting" | "paying" => (Chip::Muted, "attempting"),
                "payable" => (Chip::Payable, "payable"),
                other => (Chip::Muted, other),
            };
            ClaimView {
                who,
                answer,
                chip,
                label: label.to_string(),
                detail: claim
                    .auto_payment
                    .as_ref()
                    .and_then(|p| p.reason.clone())
                    .map(|reason| (reason, true)),
            }
        }
    }
}

fn seen_view(seen: &crate::app::SeenClaim, min_rank: u64) -> ClaimView {
    let who = short(&seen.claimant);
    match seen.rank {
        Some(rank) if rank < min_rank => ClaimView {
            who,
            answer: String::new(),
            chip: Chip::Bad,
            label: "rejected".into(),
            detail: Some((
                format!("rank {rank} is below the minimum rank {min_rank}"),
                true,
            )),
        },
        Some(rank) => ClaimView {
            who,
            answer: String::new(),
            chip: Chip::Muted,
            label: "seen on relay".into(),
            detail: Some((format!("rank {rank} · not yet listed by the server"), false)),
        },
        None => ClaimView {
            who,
            answer: String::new(),
            chip: Chip::Muted,
            label: "checking rank".into(),
            detail: None,
        },
    }
}

fn state_chip(state: PayState) -> (Chip, &'static str) {
    match state {
        PayState::Due => (Chip::Payable, "payable"),
        PayState::Paying => (Chip::Muted, "paying"),
        PayState::Paid => (Chip::Ok, "paid"),
        PayState::ReceiptSeen => (Chip::Done, "settled"),
        PayState::Failed => (Chip::Bad, "failed"),
        PayState::Blocked => (Chip::Bad, "blocked"),
    }
}

fn with_rank(rank: Option<String>, tail: String) -> String {
    // ast-grep-ignore: match-option-verbose
    match rank {
        Some(rank) => format!("{rank} · {tail}"),
        None => tail,
    }
}

// --------------------------------------------------------------- payments

pub fn payments(app: &App) -> Element<'_, Message> {
    let records = app.ledger.lock().map(|l| l.records()).unwrap_or_default();

    let mut list = column![].spacing(8);
    if records.is_empty() {
        list = list.push(
            text("Nothing paid or refused yet.")
                .size(13)
                .color(theme::NEUTRAL_500),
        );
    }
    for record in records {
        let (kind, label) = state_chip(record.state);
        let mut state = column![chip(kind, label)].spacing(3);
        if let Some(reason) = record.reason {
            state = state.push(text(reason).size(11).color(theme::BAD_TEXT));
        } else if let Some(preimage) = record.preimage {
            state = state.push(
                text(format!("preimage {}", short(&preimage)))
                    .size(11)
                    .color(theme::NEUTRAL_500),
            );
        }
        list = list.push(
            row![
                text(hhmm_utc(record.updated_at))
                    .size(12)
                    .font(MONO)
                    .color(theme::NEUTRAL_500)
                    .width(W_TIME),
                text(short_id(&record.bounty_id))
                    .size(12)
                    .font(MONO)
                    .color(theme::NEUTRAL_300)
                    .width(Fill),
                text(short(&record.claimant_pubkey))
                    .size(12)
                    .font(MONO)
                    .color(theme::NEUTRAL_400)
                    .width(W_CLAIMANT),
                text(commas(record.amount_sats))
                    .size(12)
                    .font(MONO)
                    .color(theme::ACCENT_300)
                    .width(W_AMOUNT)
                    .align_x(iced::alignment::Horizontal::Right),
                state.width(W_STATE),
            ]
            .spacing(10),
        );
    }

    let header = row![
        column_head("TIME (UTC)", W_TIME),
        column_head("BOUNTY", Fill),
        column_head("CLAIMANT", W_CLAIMANT),
        column_head("AMOUNT", W_AMOUNT),
        column_head("STATE", W_STATE),
    ]
    .spacing(10);

    column![
        top_bar(Screen::Payments),
        text("Payments").size(15),
        header,
        rule::horizontal(1).style(theme::divider_rule),
        scrollable(list).height(Fill),
    ]
    .spacing(10)
    .padding(PAD)
    .into()
}

// ---------------------------------------------------------------- history

/// Every status message, newest first. The status line shows one at a time and
/// the interesting one is usually three messages ago, so this screen is where
/// "it said something and then it went away" gets answered. The log survives a
/// restart, so a crash is still readable afterwards.
pub fn history(app: &App) -> Element<'_, Message> {
    let mut list = column![].spacing(6);
    if app.events.is_empty() {
        list = list.push(
            text("Nothing logged yet.")
                .size(13)
                .color(theme::NEUTRAL_500),
        );
    }
    for (at, message) in app.events.iter().rev() {
        list = list.push(
            row![
                text(hhmmss_utc(*at))
                    .size(12)
                    .font(MONO)
                    .color(theme::NEUTRAL_500)
                    .width(W_TIME),
                text(message.as_str())
                    .size(12)
                    .color(theme::NEUTRAL_300)
                    .width(Fill),
            ]
            .spacing(10),
        );
    }

    let header = row![
        column_head("TIME (UTC)", W_TIME),
        column_head("EVENT", Fill)
    ]
    .spacing(10);

    column![
        top_bar(Screen::History),
        text("History").size(15),
        header,
        rule::horizontal(1).style(theme::divider_rule),
        scrollable(list).height(Fill),
        status_line(app),
    ]
    .spacing(10)
    .padding(PAD)
    .into()
}

fn column_head<'a>(label: &'a str, width: Length) -> Element<'a, Message> {
    text(label)
        .size(10)
        .font(MONO)
        .color(theme::NEUTRAL_600)
        .width(width)
        .into()
}

// ---------------------------------------------------------------- pieces

fn chip<'a>(kind: Chip, label: impl AsRef<str>) -> Element<'a, Message> {
    container(text(label.as_ref().to_uppercase()).size(10).font(MONO))
        .padding([2, 7])
        .style(theme::chip(kind))
        .into()
}

fn kicker<'a>(label: &'a str, color: iced::Color) -> Element<'a, Message> {
    text(label).size(10).font(MONO).color(color).into()
}

fn body_text<'a>(value: &'a str) -> Element<'a, Message> {
    text(value).size(13).color(theme::NEUTRAL_400).into()
}

/// The status line always carries the way to report it. A user who is stuck on
/// step 1 of onboarding is exactly the user who needs to send someone the
/// state, and they should not have to finish onboarding to do it.
fn status_line(app: &App) -> Element<'_, Message> {
    row![
        text(&app.status)
            .size(12)
            .color(theme::NEUTRAL_400)
            .width(Fill),
        ghost_sm("Copy report", Message::CopyReport),
        ghost_sm("Export bundle", Message::ExportBundle),
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center)
    .into()
}

fn primary<'a>(label: &'a str, message: Message) -> Element<'a, Message> {
    button(text(label).size(13))
        .padding([8, 14])
        .style(theme::btn_primary)
        .on_press(message)
        .into()
}

fn secondary<'a>(label: &'a str, message: Message) -> Element<'a, Message> {
    button(text(label).size(13))
        .padding([8, 14])
        .style(theme::btn_secondary)
        .on_press(message)
        .into()
}

fn primary_sm<'a>(label: &'a str, message: Message) -> Element<'a, Message> {
    button(text(label).size(12))
        .padding([6, 11])
        .style(theme::btn_primary)
        .on_press(message)
        .into()
}

fn secondary_sm<'a>(label: &'a str, message: Message) -> Element<'a, Message> {
    button(text(label).size(12))
        .padding([6, 11])
        .style(theme::btn_secondary)
        .on_press(message)
        .into()
}

fn ghost_sm<'a>(label: &'a str, message: Message) -> Element<'a, Message> {
    button(text(label).size(11))
        .padding([4, 8])
        .style(theme::btn_ghost)
        .on_press(message)
        .into()
}

// --------------------------------------------------------------- shaping

fn short(value: &str) -> String {
    if value.len() <= 12 {
        value.to_string()
    } else {
        format!("{}…", &value[..12])
    }
}

/// Bounty and claim ids are long enough to wrap a row. Nineteen characters
/// still tell two of them apart.
fn short_id(value: &str) -> String {
    if value.len() <= 19 {
        value.to_string()
    } else {
        format!("{}…", &value[..19])
    }
}

/// Money is read in groups of three or it is misread.
fn commas(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.char_indices() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// UTC wall clock from a unix timestamp. The app carries no date library, and
/// a payments table only needs the hour and the minute.
fn hhmm_utc(unix_seconds: i64) -> String {
    let within_day = unix_seconds.rem_euclid(86_400);
    format!("{:02}:{:02}", within_day / 3600, (within_day % 3600) / 60)
}

/// The same clock with seconds. An event log needs them: several messages can
/// land inside one minute, and their order is the whole story.
pub fn hhmmss_utc(unix_seconds: i64) -> String {
    format!(
        "{}:{:02}",
        hhmm_utc(unix_seconds),
        unix_seconds.rem_euclid(60)
    )
}

/// `YYYYMMDD-HHMMSS` in UTC, for a filename. Two exports a minute apart must
/// sort next to each other and not overwrite one another.
pub fn stamp_utc(unix_seconds: i64) -> String {
    let (year, month, day) = civil_from_days(unix_seconds.div_euclid(86_400));
    let within_day = unix_seconds.rem_euclid(86_400);
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        within_day / 3600,
        (within_day % 3600) / 60,
        within_day % 60,
    )
}

/// Days since 1970-01-01 to a proleptic Gregorian date. Howard Hinnant's
/// `civil_from_days`, transcribed. Ten lines of arithmetic is a smaller thing
/// to carry than a date library the app needs nowhere else.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    // Shift the epoch to 0000-03-01 so leap day lands at the end of the year.
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let march_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * march_month + 2) / 5 + 1;
    let month = if march_month < 10 {
        march_month + 3
    } else {
        march_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sats_are_grouped_in_threes() {
        assert_eq!(commas(0), "0");
        assert_eq!(commas(999), "999");
        assert_eq!(commas(21_847), "21,847");
        assert_eq!(commas(1_000_000), "1,000,000");
    }

    #[test]
    fn clock_reads_utc_from_a_unix_timestamp() {
        // 2026-08-01T16:13:00Z — the first proven wallet send.
        assert_eq!(hhmm_utc(1_785_600_780), "16:13");
        assert_eq!(hhmm_utc(0), "00:00");
        assert_eq!(hhmm_utc(86_399), "23:59");
    }

    #[test]
    fn the_export_filename_stamp_reads_as_a_utc_date_and_time() {
        // 2026-08-01T16:13:00Z — the first proven wallet send.
        assert_eq!(stamp_utc(1_785_600_780), "20260801-161300");
        assert_eq!(stamp_utc(0), "19700101-000000");
        // A leap day, and the last second before the next one.
        assert_eq!(stamp_utc(1_709_164_800), "20240229-000000");
        assert_eq!(stamp_utc(1_709_251_199), "20240229-235959");
    }
}
