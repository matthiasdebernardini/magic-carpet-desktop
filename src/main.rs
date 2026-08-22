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

use std::fs::{File, TryLockError};
use std::path::Path;
use std::sync::OnceLock;

/// The lock file, held open for the life of the process. Dropping the `File`
/// releases the lock, so it is parked here rather than in a local.
static INSTANCE_LOCK: OnceLock<File> = OnceLock::new();

/// What the OS said when we asked to be the only copy.
enum Instance {
    /// We hold the lock. The `File` must outlive the process.
    Only(File),
    /// Another process holds it.
    AlreadyRunning,
    /// The lock could not be taken at all, either way.
    Unknown(std::io::Error),
}

/// Take an exclusive lock on a file in the data dir. The OS releases it when
/// the process ends, so a crash or a `kill -9` cannot leave a stale lock that
/// keeps the app from ever starting again.
fn claim_instance(path: &Path) -> Instance {
    let file = match File::create(path) {
        Ok(file) => file,
        Err(error) => return Instance::Unknown(error),
    };
    match file.try_lock() {
        Ok(()) => Instance::Only(file),
        Err(TryLockError::WouldBlock) => Instance::AlreadyRunning,
        Err(TryLockError::Error(error)) => Instance::Unknown(error),
    }
}

fn main() -> iced::Result {
    let path = config::data_dir().join("instance.lock");
    if let Some(parent) = path.parent() {
        // A missing data dir is the first run, not an error. If the directory
        // cannot be made, `claim_instance` reports the real reason below.
        let _ = std::fs::create_dir_all(parent);
    }
    // ponytail: no dialog crate is a dependency, so the refusals below reach
    // only a terminal or the system log. Started from Finder, the app simply
    // does not open.
    match claim_instance(&path) {
        Instance::Only(file) => {
            let _ = INSTANCE_LOCK.set(file);
        }
        Instance::AlreadyRunning => {
            eprintln!("Magic Carpet is already running.");
            std::process::exit(1);
        }
        // Fail closed. The lock is the only thing between two copies and a
        // double payment, and a data dir this app cannot write is one it
        // cannot write the payment log to either. Neither is safe for
        // something that spends money unattended.
        Instance::Unknown(error) => {
            eprintln!(
                "Magic Carpet cannot start: no single-instance lock at {} ({error})",
                path.display()
            );
            std::process::exit(1);
        }
    }

    iced::application(app::App::new, app::App::update, app::App::view)
        .title(app::App::title)
        .theme(theme::nocturne())
        .subscription(app::App::subscription)
        .window_size((900.0, 720.0))
        .run()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_copy_cannot_take_the_instance_lock() {
        let path =
            std::env::temp_dir().join(format!("magic-carpet-instance-{}.lock", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let Instance::Only(held) = claim_instance(&path) else {
            panic!("the first copy must get the lock");
        };
        assert!(
            matches!(claim_instance(&path), Instance::AlreadyRunning),
            "a second copy must be refused while the first holds the lock"
        );

        // Closing the file releases the lock, which is how the OS cleans up
        // after a crash.
        drop(held);
        assert!(
            matches!(claim_instance(&path), Instance::Only(_)),
            "the lock is free once the holder closes it"
        );
        let _ = std::fs::remove_file(&path);
    }
}
