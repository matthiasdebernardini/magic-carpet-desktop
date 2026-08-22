//! App state, message loop, and the relay subscription.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use iced::{Element, Subscription, Task};
use nostr_sdk::prelude::*;

use crate::api::{Api, Bounty, Claim};
use crate::config::Config;
use crate::ledger::{Ledger, PayState};
use crate::pay::NwcPayer;
use crate::secrets::{self, Secret};
use crate::watcher::{Attempt, PayContext};
use crate::{coinos, relay, ui};

/// How long a failed attempt rests before it is tried again. Every retry is a
/// fresh LNURL round trip and finishing one triggers another refresh, so with
/// no delay the app would hammer the claimant's server in a tight loop.
const RETRY_COOLDOWN_SECONDS: i64 = 15 * 60;

/// How many status messages the event log keeps. The status line shows one at
/// a time and the interesting one is usually three messages ago, so the log is
/// what makes a bug report describe the run instead of the last instant of it.
const EVENT_LOG_CAP: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Retry {
    Now,
    NotYet,
    Never,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnboardStep {
    Key,
    Wallet,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Onboarding(OnboardStep),
    Home,
    Payments,
    History,
}

#[derive(Debug, Clone)]
pub enum RelayEvent {
    Connected(Arc<Client>),
    Claim(Box<Event>),
    Receipt(Box<Event>),
    Down(String),
}

#[derive(Debug, Clone)]
pub enum Message {
    // The two secret-bearing payloads are `Secret`, not `String`. `Message`
    // derives Debug and iced can print messages when debugging, so a raw
    // String here would put an nsec in a log the first time anyone turned that
    // on.
    NsecInput(Secret),
    NwcInput(Secret),
    RankAuthorInput(String),
    PerPaymentInput(String),
    DailyInput(String),

    GenerateKey,
    SaveNsec,
    SaveNwc,
    CreateCoinosWallet,
    WalletCreated(Result<(Secret, String, String), String>),
    WriteLud16,
    Lud16Written(Result<(), String>),

    Relay(RelayEvent),
    RefreshBounties,
    BountiesLoaded(Result<Vec<Bounty>, String>),
    BountyLoaded(String, Result<Vec<Claim>, String>),
    CopyNpub,
    CopyReport,
    ExportBundle,
    RefreshBalance,
    BalanceLoaded(Option<u64>),

    ClaimRanked(String, String, u64),
    ToggleBounty(String, bool),
    ToggleKillSwitch(bool),
    SaveSettings,

    PayFinished(Attempt),
    ShowHome,
    ShowPayments,
    ShowHistory,
}

/// A kind-39999 the relay showed us. The API applies its own trust filter, so
/// a claim below the rank threshold appears here and nowhere else. Keeping it
/// is what turns a silent gate into a visible one.
#[derive(Debug, Clone)]
pub struct SeenClaim {
    pub claimant: String,
    pub rank: Option<u64>,
}

pub struct App {
    pub screen: Screen,
    pub config: Config,
    pub ledger: Arc<Mutex<Ledger>>,
    pub bounties: Vec<Bounty>,
    pub claims: HashMap<String, Vec<Claim>>,
    /// bounty id -> claim address -> what the relay showed.
    pub seen_claims: HashMap<String, BTreeMap<String, SeenClaim>>,
    pub balance_sats: Option<u64>,
    pub status: String,
    /// Every status message, oldest first, with the time it was set. Capped at
    /// [`EVENT_LOG_CAP`].
    pub events: VecDeque<(i64, String)>,

    pub nsec_input: Secret,
    pub nwc_input: Secret,
    pub rank_author_input: String,
    pub per_payment_input: String,
    pub daily_input: String,

    keys: Option<Keys>,
    nwc_uri: Option<Secret>,
    client: Option<Arc<Client>>,
    /// Claim addresses with a payment task in flight. Guards against the relay
    /// and an API refresh both firing on the same claim.
    in_flight: HashSet<String>,
}

impl App {
    pub fn new() -> (Self, Task<Message>) {
        let mut config = Config::load();
        let ledger = Ledger::load(&crate::config::data_dir());

        let keychain = secrets::store_available();
        let stored_nsec = secrets::load_nsec().ok().flatten();
        let stored_nwc = secrets::load_nwc_uri().ok().flatten();
        let keys = stored_nsec
            .as_ref()
            .and_then(|s| Keys::parse(s.expose()).ok());

        let screen = match (&keys, &stored_nwc) {
            (Some(_), Some(_)) => Screen::Home,
            (Some(_), None) => Screen::Onboarding(OnboardStep::Wallet),
            _ => Screen::Onboarding(OnboardStep::Key),
        };

        let status = keychain
            .err()
            .map(|e| format!("The OS keychain is not available: {e}"))
            .unwrap_or_default();

        // The key in the keychain is the source of truth for who we are. Derive
        // the npub from it rather than trusting whatever the config last wrote,
        // so the identity on screen always matches the key doing the signing.
        if let Some(keys) = &keys
            && let Ok(npub) = keys.public_key().to_bech32()
            && config.npub.as_deref() != Some(npub.as_str())
        {
            config.npub = Some(npub);
            let _ = config.save();
        }

        let mut app = Self {
            screen,
            rank_author_input: config.rank_author.clone(),
            per_payment_input: config.per_payment_limit_sats.to_string(),
            daily_input: config.daily_limit_sats.to_string(),
            config,
            ledger: Arc::new(Mutex::new(ledger)),
            bounties: Vec::new(),
            claims: HashMap::new(),
            seen_claims: HashMap::new(),
            balance_sats: None,
            status: String::new(),
            // Loaded before the first `note`, so a report written one second
            // after launch still describes the run that produced the bug.
            events: load_events(&events_path(), EVENT_LOG_CAP),
            nsec_input: Secret::empty(),
            nwc_input: Secret::empty(),
            keys,
            nwc_uri: stored_nwc,
            client: None,
            in_flight: HashSet::new(),
        };

        // A working keychain says nothing worth logging. A broken one is the
        // first line of the bug report.
        if !status.is_empty() {
            app.note(status);
        }

        let task = if app.screen == Screen::Home {
            // The balance needs its own round trip through the wallet, so
            // without this the home screen reads "balance unknown" until the
            // user thinks to press a button.
            Task::batch([app.refresh_bounties(), app.balance_task()])
        } else {
            Task::none()
        };
        (app, task)
    }

    pub fn title(&self) -> String {
        "Magic Carpet".to_string()
    }

    /// Say something. The status line shows the newest message; the log keeps
    /// the rest, so a report written after the fact still has the run in it.
    fn note(&mut self, message: impl Into<String>) {
        let message = message.into();
        let at = crate::watcher::now();
        // Tests drive note() directly; keep them out of the real log file.
        #[cfg(not(test))]
        append_event(&events_path(), at, &message);
        self.events.push_back((at, message.clone()));
        if self.events.len() > EVENT_LOG_CAP {
            self.events.pop_front();
        }
        self.status = message;
    }

    /// Everything a helper needs to answer "what is my app doing", written as
    /// a prompt so the user can paste it straight into a chat.
    ///
    /// SECURITY: nothing in here may touch a [`Secret`]. The nsec, the NWC URI
    /// and the wallet password are bearer credentials, and this text is built
    /// to be pasted to a stranger. There is no `expose()` call below and there
    /// must never be one.
    fn report(&self) -> String {
        use std::fmt::Write as _;

        let now = crate::watcher::now();
        let mut out = String::new();

        let _ = writeln!(
            out,
            "Here is the state of my Magic Carpet desktop app. Please help me with it.\n\n\
             ## App\n\
             - version: {}\n\
             - os: {} {}\n\
             - time (UTC): {} (unix {now})\n\
             - screen: {:?}",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            ui::hhmmss_utc(now),
            self.screen,
        );

        // Auto-pay is on by default now, so the exceptions are what a
        // "why is this not paying" report needs to name.
        let paused_bounties: Vec<String> = self
            .config
            .auto_pay_paused_bounties
            .iter()
            .map(|id| short8(id))
            .collect();
        let _ = writeln!(
            out,
            "\n## Identity & wallet\n\
             - npub: {}\n\
             - lightning address: {}\n\
             - balance: {}\n\
             - relay: {}\n\
             - api: {}\n\
             - rank author: {}\n\
             - armed (kill switch): {}\n\
             - limits: per payment {} sats, per day {} sats\n\
             - paused bounties: {} ({})",
            self.config.npub.as_deref().unwrap_or("none"),
            self.config.lightning_address.as_deref().unwrap_or("none"),
            self.balance_sats
                .map_or_else(|| "unknown".to_string(), |sats| format!("{sats} sats")),
            self.config.relay_url,
            self.config.api_base,
            or_none(&self.config.rank_author),
            self.config.auto_pay_enabled,
            self.config.per_payment_limit_sats,
            self.config.daily_limit_sats,
            paused_bounties.len(),
            or_none(&paused_bounties.join(", ")),
        );

        let _ = writeln!(out, "\n## Bounties ({})", self.bounties.len());
        for bounty in &self.bounties {
            let claims = self
                .claims
                .get(&bounty.id)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "- {} · {} · {} · claims {}",
                short8(&bounty.id),
                or_none(bounty.criteria.trim()),
                bounty.derived_status.as_deref().unwrap_or(&bounty.status),
                claims.len(),
            );
            for claim in claims {
                let _ = writeln!(
                    out,
                    "  - {} · {}{}",
                    short8(&claim.event.pubkey),
                    claim.payment_status.as_deref().unwrap_or("unknown"),
                    auto_payment_note(claim),
                );
            }
        }

        let records = self.ledger.lock().map(|l| l.records()).unwrap_or_default();
        let _ = writeln!(out, "\n## Ledger ({} records, last 50)", records.len());
        for record in records.iter().take(50) {
            let reason = record
                .reason
                .as_deref()
                .map(|reason| format!(" · {reason}"))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "- {} {} {} {} sats {}{reason}",
                ui::hhmmss_utc(record.updated_at),
                short8(&record.bounty_id),
                short8(&record.claimant_pubkey),
                record.amount_sats,
                record.state.label(),
            );
        }

        let _ = writeln!(out, "\n## Recent events (last {EVENT_LOG_CAP})");
        for (at, message) in &self.events {
            let _ = writeln!(out, "- {} {message}", ui::hhmmss_utc(*at));
        }

        out
    }

    /// The report plus the four files behind it, zipped into Downloads. The
    /// report is a summary and the summary is sometimes the wrong one; this is
    /// the raw material, small enough to attach to a chat message.
    ///
    /// SECURITY: same rule as [`Self::report`]. No [`Secret`] may enter this
    /// bundle, and the one file that is copied from disk verbatim — the config
    /// — goes through [`redact_json`] first.
    fn export_bundle(&self) -> Result<String, String> {
        use std::io::Write as _;

        let dir = directories::UserDirs::new()
            .and_then(|dirs| dirs.download_dir().map(std::path::Path::to_path_buf))
            .unwrap_or_else(crate::config::data_dir);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

        let who = self.config.npub.as_deref().map_or_else(
            || "noid".to_string(),
            |npub| short8(npub.trim_start_matches("npub1")),
        );
        let name = format!(
            "magic-carpet-{who}-{}.zip",
            ui::stamp_utc(crate::watcher::now())
        );
        let path = dir.join(&name);

        // Read every part before the file is created, so a failure leaves no
        // half-written zip behind for the user to mail out.
        let bounties = serde_json::to_string_pretty(&(&self.bounties, &self.claims))
            .map_err(|e| e.to_string())?;
        let parts: [(&str, Vec<u8>); 5] = [
            ("report.md", self.report().into_bytes()),
            (
                "events.log",
                std::fs::read(events_path()).unwrap_or_default(),
            ),
            (
                "payments.json",
                std::fs::read(crate::config::data_dir().join("payments.json")).unwrap_or_default(),
            ),
            ("config.json", redacted_config().into_bytes()),
            ("bounties.json", bounties.into_bytes()),
        ];

        let file = std::fs::File::create(&path).map_err(|e| e.to_string())?;
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (entry, body) in parts {
            zip.start_file(entry, options).map_err(|e| e.to_string())?;
            zip.write_all(&body).map_err(|e| e.to_string())?;
        }
        zip.finish().map_err(|e| e.to_string())?;
        Ok(path.display().to_string())
    }

    fn api(&self) -> Api {
        Api::new(&self.config.api_base)
    }

    fn refresh_bounties(&self) -> Task<Message> {
        let Some(keys) = &self.keys else {
            return Task::none();
        };
        let api = self.api();
        let issuer = keys.public_key().to_hex();
        Task::perform(
            async move {
                api.bounties_by_issuer(&issuer)
                    .await
                    .map_err(|e| e.to_string())
            },
            Message::BountiesLoaded,
        )
    }

    fn refresh_bounty(&self, bounty_id: String) -> Task<Message> {
        let api = self.api();
        Task::perform(
            async move {
                let id = bounty_id.clone();
                let result = api
                    .bounty(&id)
                    .await
                    .map(|d| d.claims)
                    .map_err(|e| e.to_string());
                (bounty_id, result)
            },
            |(id, result)| Message::BountyLoaded(id, result),
        )
    }

    /// Look at every claim we know about and start paying the ones that clear
    /// the opt-in gates. The remaining guardrails live in the payment task, so
    /// the reasons a claim was refused end up in the ledger either way.
    fn dispatch_payments(&mut self) -> Task<Message> {
        let (Some(keys), Some(nwc_uri), Some(client)) =
            (self.keys.clone(), self.nwc_uri.clone(), self.client.clone())
        else {
            return Task::none();
        };
        if !self.config.auto_pay_enabled {
            return Task::none();
        }
        let rank_author = PublicKey::from_hex(&self.config.rank_author).ok();
        let own_pubkey = keys.public_key().to_hex();
        let now = crate::watcher::now();
        let mut refused_bounties: Vec<String> = Vec::new();

        // Decide first, mutate second. Marking a claim in flight while still
        // iterating the bounty list would borrow `self` two ways at once.
        let mut due: Vec<(Bounty, String, String, String, u64)> = Vec::new();
        for bounty in &self.bounties {
            if !self.config.auto_pay_on(&bounty.id) || !bounty.is_open() {
                continue;
            }
            // The issuer field arrives from the server. Paying out on a bounty
            // that is not ours would be spending our sats on someone else's
            // obligation, so it is checked here rather than trusted.
            if !bounty.issuer_pubkey.eq_ignore_ascii_case(&own_pubkey) {
                refused_bounties.push(bounty.id.clone());
                continue;
            }
            let payable = self
                .claims
                .get(&bounty.id)
                .into_iter()
                .flatten()
                .filter(|c| c.is_payable() && !c.already_handled());
            for claim in payable {
                let Some(address) = claim.effective_address() else {
                    continue;
                };
                if self.in_flight.contains(&address) {
                    continue;
                }
                // A poisoned ledger mutex means we cannot prove this claim is
                // unpaid, so we do not pay it.
                let verdict = self
                    .ledger
                    .lock()
                    .map(|l| l.get(&address).map(|r| (r.state, r.updated_at)))
                    .map(|found| match found {
                        // Spent: the sats may already be gone.
                        Some((state, _)) if state.spent() => Retry::Never,
                        // A guardrail said no. Nothing about re-asking every
                        // refresh changes the answer.
                        Some((PayState::Blocked, _)) => Retry::Never,
                        // A real failure can be transient, but each attempt is
                        // a full LNURL round trip and PayFinished triggers
                        // another refresh, so without a cooldown this spins.
                        Some((PayState::Failed, at)) if now - at < RETRY_COOLDOWN_SECONDS => {
                            Retry::NotYet
                        }
                        _ => Retry::Now,
                    })
                    .unwrap_or(Retry::Never);
                if verdict != Retry::Now {
                    continue;
                }
                due.push((
                    bounty.clone(),
                    claim.event.id.clone(),
                    address,
                    claim.event.pubkey.clone(),
                    claim.payment_amount_sats.unwrap_or(bounty.amount_sats),
                ));
            }
        }

        if let Some(id) = refused_bounties.first() {
            self.note(format!(
                "Bounty {id} is not issued by this npub, so it is not paid."
            ));
        }

        let mut tasks = Vec::new();
        for (bounty, event_id, address, claimant, amount) in due {
            self.in_flight.insert(address.clone());
            let ctx = Arc::new(PayContext {
                api: self.api(),
                keys: keys.clone(),
                nwc_uri: nwc_uri.clone(),
                client: client.clone(),
                rank_author,
                zap_relays: self.config.effective_zap_relays(),
                min_rank_default: self.config.min_rank_default,
                per_payment_limit_sats: self.config.per_payment_limit_sats,
                daily_limit_sats: self.config.daily_limit_sats,
            });
            let ledger = self.ledger.clone();
            tasks.push(Task::perform(
                crate::watcher::pay_claim(ctx, ledger, bounty, event_id, address, claimant, amount),
                Message::PayFinished,
            ));
        }
        Task::batch(tasks)
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::NsecInput(v) => self.nsec_input = v,
            Message::NwcInput(v) => self.nwc_input = v,
            Message::RankAuthorInput(v) => self.rank_author_input = v,
            Message::PerPaymentInput(v) => self.per_payment_input = v,
            Message::DailyInput(v) => self.daily_input = v,

            Message::GenerateKey => {
                let keys = Keys::generate();
                self.nsec_input = Secret::empty();
                return self.adopt_keys(keys);
            }
            Message::SaveNsec => {
                match Keys::parse(self.nsec_input.expose().trim()) {
                    Ok(keys) => {
                        self.nsec_input = Secret::empty();
                        return self.adopt_keys(keys);
                    }
                    // The input itself is never echoed back into the message.
                    Err(_) => self.note("That is not a valid nsec or hex secret key."),
                }
            }
            Message::SaveNwc => {
                let uri = Secret::new(self.nwc_input.expose().trim());
                self.nwc_input = Secret::empty();
                match NwcPayer::connect(&uri) {
                    Ok(_) => {
                        let address = NwcPayer::lightning_address(&uri);
                        if let Err(e) = secrets::store_nwc_uri(&uri) {
                            self.note(format!("Could not save to the keychain: {e}"));
                        } else {
                            self.nwc_uri = Some(uri);
                            self.config.lightning_address = address;
                            let _ = self.config.save();
                            self.screen = Screen::Home;
                            self.note("Wallet connected.");
                            return Task::batch([self.refresh_bounties(), self.balance_task()]);
                        }
                    }
                    Err(e) => self.note(e.to_string()),
                }
            }
            Message::CreateCoinosWallet => {
                self.note("Opening a Coinos wallet…");
                let username = coinos::suggest_username();
                let password = coinos::generate_password();
                // Keep the login before the network call: a signup that
                // succeeds and then fails to report back would otherwise leave
                // an account nobody can reach.
                if let Err(e) = secrets::store_wallet_login(&username, &password) {
                    self.note(format!("Could not save to the keychain: {e}"));
                    return Task::none();
                }
                return Task::perform(
                    async move {
                        match coinos::create_wallet(&username, &password).await {
                            Ok(w) => Ok((w.nwc_uri, w.username, w.lightning_address)),
                            Err(e) => {
                                // Only a definite refusal proves no account was
                                // created. A transport error leaves it unknown,
                                // and that unknown case is exactly why the login
                                // is written before the call — so it stays.
                                // ponytail: no retry or reconciliation pass.
                                if e.account_definitely_not_created() {
                                    let _ = secrets::forget_wallet_login();
                                }
                                Err(e.to_string())
                            }
                        }
                    },
                    Message::WalletCreated,
                );
            }
            Message::WalletCreated(Ok((uri, username, address))) => {
                if let Err(e) = secrets::store_nwc_uri(&uri) {
                    self.note(format!("Could not save to the keychain: {e}"));
                } else {
                    self.nwc_uri = Some(uri);
                    self.config.lightning_address = Some(address.clone());
                    self.config.wallet_username = Some(username.clone());
                    let _ = self.config.save();
                    self.screen = Screen::Home;
                    self.note(format!(
                        "Wallet ready at {address}. Your Coinos username is {username}; \
                         the password is in your keychain under \"coinos-login\". \
                         Save both somewhere else before you fund it."
                    ));
                    return Task::batch([self.refresh_bounties(), self.balance_task()]);
                }
            }
            Message::WalletCreated(Err(e)) => self.note(e),

            Message::WriteLud16 => {
                let (Some(keys), Some(client), Some(address)) = (
                    self.keys.clone(),
                    self.client.clone(),
                    self.config.lightning_address.clone(),
                ) else {
                    self.note("Connect a wallet and wait for the relay first.");
                    return Task::none();
                };
                self.note("Updating your profile…");
                let relays = self.config.effective_zap_relays();
                return Task::perform(
                    async move {
                        relay::publish_lud16(&client, &keys, &address, &relays)
                            .await
                            .map_err(|e| e.to_string())
                    },
                    Message::Lud16Written,
                );
            }
            Message::Lud16Written(Ok(())) => {
                self.note("Your profile now carries your lightning address.")
            }
            Message::Lud16Written(Err(e)) => self.note(format!("Profile update failed: {e}")),

            Message::Relay(RelayEvent::Connected(client)) => {
                self.client = Some(client);
                self.note("Watching the relay.");
                // Bounty state usually lands before the socket is up, and
                // dispatch_payments does nothing without a client. Without this
                // a claim made while the app was closed sits until someone
                // presses Refresh.
                return self.dispatch_payments();
            }
            Message::Relay(RelayEvent::Down(reason)) => {
                self.client = None;
                self.note(format!("Relay connection lost: {reason}"));
            }
            Message::Relay(RelayEvent::Claim(event)) => {
                let (Some(coordinate), Some(address)) = (
                    relay::claim_coordinate(&event),
                    relay::claim_address(&event),
                ) else {
                    return Task::none();
                };
                let hit = self
                    .bounties
                    .iter()
                    .find(|b| b.list_coordinate == coordinate)
                    .cloned();
                let Some(bounty) = hit else {
                    // A claim on a coordinate we do not know means a bounty we
                    // have not loaded.
                    return self.refresh_bounties();
                };

                // The relay sees every claim. The API hides the ones below the
                // trust threshold, so this is the only place a rank-0 claim can
                // be noticed at all. Record it, then rank it.
                self.seen_claims
                    .entry(bounty.id.clone())
                    .or_default()
                    .insert(
                        address.clone(),
                        SeenClaim {
                            claimant: event.pubkey.to_hex(),
                            rank: None,
                        },
                    );
                self.note(format!("New claim on bounty {}.", bounty.id));

                let mut tasks = vec![self.refresh_bounty(bounty.id.clone())];
                if let (Some(client), Ok(rank_author), Ok(claimant)) = (
                    self.client.clone(),
                    PublicKey::from_hex(&self.config.rank_author),
                    PublicKey::from_hex(&event.pubkey.to_hex()),
                ) {
                    let bounty_id = bounty.id.clone();
                    tasks.push(Task::perform(
                        async move {
                            let rank = relay::fetch_rank(&client, &rank_author, &claimant).await;
                            (bounty_id, address, rank.unwrap_or(0))
                        },
                        |(bounty_id, address, rank)| Message::ClaimRanked(bounty_id, address, rank),
                    ));
                }
                return Task::batch(tasks);
            }
            Message::ClaimRanked(bounty_id, address, rank) => {
                let min_rank = self
                    .bounties
                    .iter()
                    .find(|b| b.id == bounty_id)
                    .map(|b| b.min_rank(self.config.min_rank_default))
                    .unwrap_or(self.config.min_rank_default);
                // The refusal is worded here but said afterwards: `seen` holds
                // a mutable borrow of `self` that `note` would collide with.
                let mut refusal = None;
                if let Some(seen) = self
                    .seen_claims
                    .get_mut(&bounty_id)
                    .and_then(|m| m.get_mut(&address))
                {
                    seen.rank = Some(rank);
                    if rank < min_rank {
                        refusal = Some(format!(
                            "Claim by {}… — rank {rank}, below this bounty's minimum of {min_rank}, not paying.",
                            &seen.claimant[..seen.claimant.len().min(12)]
                        ));
                    }
                }
                if let Some(message) = refusal {
                    self.note(message);
                }
            }
            Message::Relay(RelayEvent::Receipt(event)) => {
                return self.note_receipt(&event);
            }

            Message::RefreshBounties => return self.refresh_bounties(),
            Message::BountiesLoaded(Ok(bounties)) => {
                self.bounties = bounties;
                let tasks: Vec<Task<Message>> = self
                    .bounties
                    .iter()
                    .map(|b| self.refresh_bounty(b.id.clone()))
                    .collect();
                return Task::batch(tasks);
            }
            Message::BountiesLoaded(Err(e)) => self.note(format!("Could not load bounties: {e}")),
            Message::BountyLoaded(id, Ok(claims)) => {
                self.claims.insert(id, claims);
                return self.dispatch_payments();
            }
            Message::BountyLoaded(id, Err(e)) => {
                self.note(format!("Could not load bounty {id}: {e}"))
            }

            Message::CopyNpub => {
                let Some(npub) = self.config.npub.clone() else {
                    return Task::none();
                };
                self.note("npub copied.");
                return iced::clipboard::write(npub);
            }
            Message::CopyReport => {
                let report = self.report();
                self.note("Report copied. Paste it to Matthias.");
                return iced::clipboard::write(report);
            }
            Message::ExportBundle => match self.export_bundle() {
                Ok(path) => {
                    self.note(format!("Bundle saved to {path}"));
                    // The path is the whole point of the message and it is far
                    // too long to retype, so it goes to the clipboard too.
                    return iced::clipboard::write(path);
                }
                Err(e) => self.note(format!("Could not export: {e}")),
            },
            Message::RefreshBalance => return self.balance_task(),
            Message::BalanceLoaded(sats) => self.balance_sats = sats,

            Message::ToggleBounty(id, on) => {
                self.config.toggle_bounty(&id, on);
                let _ = self.config.save();
                return self.dispatch_payments();
            }
            Message::ToggleKillSwitch(on) => {
                self.config.auto_pay_enabled = on;
                let _ = self.config.save();
                if on && let Ok(mut l) = self.ledger.lock() {
                    let _ = l.clear_blocked();
                }
                self.note(if on {
                    "Auto-pay armed."
                } else {
                    "Auto-pay halted. Nothing will be paid."
                });
                return self.dispatch_payments();
            }
            Message::SaveSettings => {
                if let Ok(v) = self.per_payment_input.trim().parse::<u64>() {
                    self.config.per_payment_limit_sats = v;
                }
                if let Ok(v) = self.daily_input.trim().parse::<u64>() {
                    self.config.daily_limit_sats = v;
                }
                let author = self.rank_author_input.trim().to_lowercase();
                if author.is_empty() || PublicKey::from_hex(&author).is_ok() {
                    self.config.rank_author = author;
                } else {
                    self.note("The rank author must be 64 hex characters.");
                    return Task::none();
                }
                let _ = self.config.save();
                // The settings just changed, so every earlier refusal was
                // decided under rules that no longer apply.
                if let Ok(mut l) = self.ledger.lock() {
                    let _ = l.clear_blocked();
                }
                self.note("Settings saved.");
                return self.dispatch_payments();
            }

            Message::PayFinished(attempt) => {
                self.in_flight.remove(&attempt.claim_address);
                self.note(format!("{}: {}", attempt.state.label(), attempt.detail));
                return self.refresh_bounty(attempt.bounty_id);
            }

            Message::ShowHome => self.screen = Screen::Home,
            Message::ShowPayments => self.screen = Screen::Payments,
            Message::ShowHistory => self.screen = Screen::History,
        }
        Task::none()
    }

    fn adopt_keys(&mut self, keys: Keys) -> Task<Message> {
        let nsec = match keys.secret_key().to_bech32() {
            Ok(v) => Secret::new(v),
            Err(e) => {
                self.note(format!("Could not encode the key: {e}"));
                return Task::none();
            }
        };
        if let Err(e) = secrets::store_nsec(&nsec) {
            self.note(format!("Could not save to the keychain: {e}"));
            return Task::none();
        }
        let npub = keys.public_key().to_bech32().unwrap_or_default();
        self.config.npub = Some(npub.clone());
        let _ = self.config.save();
        self.keys = Some(keys);
        self.screen = if self.nwc_uri.is_some() {
            Screen::Home
        } else {
            Screen::Onboarding(OnboardStep::Wallet)
        };
        self.note(format!(
            "Your npub is {npub}. Send it to whoever vouches for you."
        ));
        self.refresh_bounties()
    }

    fn balance_task(&self) -> Task<Message> {
        let Some(uri) = self.nwc_uri.clone() else {
            return Task::none();
        };
        Task::perform(
            async move {
                match NwcPayer::connect(&uri) {
                    Ok(payer) => payer.balance_sats().await.ok(),
                    Err(_) => None,
                }
            },
            Message::BalanceLoaded,
        )
    }

    /// A receipt only decorates a record that is already paid. It never
    /// settles anything on its own and never moves a record backwards.
    fn note_receipt(&mut self, receipt: &Event) -> Task<Message> {
        let referenced: BTreeSet<String> = receipt
            .tags
            .iter()
            .map(|t| t.as_slice())
            .filter(|t| t.first().map(String::as_str) == Some("e"))
            .filter_map(|t| t.get(1).cloned())
            .collect();
        if referenced.is_empty() {
            return Task::none();
        }
        let handle = self.ledger.clone();
        let Ok(mut ledger) = handle.lock() else {
            return Task::none();
        };
        let hits: Vec<String> = ledger
            .records()
            .into_iter()
            .filter(|r| r.state == PayState::Paid && referenced.contains(&r.claim_event_id))
            .map(|r| r.claim_address)
            .collect();
        for address in &hits {
            let _ = ledger.set_state(
                address,
                PayState::ReceiptSeen,
                crate::watcher::now(),
                |_| {},
            );
        }
        drop(ledger);
        if !hits.is_empty() {
            self.note("Zap receipt seen.");
        }
        Task::none()
    }

    pub fn view(&self) -> Element<'_, Message> {
        match self.screen {
            Screen::Onboarding(step) => ui::onboarding(self, step),
            Screen::Home => ui::home(self),
            Screen::Payments => ui::payments(self),
            Screen::History => ui::history(self),
        }
    }

    /// One persistent websocket. Restarting it is how the app reacts to a new
    /// bounty coordinate or a new paid claim to watch a receipt for.
    ///
    /// ponytail: the whole socket restarts when either list changes, so a
    /// payment costs one reconnect. Fix by pushing filter changes down the
    /// existing connection instead of rebuilding the subscription key.
    pub fn subscription(&self) -> Subscription<Message> {
        if self.keys.is_none() {
            return Subscription::none();
        }
        let coordinates: Vec<String> = self
            .bounties
            .iter()
            .map(|b| b.list_coordinate.clone())
            .collect();
        let paid_claims: Vec<String> = self
            .ledger
            .lock()
            .map(|l| {
                l.records()
                    .into_iter()
                    .filter(|r| r.state == PayState::Paid)
                    .map(|r| r.claim_event_id)
                    .collect()
            })
            .unwrap_or_default();

        Subscription::run_with(
            WatchKey {
                relay_url: self.config.relay_url.clone(),
                coordinates,
                paid_claims,
            },
            watch,
        )
        .map(Message::Relay)
    }
}

