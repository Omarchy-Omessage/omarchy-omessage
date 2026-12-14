<div align="center">

# 󰍡 Omessage

**Private, end-to-end encrypted messaging & Bitcoin Lightning payments — built straight into your Omarchy bar.**

[![Protocol: NIP-17](https://img.shields.io/badge/Nostr-NIP--17%20E2E-7c3aed?style=flat-square)](https://github.com/nostr-protocol/nips/blob/master/17.md)
[![Wallet: NIP-47 NWC](https://img.shields.io/badge/Lightning-NIP--47%20NWC-f59e0b?style=flat-square)](https://github.com/nostr-protocol/nips/blob/master/47.md)
[![Built with Rust & QML](https://img.shields.io/badge/Built%20with-Rust%20%2B%20QML-10b981?style=flat-square)](#how-it-works)
[![License: MIT](https://img.shields.io/badge/License-MIT-3b82f6?style=flat-square)](LICENSE)

[Install](#install) · [Lightning Wallet](#lightning-wallet-nwc) · [Keyboard Shortcuts](#keyboard-shortcuts) · [Privacy & Security](#privacy-and-security) · [CLI](#command-line)

<br>

<img src="preview.png" alt="The Omessage chat panel open under the Omarchy bar" width="820">

</div>

---

Omessage is an iMessage-style private messenger for [Omarchy](https://omarchy.org). Your Omarchy install *is* your account: on first run it creates a per-device Nostr identity so you can message anyone by `npub` or NIP-05 address—and optionally connect a Bitcoin Lightning wallet via **NWC (NIP-47)** to send and request sats right inside your chats. No sign-up, no phone number, no email, and no central server.

| Zero Accounts | True E2E Privacy | Built-in Lightning | Keyboard-First |
| :--- | :--- | :--- | :--- |
| Per-device Nostr key generated locally on first run. Works with 0xchat, Amethyst & any NIP-17 client. | NIP-44 encryption inside NIP-59 gift wraps with throwaway NIP-42 AUTH keys and delayed self-copies. | Connect Alby Hub, Primal, Zeus, or CoinoS via NWC with wallet budgets + local spend caps. | Navigate threads, filter chats, copy npubs, inspect relays, and pay sats without leaving the keyboard. |

---

## Highlights

- **End-to-end encrypted DMs (NIP-17):** Messages are NIP-44 encrypted inside NIP-59 gift wraps with randomized timestamps. Relays cannot read message content or see who sent it.
- **Bitcoin Lightning Wallet (NIP-47 NWC):** Connect any NWC-compatible wallet using a budgeted `nostr+walletconnect://` URI—Omessage never holds your seed phrase.
  - Live sat balance in the panel header with one-click **Hide / Show** privacy toggle.
  - **Send** to BOLT-11 invoices (`lnbc…`) or Lightning Addresses (`name@domain`), **Receive** invoices, and browse recent **History**.
  - **In-chat Pay & Request:** Click `⚡` next to the compose box to pay a contact's Nostr Lightning Address (`lud16`) or drop a payment request directly into the thread.
  - **One-click invoice payment:** Incoming BOLT-11 invoices in accepted chats show a 2-step `⚡ Pay X sats` action right below the bubble.
- **Polished daily-driver chat panel:**
  - **Per-chat drafts** preserved when switching conversations (never accidentally send a draft to the wrong person).
  - **Grouped bubbles & day dividers** (*Today*, *Yesterday*, locale dates) with smart scroll pinning.
  - **Click-to-copy bubbles** via `wl-copy` stdin so message text never hits `argv`.
  - **Instant sidebar filter** (`/`) and inline contact management (**Copy npub**, **Rename**, **Block**, **Delete**).
  - **Live relay inspector** (`r`) showing each relay's status and `inbox` tag.
- **Spam-resistant Message Requests:** Strangers land under **Requests** with hidden profile names and hidden `lud16` addresses, a single generic notification, and zero clickable payment actions until you explicitly **Accept**.
- **Smart desktop notifications:** Native D-Bus notifications for new messages that automatically stay quiet for whichever chat you currently have open and focused.

---

## Install

Requirements: Omarchy with the Quattro shell, a systemd user session, D-Bus notifications, `curl`, and `wl-copy` (all included with Omarchy).

### 1. Add the plugin

```bash
omarchy plugin add https://github.com/Omarchy-Omessage/omarchy-omessage --enable
```

### 2. Install the `omessaged` helper

Omessage uses a lightweight Rust background service (`omessaged`) to manage your key, relay pools, SQLite store, and optional NWC wallet connection.

**Option A — Build from source** *(recommended, requires Arch `rust` 1.89+)*:

```bash
~/.config/omarchy/plugins/io.github.omarchy-omessage.omessage/install.sh
```

> You can also click the **Install helper** button directly inside the Omessage panel.

<details>
<summary><strong>Option B — Use the verified prebuilt x86_64 binary</strong></summary>

```bash
(
  set -euo pipefail
  cd "$(mktemp -d)"
  url=https://github.com/Omarchy-Omessage/omarchy-omessage/releases/latest/download
  curl -fLO "$url/omessaged-x86_64-linux"
  curl -fLO "$url/omessaged-x86_64-linux.sha256"
  sha256sum -c omessaged-x86_64-linux.sha256
  OMESSAGE_HELPER_BIN="$PWD/omessaged-x86_64-linux" \
  OMESSAGE_HELPER_SHA256="$(cut -d' ' -f1 omessaged-x86_64-linux.sha256)" \
    ~/.config/omarchy/plugins/io.github.omarchy-omessage.omessage/install.sh
)
```

`install.sh` verifies `OMESSAGE_HELPER_SHA256` again and tests that the binary executes before touching your installed binary or systemd unit.

</details>

`install.sh` installs `~/.local/share/omessage/bin/omessaged`, enables `omessaged.service`, and prints your `npub`—no `sudo` required. After `omarchy plugin update`, re-run `install.sh` (or click **Update helper** in the panel if a version mismatch is detected).

<details>
<summary>Customizing the systemd unit</summary>

The unit file is regenerated on every install. Put local overrides in a drop-in (`systemctl --user edit omessaged`), which survives reinstalls. If the unit file itself was edited, `install.sh` backs it up to `omessaged.service.bak-<date>` first.

</details>

---

## Keyboard Shortcuts

### Bar Icon
| Action | Effect |
| :--- | :--- |
| **Left click** | Open / close the chat panel |
| **Middle click** | Open panel directly in **New chat** |
| **Right click** | Mark all conversations read (`read_all`) |

### Inside the Panel
| Key | Action |
| :--- | :--- |
| `n` or `Ctrl+N` | Start a new chat (`npub` or NIP-05 `name@domain`) |
| `/` or `Ctrl+F` | Filter conversations in the sidebar |
| `↑` / `↓` or `j` / `k` | Switch conversations (`Ctrl+J` / `Ctrl+K` while typing) |
| `i` | Focus the compose box |
| `w` | Open / close the **Lightning Wallet** view |
| `r` | Open / close the **Relays** status view |
| `c` | Copy your `npub` to the clipboard |
| `Esc` | Exit current overlay/input, or close the panel |

---

## Lightning Wallet (NWC)

Omessage integrates Bitcoin Lightning via **Nostr Wallet Connect ([NIP-47](https://github.com/nostr-protocol/nips/blob/master/47.md))**—your wallet keeps custody of your funds and enforces your chosen spending budget while Omessage acts as a clean desktop interface.

### Connecting a wallet
1. Create a budgeted NWC connection in a supported wallet (**Alby Hub**, **Primal**, **Zeus**, **CoinoS**, etc.) and copy its `nostr+walletconnect://…` URI.
2. Open Omessage, press `w` (or click `⚡` in the header), paste the URI into the masked input, and click **Connect wallet**.
3. Your balance appears in the header (`⚡ 42,500`), and the `⚡` button appears next to the compose bar in every accepted conversation.

### Safety guardrails
- **No seed phrase in Omessage:** Only your revocable NWC URI is stored (`~/.local/share/omessage/wallet.nwc`, mode `0600`).
- **Dual spending limits:** Your wallet enforces its NWC budget *and* `omessaged` enforces a local per-payment cap (`wallet_max_send_sats`, default `100,000` sats in `~/.config/omessage/config.json`).
- **2-step confirmation:** Every outgoing payment (Wallet Send, in-chat Pay, and incoming invoice Pay) requires explicit confirmation showing exact sats and recipient.
- **Exact amount verification:** Invoices fetched from Lightning Addresses (`lud16`) are checked to exact millisatoshi precision before paying.
- **Requests locked down:** Message requests never fetch `lud16` addresses or show clickable payment actions.

---

## Usage & Key Backup

- **Message requests:** Senders outside your contacts wait under **Requests** (capped at 50 senders × 20 messages). Their profile name and `lud16` stay hidden until you click **Accept**; **Block** deletes and silently drops future messages; **Delete** removes the request.
- **Failed deliveries:** Messages no relay accepted show `not delivered · retry`—clicking it invalidates stale cached relays, re-discovers the recipient's inbox relays, and resends.
- **Back up your identity:** Click **Back up key** twice to save your `nsec` to `~/omessage-key-backup-<id>.txt` (`0600`), or run `omessaged export-key --out <path>`. To restore on a fresh machine, stop `omessaged` and run `omessaged import-key < backup.txt` before starting it again.

---

## Configuration

Settings live in `~/.config/omessage/config.json`:

```json
{
  "relays": ["wss://relay.damus.io", "wss://nos.lol", "wss://relay.primal.net"],
  "inbox_relays": ["wss://relay.damus.io", "wss://nos.lol"],
  "discovery_relays": ["wss://purplepag.es", "wss://relay.nos.social"],
  "notifications": true,
  "wallet_max_send_sats": 100000
}
```

- `inbox_relays` is published as your public NIP-17 DM relay list (kind `10050`). Put a self-hosted relay first if you run one.
- `wallet_max_send_sats` caps each outgoing Lightning payment locally (`0` relies solely on your wallet's NWC budget).
- Restart after editing: `systemctl --user restart omessaged`. Invalid JSON fails fast instead of silently falling back to public defaults.

---

## Command Line

```bash
omessaged id                                 # print your npub
omessaged send <npub|nip05> < message.txt    # send a NIP-17 DM (text on stdin)
omessaged add <npub|nip05> [name]            # add a contact
omessaged rename <npub> <name>               # set a contact nickname
omessaged accept|block|unblock|delete <npub> # manage contacts & requests
omessaged read <npub>                        # mark one conversation read
omessaged read-all                           # mark all conversations read
omessaged retry <message-id>                 # resend a failed message
omessaged wallet-connect < nwc.txt           # connect NIP-47 NWC wallet (URI on stdin)
omessaged wallet-disconnect                  # disconnect and remove saved NWC URI
omessaged wallet-balance                     # refresh and print wallet status
omessaged snapshot                           # print full JSON state
omessaged rpc                                # run one JSON RPC request from stdin
```

---

## Privacy and Security

- **Isolated relay pools:**
  - *Your inbox/reader pool* subscribes to gift wraps addressed to you and is the only pool that answers NIP-42 AUTH with your identity key.
  - *Outgoing sends* use a fresh short-lived connection per message with a throwaway AUTH key; your own backup copy is persisted in SQLite and published 5–60 seconds later so relays can't correlate wraps by timing.
  - *Lookups* (profiles, kind `10050` / NIP-65 relay lists) never authenticate.
  - *NWC wallet traffic* runs on its own isolated `nostr-sdk` client connected solely to the relay(s) in your NWC URI, supporting both `nip44_v2` and `nip04`.
- **No secrets or message text in `argv`:** Panel RPCs, `wl-copy` bubble copies, NIP-05 / LNURL-pay `curl` URLs (`-q --proto =https --max-redirs 0 -K -`), and `wallet-connect` URIs all travel over stdin; notifications go straight over D-Bus.
- **Threat model honesty:**
  - Relays still see your IP address and wrap sizes (use a VPN or Tor if needed).
  - `~/.local/share/omessage/identity.key`, `wallet.nwc`, and `messages.db` are stored with `0600` permissions readable by your user account (NIP-17 does not provide forward secrecy).
  - Like every Omarchy plugin, QML runs inside `omarchy-shell` with your user's permissions. All untrusted text is rendered as `Text.PlainText` and sanitized before D-Bus notifications; messages are capped at 16 KiB.
  - Zero telemetry, analytics, or third-party servers beyond the relays and Lightning endpoints you choose.

---

## How It Works

```text
 Omarchy shell (QML plugin)   ──omessaged watch / rpc──▶   omessaged (systemd --user)
  BarWidget.qml · Panel.qml        unix socket in            keys · NIP-17 · SQLite · D-Bus
          Model.js                 $XDG_RUNTIME_DIR            │                   │
                                                        DM/lookup relays     isolated NWC relay
                                                        (wss:// Nostr)       (NIP-47 Lightning)
```

| Path | Purpose |
| :--- | :--- |
| `~/.local/share/omessage/identity.key` | Device Nostr secret key (hex), `0600` |
| `~/.local/share/omessage/wallet.nwc` | Optional NWC wallet URI, `0600` |
| `~/.local/share/omessage/messages.db` | Local SQLite message & contact store, `0600` |
| `~/.local/share/omessage/bin/omessaged` | Compiled Rust helper binary |
| `~/.config/omessage/config.json` | Relay, notification & spend-cap settings |
| `~/.config/systemd/user/omessaged.service` | User systemd service |
| `$XDG_RUNTIME_DIR/omessage/omessaged.sock` | Owner-only Unix control socket |

---

## Build From Source & Uninstall

<details>
<summary><strong>Build & test locally</strong></summary>

```bash
cargo test --locked --manifest-path helper/Cargo.toml --target-dir ~/.cache/omessage/target
cargo build --release --locked --manifest-path helper/Cargo.toml --target-dir ~/.cache/omessage/target
tests/scripts_test.sh ~/.cache/omessage/target/release/omessaged
```

</details>

<details>
<summary><strong>Uninstall</strong></summary>

```bash
~/.config/omarchy/plugins/io.github.omarchy-omessage.omessage/uninstall.sh
omarchy plugin remove io.github.omarchy-omessage.omessage
```

Your identity and message history stay in `~/.local/share/omessage` unless you run `uninstall.sh --purge` (back up your key first).

</details>

---

## Limitations

- One-to-one text chats only (no group chats, attachments, reactions, or read receipts yet).
- One device per Nostr identity (importing your `nsec` on a second machine works, but there is no device-linking UI).
- NWC requires a connected Lightning wallet (no built-in on-chain/node seed custody by design).

## License

[MIT](LICENSE) © Bryan Hayes
