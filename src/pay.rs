//! The one payment abstraction. v0.1 ships exactly one implementation.
//!
//! ponytail: a single NWC backend, no stubs. ldk-node and bark slot in behind
//! `LightningPayer` later without touching the watcher.

use std::time::Duration;

use nwc::NostrWalletConnect;
use nwc::prelude::*;

use crate::secrets::Secret;

#[derive(thiserror::Error, Debug)]
pub enum PayError {
    /// The NWC URI itself is unusable. The message never contains the URI.
    #[error("wallet connection string is not valid")]
    BadUri,
    /// The wallet answered with a refusal. Nothing was sent.
    #[error("wallet refused the payment: {0}")]
    Refused(String),
    /// No answer in time. The send may or may not have landed — the caller
    /// must treat this as possibly-spent, never as a clean failure.
    #[error("wallet did not answer: {0}")]
    Unreachable(String),
}

/// A payment proof. Holding one means the sats moved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preimage(pub String);

impl std::fmt::Display for Preimage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

// Only ever used generically, never behind `dyn`, so the missing auto-trait
// bounds this lint warns about cannot bite here.
#[allow(async_fn_in_trait)]
pub trait LightningPayer {
    async fn pay_bolt11(&self, invoice: &str) -> Result<Preimage, PayError>;
}

pub struct NwcPayer {
    client: NostrWalletConnect,
}

impl NwcPayer {
    /// The URI is a bearer secret. It is parsed here and never stored as text
    /// anywhere else, and `NwcPayer` has no `Debug` impl on purpose.
    pub fn connect(uri: &Secret) -> Result<Self, PayError> {
        // The parse error can echo the URI, which carries the wallet secret.
        // ast-grep-ignore: silent-map-err
        let parsed = NostrWalletConnectUri::parse(uri.expose()).map_err(|_| PayError::BadUri)?;
        Ok(Self {
            client: NostrWalletConnect::builder(parsed)
                .timeout(Duration::from_secs(60))
                .build(),
        })
    }

    /// The lightning address the wallet provider advertises in its own URI,
    /// when it advertises one. Used to prefill the kind-0 `lud16` field.
    pub fn lightning_address(uri: &Secret) -> Option<String> {
        NostrWalletConnectUri::parse(uri.expose())
            .ok()
            .and_then(|u| u.lud16)
    }

    pub async fn balance_sats(&self) -> Result<u64, PayError> {
        let response = self
            .client
            .get_balance()
            .await
            .map_err(|e| PayError::Unreachable(e.to_string()))?;
        Ok(response.balance / 1000)
    }
}

/// Did the wallet answer "no", or did it not answer at all?
///
/// The distinction decides whether the sats are still in the account. A NIP-47
/// error response is the wallet telling us it did not pay, so the reservation
/// can be released. Anything else — no reply, a transport failure, a message we
/// could not decrypt — leaves open the possibility that the send happened, and
/// releasing the budget there is how a retry pays the same claim twice.
///
/// nwc collapses NIP-47 error responses into `ErrorKind::Protocol` with the
/// code rendered into the message, so the code names are the only signal on
/// offer. Anything unrecognised stays ambiguous on purpose.
fn classify(error: &nwc::error::Error) -> PayError {
    const REFUSALS: [&str; 10] = [
        "RateLimited",
        "NotImplemented",
        "InsufficientBalance",
        "PaymentFailed",
        "NotFound",
        "QuotaExceeded",
        "Restricted",
        "Unauthorized",
        "Internal",
        "Other",
    ];
    let message = error.to_string();
    if error.kind() == nwc::error::ErrorKind::Protocol
        && REFUSALS.iter().any(|code| message.contains(code))
    {
        return PayError::Refused(message);
    }
    PayError::Unreachable(message)
}

impl LightningPayer for NwcPayer {
    async fn pay_bolt11(&self, invoice: &str) -> Result<Preimage, PayError> {
        let response = self
            .client
            .pay_invoice(PayInvoiceRequest::new(invoice))
            .await
            .map_err(|e| classify(&e))?;
        if response.preimage.is_empty() {
            return Err(PayError::Refused(
                "wallet returned an empty preimage".into(),
            ));
        }
        Ok(Preimage(response.preimage))
    }
}