/// The event log on disk. One line per message, never rotated: a run's worth
/// of status lines is a few kilobytes.
fn events_path() -> std::path::PathBuf {
    crate::config::data_dir().join("events.log")
}

/// Append `<unix> <message>`. Opened per call rather than held, so the file is
/// complete on disk the instant the app crashes — which is the run the log was
/// written for. Every failure is swallowed: a log that cannot be written must
/// never be the reason the app stops.
fn append_event(path: &std::path::Path, at: i64, message: &str) {
    use std::io::Write as _;

    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let Ok(mut file) = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
    else {
        return;
    };
    // One event is one line. A message that wrapped would read back as two.
    let _ = writeln!(file, "{at} {}", message.replace('\n', " "));
}

/// The last `limit` lines of the log, oldest first — the same order and shape
/// `App::events` keeps in memory.
fn load_events(path: &std::path::Path, limit: usize) -> VecDeque<(i64, String)> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return VecDeque::new();
    };
    let lines: Vec<&str> = raw.lines().filter(|line| !line.trim().is_empty()).collect();
    lines
        .iter()
        .skip(lines.len().saturating_sub(limit))
        .map(|line| parse_event_line(line))
        .collect()
}

/// A line the app did not write, or one from a future format, is kept with an
/// unknown time rather than dropped. History is worth more than tidiness.
fn parse_event_line(line: &str) -> (i64, String) {
    line.split_once(' ').map_or_else(
        || (0, line.to_string()),
        |(at, message)| (at.parse().unwrap_or_default(), message.to_string()),
    )
}

