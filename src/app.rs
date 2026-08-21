//! App state, message loop, and the relay subscription.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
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
    RefreshBalance,
    BalanceLoaded(Option<u64>),

    ClaimRanked(String, String, u64),
    ToggleBounty(String, bool),
    ToggleKillSwitch(bool),
    SaveSettings,

    PayFinished(Attempt),
    ShowHome,
    ShowPayments,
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

        let app = Self {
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
            status,
            nsec_input: Secret::empty(),
            nwc_input: Secret::empty(),
            keys,
            nwc_uri: stored_nwc,
            client: None,
            in_flight: HashSet::new(),
        };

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
                let Some(address) = claim.claim_address.clone() else {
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
            self.status = format!("Bounty {id} is not issued by this npub, so it is not paid.");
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
                    Err(_) => self.status = "That is not a valid nsec or hex secret key.".into(),
                }
            }
            Message::SaveNwc => {
                let uri = Secret::new(self.nwc_input.expose().trim());
                self.nwc_input = Secret::empty();
                match NwcPayer::connect(&uri) {
                    Ok(_) => {
                        let address = NwcPayer::lightning_address(&uri);
                        if let Err(e) = secrets::store_nwc_uri(&uri) {
                            self.status = format!("Could not save to the keychain: {e}");
                        } else {
                            self.nwc_uri = Some(uri);
                            self.config.lightning_address = address;
                            let _ = self.config.save();
                            self.screen = Screen::Home;
                            self.status = "Wallet connected.".into();
                            return Task::batch([self.refresh_bounties(), self.balance_task()]);
                        }
                    }
                    Err(e) => self.status = e.to_string(),
                }
            }
            Message::CreateCoinosWallet => {
                self.status = "Opening a Coinos wallet…".into();
                let username = coinos::suggest_username();
                let password = coinos::generate_password();
                // Keep the login before the network call: a signup that
                // succeeds and then fails to report back would otherwise leave
                // an account nobody can reach.
                if let Err(e) = secrets::store_wallet_login(&username, &password) {
                    self.status = format!("Could not save to the keychain: {e}");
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
                    self.status = format!("Could not save to the keychain: {e}");
                } else {
                    self.nwc_uri = Some(uri);
                    self.config.lightning_address = Some(address.clone());
                    self.config.wallet_username = Some(username.clone());
                    let _ = self.config.save();
                    self.screen = Screen::Home;
                    self.status = format!(
                        "Wallet ready at {address}. Your Coinos username is {username}; \
                         the password is in your keychain under \"coinos-login\". \
                         Save both somewhere else before you fund it."
                    );
                    return Task::batch([self.refresh_bounties(), self.balance_task()]);
                }
            }
            Message::WalletCreated(Err(e)) => self.status = e,

            Message::WriteLud16 => {
                let (Some(keys), Some(client), Some(address)) = (
                    self.keys.clone(),
                    self.client.clone(),
                    self.config.lightning_address.clone(),
                ) else {
                    self.status = "Connect a wallet and wait for the relay first.".into();
                    return Task::none();
                };
                self.status = "Updating your profile…".into();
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
                self.status = "Your profile now carries your lightning address.".into()
            }
            Message::Lud16Written(Err(e)) => self.status = format!("Profile update failed: {e}"),

            Message::Relay(RelayEvent::Connected(client)) => {
                self.client = Some(client);
                self.status = "Watching the relay.".into();
                // Bounty state usually lands before the socket is up, and
                // dispatch_payments does nothing without a client. Without this
                // a claim made while the app was closed sits until someone
                // presses Refresh.
                return self.dispatch_payments();
            }
            Message::Relay(RelayEvent::Down(reason)) => {
                self.client = None;
                self.status = format!("Relay connection lost: {reason}");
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
                self.status = format!("New claim on bounty {}.", bounty.id);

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
                if let Some(seen) = self
                    .seen_claims
                    .get_mut(&bounty_id)
                    .and_then(|m| m.get_mut(&address))
                {
                    seen.rank = Some(rank);
                    if rank < min_rank {
                        self.status = format!(
                            "Claim by {}… — rank {rank}, below this bounty's minimum of {min_rank}, not paying.",
                            &seen.claimant[..seen.claimant.len().min(12)]
                        );
                    }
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
            Message::BountiesLoaded(Err(e)) => {
                self.status = format!("Could not load bounties: {e}")
            }
            Message::BountyLoaded(id, Ok(claims)) => {
                self.claims.insert(id, claims);
                return self.dispatch_payments();
            }
            Message::BountyLoaded(id, Err(e)) => {
                self.status = format!("Could not load bounty {id}: {e}")
            }

            Message::CopyNpub => {
                let Some(npub) = self.config.npub.clone() else {
                    return Task::none();
                };
                self.status = "npub copied.".into();
                return iced::clipboard::write(npub);
            }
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
                self.status = if on {
                    "Auto-pay armed.".into()
                } else {
                    "Auto-pay halted. Nothing will be paid.".into()
                };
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
                    self.status = "The rank author must be 64 hex characters.".into();
                    return Task::none();
                }
                let _ = self.config.save();
                // The settings just changed, so every earlier refusal was
                // decided under rules that no longer apply.
                if let Ok(mut l) = self.ledger.lock() {
                    let _ = l.clear_blocked();
                }
                self.status = "Settings saved.".into();
                return self.dispatch_payments();
            }

            Message::PayFinished(attempt) => {
                self.in_flight.remove(&attempt.claim_address);
                self.status = format!("{}: {}", attempt.state.label(), attempt.detail);
                return self.refresh_bounty(attempt.bounty_id);
            }

            Message::ShowHome => self.screen = Screen::Home,
            Message::ShowPayments => self.screen = Screen::Payments,
        }
        Task::none()
    }

    fn adopt_keys(&mut self, keys: Keys) -> Task<Message> {
        let nsec = match keys.secret_key().to_bech32() {
            Ok(v) => Secret::new(v),
            Err(e) => {
                self.status = format!("Could not encode the key: {e}");
                return Task::none();
            }
        };
        if let Err(e) = secrets::store_nsec(&nsec) {
            self.status = format!("Could not save to the keychain: {e}");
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
        self.status = format!("Your npub is {npub}. Send it to whoever vouches for you.");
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
            self.status = "Zap receipt seen.".into();
        }
        Task::none()
    }

    pub fn view(&self) -> Element<'_, Message> {
        match self.screen {
            Screen::Onboarding(step) => ui::onboarding(self, step),
            Screen::Home => ui::home(self),
            Screen::Payments => ui::payments(self),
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
