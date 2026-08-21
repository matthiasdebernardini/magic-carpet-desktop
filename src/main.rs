//! Magic Carpet desktop — the local auto-payer for Magic Carpet bounties.
//!
//! The issuer's nsec and wallet authority stay on this machine. The server is
//! asked what is payable; it is never trusted to authorize a payment, and it
//! never sees a key.

// No console window on Windows for a GUI binary.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod api;
mod app;
mod coinos;
mod config;
mod ledger;
mod pay;
mod relay;
mod secrets;
mod theme;
mod ui;
mod watcher;
mod zap;

fn main() -> iced::Result {
    iced::application(app::App::new, app::App::update, app::App::view)
        .title(app::App::title)
        .theme(theme::nocturne())
        .subscription(app::App::subscription)
        .window_size((900.0, 720.0))
        .run()
}