/// Field names whose value could be a bearer credential. The config is not
/// supposed to hold any of these — secrets live in the OS keychain — and the
/// test below asserts that. The redactor exists so the day someone adds one,
/// the bundle does not quietly start mailing it out.
const SECRET_FIELD_MARKERS: [&str; 6] = ["nsec", "nwc", "secret", "password", "token", "login"];

/// Drop every field whose name reads like a credential, at any depth.
fn redact_json(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(fields) => {
            fields.retain(|name, _| !reads_like_a_secret(name));
            for field in fields.values_mut() {
                redact_json(field);
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(redact_json),
        _ => {}
    }
}

fn reads_like_a_secret(name: &str) -> bool {
    let name = name.to_lowercase();
    SECRET_FIELD_MARKERS
        .iter()
        .any(|marker| name.contains(marker))
}

/// The config file as it sits on disk, minus anything that reads like a
/// credential. An unreadable or unparseable config yields an empty entry — the
/// bundle is still worth sending without it.
fn redacted_config() -> String {
    let Ok(raw) = std::fs::read_to_string(crate::config::config_path()) else {
        return String::new();
    };
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return String::new();
    };
    redact_json(&mut value);
    serde_json::to_string_pretty(&value).unwrap_or_default()
}

/// Eight hex characters tell two ids apart and keep a report line readable.
fn short8(value: &str) -> String {
    value.chars().take(8).collect()
}

