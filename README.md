<p align="center">
  <img src="assets/icon.svg" alt="Magic Carpet icon" width="128">
</p>

<h1 align="center">Magic Carpet desktop</h1>

<p align="center">
  Pays out your <a href="https://magic-carpet.brainstorm.world">Magic Carpet</a> bounties
  from your own machine. Your nsec never reaches a server.
</p>

Magic Carpet is a Nostr bounty marketplace. Until now, an issuer who wanted
unattended payouts had to hand their Nostr secret key to the instance operator.
This app removes that step. The website still creates DLists and bounties; this
app watches for claims and pays them.

<p align="center">
  <img src="assets/screenshot-home.png" alt="The home screen: your npub, wallet, status, the auto-pay arm switch, limits, and the bounty list" width="800">
</p>

## Download (macOS)

Get the DMG from the
[latest release](https://github.com/matthiasdebernardini/magic-carpet-desktop/releases/latest).
It runs on both Apple silicon and Intel Macs, macOS 12 or newer.

1. Download `magic-carpet-v<version>-macos-universal.dmg`.
2. Open the DMG and drag **Magic Carpet** onto **Applications**.
3. Open Magic Carpet from Applications.

macOS blocks the first launch of an unsigned download. Open System Settings →
Privacy & Security, scroll to the blocked-app message, press **Open Anyway**,
authenticate, then press **Open** in the dialog that follows. The **Open
Anyway** entry appears only after macOS has blocked a launch attempt.

## Download (Linux)

The release also ships `magic-carpet-desktop-x86_64-unknown-linux-gnu`. It is
built on Ubuntu 22.04 runners and needs glibc 2.35 or newer — Ubuntu 22.04 LTS
or equivalent. On anything older the loader refuses to start it; build from
source instead (below).

## What it does

1. Holds your Nostr key (nsec) in the OS keychain.
2. Holds a Lightning wallet connection — NWC (Nostr Wallet Connect, NIP-47 — a
   connection string that lets an app ask a wallet to pay) — in the same place.
3. Keeps one websocket open to the instance relay and learns within seconds when
   someone claims one of your bounties.
4. Checks the claim against the web of trust and your spending limits, then zaps
   the claimant.

The wire formats this app produces and consumes are specified elsewhere: list and
claim events in the
[Decentralized Lists NIP](https://github.com/nous-clawds4/tapestry/blob/main/protocols/nips/decentralized-lists.md)
(deployment conventions live in the tapestry `protocols/` drafts), and rank scores
in the
[Trusted Assertions consumer spec](https://github.com/NosFabrica/protocols/blob/main/specs/trusted-assertions.md).
For the estate behind those specs — organizations, repositories, deployments, and
release stages — see the canonical map,
[ECOSYSTEM.md](https://github.com/NosFabrica/protocols/blob/main/ECOSYSTEM.md).

## Build and run

Rust 1.89 or newer.

```sh
git clone <this repo>
cd magic-carpet-desktop
cargo run --release
```

Tests:

```sh
cargo nextest run     # or: cargo test
```

Linux needs GUI headers before the first build:

```sh
sudo apt-get install libx11-dev libxkbcommon-dev libxkbcommon-x11-dev \
  libwayland-dev libxcursor-dev libxrandr-dev libxi-dev libgl1-mesa-dev pkg-config
```

## First run

**Step 1 — identity.** Paste an nsec, or generate one. A new identity has rank 0
everywhere and cannot claim anything until somebody vouches for it, so the app
shows you the npub to send to a voucher.

**Step 2 — wallet.** Paste an existing `nostr+walletconnect://` URI, or let the
app open a hosted [Coinos](https://coinos.io) wallet. Coinos holds the funds, so
keep the balance small. Migrating to Alby Hub later is one paste.

If the app opens the wallet for you, it also stores the account's username and
password in your keychain under `coinos-login` and shows the username on the
home screen. Copy both somewhere else before you fund it — lose the keychain
entry and the balance is unreachable.

Then, on the home screen:

1. Set the **rank author** — the hex pubkey whose kind-30382 score events decide
   who is trustworthy. Without one, nothing gets paid. The value is the provider
   your kind-10040 names for `30382:rank` (designation is specified in the
   [Trusted Assertions spec](https://github.com/NosFabrica/protocols/blob/main/specs/trusted-assertions.md));
   on the Brainstorm instance that is the service pubkey publishing scores to
   the instance relay. Paste it as 64 hex characters, not as an npub.
2. Set your **per-payment** and **per-day** sat limits.
3. Auto-pay is **armed by default**, globally and for every bounty — issuing a
   bounty is already the intent to pay claims on it. Uncheck a bounty to pause
   just that one; uncheck the global switch to halt everything at once.
4. Optionally press **write my lightning address to my profile**, which merges
   `lud16` into your existing kind-0 without disturbing your name or picture.

## Security model

- **Keys never leave the machine.** The nsec and the NWC URI live in the OS
  keychain (Keychain Services, Windows Credential Manager, or Secret Service).
  Neither is written to a config file. Neither can reach a log line: both are
  wrapped in a type whose `Debug` prints `<redacted>`.
- **Settlement is the preimage.** When the wallet returns a preimage, the sats
  moved and the payment is done. The kind-9735 zap receipt is confirmation that
  arrives later, or never — a missing receipt never marks a payment failed.
- **Trust is verified here, not asserted there.** Rank comes from a signed
  kind-30382 event whose `d` tag names the claimant, per the
  [Trusted Assertions spec](https://github.com/NosFabrica/protocols/blob/main/specs/trusted-assertions.md).
  This app fetches it from the relay and checks the signature itself, so the
  server cannot talk it into paying somebody. The newest score wins, so a
  demotion sticks. Scores are not aged out one by one; the app only checks that the rank author's feed is still alive.
- **Three gates, all local.** A claim is paid only when its rank clears the
  bounty's minimum, the amount is inside both sat limits, and auto-pay is on —
  the default, until a bounty is paused or the global switch halts everything.
  Refused claims appear in the list with their rank and the reason. Nothing is
  dropped silently.
- **Each item is its own reward.** A claim's identity is its addressable
  coordinate, `39999:<claimant>:<d>`. Two items by one claimant on one list are
  two claims; a replaced claim keeps its identity and cannot open a second
  reward. The identity is derived from the claim event itself, so payment does
  not depend on the server sending `claimAddress`.
- **The invoice has to be for the amount that was authorized.** The claimant
  runs the server that mints it, so the BOLT11 is decoded and rejected unless it
  matches to the millisat. An invoice with no amount is rejected too.
- **The budget is taken before the invoice is fetched.** Minting takes seconds
  of network round trips, and claims are paid in parallel. Checking the cap and
  reserving against it happen under one lock, so concurrent claims cannot each
  see an empty ledger and collectively blow through the daily limit.
- **LNURL calls only reach the public internet.** The lightning address and the
  callback URL both come from the claimant, so both must be https, resolve to a
  public address, and are never followed through a redirect.
- **The invoice is written down before it is paid.** If the wallet stops
  answering mid-send, the record stays in `paying`, never `failed`, so a retry
  cannot double-pay. A wallet that answers with a NIP-47 error is a different
  case: nothing was sent, so the record fails and the budget goes back. The
  payment log is fsynced and written `0600`.

The app does not sign you in to the Magic Carpet server at all. It reads public
endpoints and writes to Nostr relays, so there is no session to steal.

## Configuration

Secrets are in the keychain. Everything else is plain JSON you can read and
edit:

| Platform | Path |
|---|---|
| macOS | `~/Library/Application Support/world.MagicCarpet.magic-carpet-desktop/config.json` |
| Linux | `~/.config/magic-carpet-desktop/config.json` |
| Windows | `%APPDATA%\MagicCarpet\magic-carpet-desktop\config\config.json` |

The payment log (`payments.json`) sits next to it in the data directory. It
holds every preimage. Back it up.

## Limits of v0.1

- One account, one wallet backend (NWC).
- No bounty or DList creation. That stays on the website.
- No embedded Lightning node. `ldk-node` and Ark fit behind the same
  `LightningPayer` trait later.
- No auto-updater, no tray icon, no code signing. macOS and Windows warn on
  first launch.
- Two server endpoints it calls do not exist yet (`payment-intent` and
  `payment-result`). The app tolerates the 404 and pays anyway; those endpoints
  only tighten the race against the server's own payer.

## License

MIT. See [LICENSE](LICENSE).