/// Report lines say "none" rather than trailing off into whitespace.
fn or_none(value: &str) -> &str {
    if value.is_empty() { "none" } else { value }
}

/// The server's own view of a claim, when it has one.
fn auto_payment_note(claim: &Claim) -> String {
    let Some(row) = &claim.auto_payment else {
        return String::new();
    };
    let state = row.state.as_deref().unwrap_or("unknown");
    // ast-grep-ignore: match-option-verbose
    match row.reason.as_deref() {
        Some(reason) => format!(" · auto-pay {state} · {reason}"),
        None => format!(" · auto-pay {state}"),
    }
}

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
struct WatchKey {
    relay_url: String,
    coordinates: Vec<String>,
    paid_claims: Vec<String>,
}

/// The watcher stream. It owns the relay connection and hands the client back
/// on the first item, so the rest of the app reuses one socket.
// `use<>` keeps the returned stream free of the argument's lifetime; the key
// is cloned inside, so nothing is actually borrowed.
fn watch(key: &WatchKey) -> impl futures::Stream<Item = RelayEvent> + use<> {
    let key = key.clone();
    iced::stream::channel(64, async move |mut output| {
        use futures::SinkExt;

        let client = match relay::connect(std::slice::from_ref(&key.relay_url)).await {
            Ok(c) => Arc::new(c),
            Err(e) => {
                let _ = output.send(RelayEvent::Down(e.to_string())).await;
                return;
            }
        };
        let _ = output.send(RelayEvent::Connected(client.clone())).await;

        // A day of history is enough to catch anything missed while closed,
        // without pulling the whole relay down on every launch.
        let since = Timestamp::now() - std::time::Duration::from_secs(24 * 60 * 60);
        if let Err(e) = relay::subscribe_claims(&client, &key.coordinates, since).await {
            let _ = output.send(RelayEvent::Down(e.to_string())).await;
        }
        if !key.paid_claims.is_empty() {
            let filter = Filter::new().kind(Kind::ZapReceipt).custom_tags(
                SingleLetterTag::LOWERCASE_E,
                key.paid_claims.iter().cloned(),
            );
            let _ = client.subscribe(filter).await;
        }

        let mut notifications = client.notifications();
        while let Some(notification) = notifications.next().await {
            match notification {
                ClientNotification::Event { event, .. } => {
                    // Compare the wire number, not the enum: whether a kind gets
                    // a named variant is a detail of the nostr crate.
                    let message = match event.kind.as_u16() {
                        relay::CLAIM_KIND => RelayEvent::Claim(event),
                        relay::RECEIPT_KIND => RelayEvent::Receipt(event),
                        _ => continue,
                    };
                    if output.send(message).await.is_err() {
                        return;
                    }
                }
                ClientNotification::Shutdown => {
                    let _ = output.send(RelayEvent::Down("shutdown".into())).await;
                    return;
                }
                ClientNotification::Message { .. } => {}
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAKE_NSEC: &str = "nsec1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqsl8ef4x";
    const FAKE_NWC: &str = "nostr+walletconnect://ab?relay=wss://r&secret=deadbeefcafe";

    /// An app mid-onboarding, with both secret inputs half typed in. Built by
    /// hand so the test never touches the OS keychain.
    fn app_holding_secrets() -> App {
        App {
            screen: Screen::Home,
            config: Config::default(),
            ledger: Arc::new(Mutex::new(Ledger::load(
                &std::env::temp_dir().join("magic-carpet-desktop-tests-absent"),
            ))),
            bounties: Vec::new(),
            claims: HashMap::new(),
            seen_claims: HashMap::new(),
            balance_sats: Some(4_094),
            status: String::new(),
            events: VecDeque::new(),
            nsec_input: Secret::new(FAKE_NSEC),
            nwc_input: Secret::new(FAKE_NWC),
            rank_author_input: String::new(),
            per_payment_input: "1000".into(),
            daily_input: "5000".into(),
            keys: None,
            nwc_uri: Some(Secret::new(FAKE_NWC)),
            client: None,
            in_flight: HashSet::new(),
        }
    }

    #[test]
    fn the_report_describes_the_run_and_carries_no_secret() {
        let mut app = app_holding_secrets();
        app.note("Watching the relay.");
        let report = app.report();

        assert!(report.contains("## Recent events"), "{report}");
        assert!(report.contains("Watching the relay."), "{report}");
        assert!(report.contains("## Ledger"), "{report}");
        assert!(report.contains("4094 sats"), "{report}");

        // This text gets pasted into someone else's chat window.
        assert!(!report.contains(FAKE_NSEC), "leaked the nsec: {report}");
        assert!(
            !report.contains(FAKE_NWC),
            "leaked the wallet URI: {report}"
        );
        assert!(!report.contains("nsec1"), "leaked an nsec: {report}");
        assert!(!report.contains("secret="), "leaked a wallet URI: {report}");
        assert!(
            !report.contains("deadbeef"),
            "leaked a wallet URI: {report}"
        );
    }

    #[test]
    fn the_event_log_keeps_the_newest_messages_and_drops_the_rest() {
        let mut app = app_holding_secrets();
        for n in 0..EVENT_LOG_CAP + 10 {
            app.note(format!("message {n}"));
        }
        assert_eq!(app.events.len(), EVENT_LOG_CAP);
        assert_eq!(app.events.front().unwrap().1, "message 10");
        assert_eq!(app.status, format!("message {}", EVENT_LOG_CAP + 9));
    }

    /// A directory of its own per call, so the tests never race each other and
    /// never touch the real data dir.
    fn scratch_log(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "magic-carpet-desktop-{name}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("events.log");
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn the_event_log_survives_a_restart() {
        let path = scratch_log("roundtrip");
        append_event(&path, 1_785_600_780, "Watching the relay.");
        append_event(&path, 1_785_600_781, "Paid 100 sats.\nsecond line");

        let events = load_events(&path, EVENT_LOG_CAP);
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0],
            (1_785_600_780, "Watching the relay.".to_string())
        );
        assert_eq!(
            events[1],
            (1_785_600_781, "Paid 100 sats. second line".to_string()),
            "a wrapped message must read back as one event"
        );
    }

    #[test]
    fn loading_the_log_keeps_the_newest_lines_and_survives_a_junk_line() {
        let path = scratch_log("tail");
        for n in 0..EVENT_LOG_CAP + 10 {
            append_event(&path, i64::try_from(n).unwrap(), &format!("message {n}"));
        }
        let events = load_events(&path, EVENT_LOG_CAP);
        assert_eq!(events.len(), EVENT_LOG_CAP);
        assert_eq!(events.front().unwrap().1, "message 10");

        // A line from a format this build does not know is kept, not dropped.
        assert_eq!(parse_event_line("garbage"), (0, "garbage".to_string()));
    }

    #[test]
    fn a_log_that_cannot_be_written_is_not_an_error() {
        // The path is a directory, so every open fails. `note` must still work.
        let dir = std::env::temp_dir().join(format!(
            "magic-carpet-desktop-unwritable-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        append_event(&dir, 1, "this cannot be written anywhere");
        assert!(load_events(&dir, EVENT_LOG_CAP).is_empty());
    }

    #[test]
    fn the_bundle_redacts_anything_that_reads_like_a_credential() {
        let mut planted: serde_json::Value = serde_json::from_str(
            r#"{
                "relay_url": "wss://magic-carpet.brainstorm.world/relay",
                "nwc_uri": "nostr+walletconnect://ab?relay=wss://r&secret=deadbeefcafe",
                "npub": "npub1su7gycf",
                "wallet": {"walletPassword": "hunter2", "username": "carpetab12cd"},
                "sessions": [{"apiToken": "t0ps3cret"}]
            }"#,
        )
        .unwrap();
        redact_json(&mut planted);
        let printed = serde_json::to_string(&planted).unwrap();

        assert!(!printed.contains("nwc_uri"), "{printed}");
        assert!(!printed.contains("deadbeef"), "{printed}");
        assert!(!printed.contains("hunter2"), "{printed}");
        assert!(!printed.contains("t0ps3cret"), "{printed}");
        // The non-secret half of the file must survive; a bundle of nothing
        // helps nobody.
        assert!(printed.contains("relay_url"), "{printed}");
        assert!(printed.contains("npub1su7gycf"), "{printed}");
        assert!(printed.contains("carpetab12cd"), "{printed}");
    }

    #[test]
    fn the_real_config_carries_nothing_the_redactor_has_to_remove() {
        // Secrets live in the OS keychain, and this asserts it rather than
        // trusting it. A new config field named like a credential fails here.
        let mut config = serde_json::to_value(Config::default()).unwrap();
        let before = config.clone();
        redact_json(&mut config);
        assert_eq!(config, before, "a config field now reads like a secret");
    }

    #[test]
    fn no_message_can_carry_a_secret_into_a_log() {
        // iced can print messages when its debug features are on, so anything
        // that reaches `Message` has to survive `{:?}` without leaking.
        let nsec = "nsec1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqsl8ef4x";
        let uri = "nostr+walletconnect://ab?relay=wss://r&secret=deadbeefcafe";
        for message in [
            Message::NsecInput(Secret::new(nsec)),
            Message::NwcInput(Secret::new(uri)),
            Message::WalletCreated(Ok((
                Secret::new(uri),
                "carpetab12cd".into(),
                "a@coinos.io".into(),
            ))),
        ] {
            let printed = format!("{message:?}");
            assert!(!printed.contains("nsec1"), "leaked an nsec: {printed}");
            assert!(
                !printed.contains("secret="),
                "leaked a wallet URI: {printed}"
            );
            assert!(
                !printed.contains("deadbeef"),
                "leaked a wallet URI: {printed}"
            );
        }
    }
}
