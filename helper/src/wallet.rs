//! Nostr Wallet Connect (NIP-47) client and LNURL-pay (`lud16`) helper.
//!
//! Runs on its own isolated `nostr_sdk::Client` connected only to the relay(s)
//! inside the user's `nostr+walletconnect://` URI, keeping wallet traffic
//! completely separate from DM relays. The URI itself is stored in
//! `~/.local/share/omessage/wallet.nwc` with mode `0600` and never logged or
//! placed in command-line arguments.

use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use nostr::nips::nip47::{
    ListTransactionsRequest, MakeInvoiceRequest, Nip47Ciphers, NostrWalletConnectUri,
    PayInvoiceRequest, Request, Response, TransactionState, TransactionType,
};
use nostr_sdk::prelude::*;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use crate::{identity, paths};

const NWC_INFO_TIMEOUT: Duration = Duration::from_secs(5);
const NWC_READ_TIMEOUT: Duration = Duration::from_secs(12);
const NWC_PAY_TIMEOUT: Duration = Duration::from_secs(45);
const MAX_DESCRIPTION_CHARS: usize = 160;
const MAX_TXS: u64 = 15;

#[derive(Clone, Debug)]
pub struct WalletTx {
    pub tx_type: String,
    pub state: String,
    pub amount_sats: u64,
    pub fee_sats: u64,
    pub description: String,
    pub ts: i64,
    pub payment_hash: String,
}

#[derive(Clone, Debug)]
pub struct WalletState {
    pub configured: bool,
    pub connected: bool,
    pub alias: String,
    pub lud16: String,
    pub balance_sats: Option<u64>,
    pub max_send_sats: u64,
    pub error: String,
    pub transactions: Vec<WalletTx>,
}

impl WalletState {
    pub fn unconfigured(max_send_sats: u64) -> Self {
        Self {
            configured: false,
            connected: false,
            alias: String::new(),
            lud16: String::new(),
            balance_sats: None,
            max_send_sats,
            error: String::new(),
            transactions: Vec::new(),
        }
    }

    pub fn disconnected(max_send_sats: u64, lud16: String, error: String) -> Self {
        Self {
            configured: true,
            connected: false,
            alias: String::new(),
            lud16,
            balance_sats: None,
            max_send_sats,
            error,
            transactions: Vec::new(),
        }
    }

    pub fn to_json(&self) -> Value {
        let txs: Vec<Value> = self
            .transactions
            .iter()
            .map(|t| {
                json!({
                    "type": t.tx_type,
                    "state": t.state,
                    "amountSats": t.amount_sats,
                    "feeSats": t.fee_sats,
                    "description": t.description,
                    "ts": t.ts,
                    "paymentHash": t.payment_hash,
                })
            })
            .collect();
        json!({
            "configured": self.configured,
            "connected": self.connected,
            "alias": self.alias,
            "lud16": self.lud16,
            "balanceSats": self.balance_sats,
            "maxSendSats": self.max_send_sats,
            "error": self.error,
            "transactions": txs,
        })
    }
}

pub struct PayOutcome {
    pub amount_sats: u64,
    pub fee_sats: u64,
    pub preimage: String,
}

pub struct InvoiceOutcome {
    pub invoice: String,
    pub payment_hash: String,
    pub amount_sats: u64,
}

pub struct NwcWallet {
    uri: NostrWalletConnectUri,
    relays: Vec<String>,
    client: Client,
    cipher: Nip47Ciphers,
}

pub fn load_uri() -> anyhow::Result<Option<String>> {
    let path = paths::wallet_path();
    if !path.exists() {
        return Ok(None);
    }
    let meta = std::fs::metadata(&path)?;
    if meta.permissions().mode() & 0o077 != 0 {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    let raw = std::fs::read_to_string(&path)?;
    let trimmed = raw.trim().to_string();
    if trimmed.is_empty() {
        return Ok(None);
    }
    Ok(Some(trimmed))
}

pub fn save_uri(uri: &str) -> anyhow::Result<()> {
    let trimmed = uri.trim();
    parse_and_validate_uri(trimmed)?;
    identity::write_secret(&paths::wallet_path(), trimmed, true)
}

pub fn remove_uri() -> anyhow::Result<()> {
    let path = paths::wallet_path();
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

pub fn parse_and_validate_uri(raw: &str) -> anyhow::Result<(NostrWalletConnectUri, Vec<String>)> {
    let uri = NostrWalletConnectUri::parse(raw.trim())
        .map_err(|_| anyhow::anyhow!("invalid NWC URI (expected nostr+walletconnect://…)"))?;
    let relays: Vec<String> = uri
        .relays
        .iter()
        .map(|r| r.to_string())
        .filter(|u| is_allowed_wallet_relay(u))
        .collect();
    if relays.is_empty() {
        anyhow::bail!("NWC URI must include at least one wss:// relay");
    }
    Ok((uri, relays))
}

fn is_allowed_wallet_relay(url: &str) -> bool {
    url.starts_with("wss://")
        || url.starts_with("ws://127.0.0.1")
        || url.starts_with("ws://localhost")
        || url.starts_with("ws://[::1]")
}

impl NwcWallet {
    pub async fn connect(raw_uri: &str) -> anyhow::Result<Self> {
        let (uri, relays) = parse_and_validate_uri(raw_uri)?;
        let app_keys = Keys::new(uri.secret.clone());
        let client = Client::builder()
            .authenticator(SignerAuthenticator::new(app_keys))
            .build();
        let mut added = Vec::new();
        for url in &relays {
            if client.add_relay(url.as_str()).await.is_ok() {
                added.push(url.clone());
            }
        }
        if added.is_empty() {
            anyhow::bail!("could not add any relay from NWC URI");
        }
        client.connect().and_wait(Duration::from_secs(8)).await;

        let cipher = Self::negotiate_cipher(&client, &uri).await;
        Ok(Self {
            uri,
            relays: added,
            client,
            cipher,
        })
    }

    pub async fn shutdown(&self) {
        self.client.shutdown().await;
    }

    pub fn lud16(&self) -> String {
        self.uri.lud16.clone().unwrap_or_default()
    }

    async fn negotiate_cipher(client: &Client, uri: &NostrWalletConnectUri) -> Nip47Ciphers {
        let filter = Filter::new()
            .kind(Kind::WalletConnectInfo)
            .author(uri.public_key)
            .limit(1);
        if let Ok(events) = client.fetch_events(filter).timeout(NWC_INFO_TIMEOUT).await
            && let Some(ev) = events.iter().max_by_key(|e| e.created_at)
        {
            for tag in ev.tags.iter() {
                let slice = tag.as_slice();
                if slice.first().map(|s| s.as_str()) == Some("encryption")
                    && let Some(val) = slice.get(1)
                    && let Ok(ciphers) = val.parse::<Nip47Ciphers>()
                {
                    return ciphers.latest();
                }
            }
        }
        // Per NIP-47: wallets without an `encryption` tag use nip04.
        Nip47Ciphers::NIP04
    }

    async fn request(&self, req: Request, timeout: Duration) -> anyhow::Result<Response> {
        let req_event = req
            .to_event(&self.uri, self.cipher)
            .map_err(|e| anyhow::anyhow!("failed to build NWC request: {e}"))?;
        let req_id = req_event.id;
        let app_pub = Keys::new(self.uri.secret.clone()).public_key();

        let mut notifications = self.client.notifications();
        let filter = Filter::new()
            .kind(Kind::WalletConnectResponse)
            .author(self.uri.public_key)
            .pubkey(app_pub)
            .event(req_id);
        let sub = self
            .client
            .subscribe(filter)
            .await
            .map_err(|e| anyhow::anyhow!("NWC subscribe failed: {e}"))?;
        let sub_id = sub.value;

        let send_res = self
            .client
            .send_event(&req_event)
            .to(self.relays.iter().map(|s| s.as_str()))
            .await;
        if let Err(e) = send_res {
            let _ = self.client.unsubscribe(&sub_id).await;
            anyhow::bail!("failed to send NWC request: {e}");
        }
        let sent = send_res.unwrap();
        if sent.success.is_empty() {
            let _ = self.client.unsubscribe(&sub_id).await;
            anyhow::bail!("no NWC relay accepted the request");
        }

        let resp_event = tokio::time::timeout(timeout, async {
            while let Some(n) = notifications.next().await {
                if let ClientNotification::Event { event, .. } = n
                    && event.kind == Kind::WalletConnectResponse
                    && event.pubkey == self.uri.public_key
                    && event.tags.event_ids().any(|id| id == req_id)
                {
                    return Some(event);
                }
            }
            None
        })
        .await;

        let _ = self.client.unsubscribe(&sub_id).await;

        let event = match resp_event {
            Ok(Some(ev)) => ev,
            Ok(None) => anyhow::bail!("NWC connection closed while waiting for wallet"),
            Err(_) => anyhow::bail!("timed out waiting for NWC wallet response"),
        };

        let alt = if self.cipher == Nip47Ciphers::NIP44V2 {
            Nip47Ciphers::NIP04
        } else {
            Nip47Ciphers::NIP44V2
        };
        Response::from_event(&self.uri, &event, self.cipher)
            .or_else(|_| Response::from_event(&self.uri, &event, alt))
            .map_err(|e| anyhow::anyhow!("could not decode NWC response: {e}"))
    }

    pub async fn refresh(&self, max_send_sats: u64) -> WalletState {
        let lud16 = self.lud16();
        let bal = match self.request(Request::get_balance(), NWC_READ_TIMEOUT).await {
            Ok(resp) => match resp.to_get_balance() {
                Ok(b) => b.balance / 1000,
                Err(e) => return WalletState::disconnected(max_send_sats, lud16, e.to_string()),
            },
            Err(e) => return WalletState::disconnected(max_send_sats, lud16, e.to_string()),
        };

        let (info_res, tx_res) = tokio::join!(
            self.request(Request::get_info(), NWC_READ_TIMEOUT),
            self.request(
                Request::list_transactions(ListTransactionsRequest {
                    limit: Some(MAX_TXS),
                    ..Default::default()
                }),
                NWC_READ_TIMEOUT,
            ),
        );

        let alias = match info_res {
            Ok(resp) => resp
                .to_get_info()
                .ok()
                .and_then(|i| i.alias)
                .map(|a| clean_short(&a, 48))
                .unwrap_or_default(),
            Err(_) => String::new(),
        };

        let transactions = match tx_res {
            Ok(resp) => resp
                .to_list_transactions()
                .unwrap_or_default()
                .into_iter()
                .map(|tx| WalletTx {
                    tx_type: match tx.transaction_type {
                        Some(TransactionType::Incoming) => "incoming".to_string(),
                        Some(TransactionType::Outgoing) => "outgoing".to_string(),
                        None => "unknown".to_string(),
                    },
                    state: match tx.state {
                        Some(TransactionState::Pending) => "pending".to_string(),
                        Some(TransactionState::Settled) => "settled".to_string(),
                        Some(TransactionState::Expired) => "expired".to_string(),
                        Some(TransactionState::Failed) => "failed".to_string(),
                        Some(TransactionState::Accepted) => "accepted".to_string(),
                        None => if tx.settled_at.is_some() {
                            "settled".to_string()
                        } else {
                            "pending".to_string()
                        },
                    },
                    amount_sats: tx.amount / 1000,
                    fee_sats: tx.fees_paid / 1000,
                    description: tx
                        .description
                        .map(|d| clean_short(&d, 80))
                        .unwrap_or_default(),
                    ts: tx.settled_at.unwrap_or(tx.created_at).as_secs() as i64,
                    payment_hash: tx.payment_hash,
                })
                .collect(),
            Err(_) => Vec::new(),
        };

        WalletState {
            configured: true,
            connected: true,
            alias,
            lud16,
            balance_sats: Some(bal),
            max_send_sats,
            error: String::new(),
            transactions,
        }
    }

    pub async fn pay_invoice(
        &self,
        raw_invoice: &str,
        amount_sats_override: Option<u64>,
        max_send_sats: u64,
    ) -> anyhow::Result<PayOutcome> {
        let invoice = clean_invoice(raw_invoice)?;
        let decoded_msats = bolt11_amount_msats(&invoice);
        let (effective_msats, req_amount_msats) = match (decoded_msats, amount_sats_override) {
            (Some(msats), _) => (msats, None),
            (None, Some(sats)) if sats > 0 => {
                let msats = sats
                    .checked_mul(1000)
                    .ok_or_else(|| anyhow::anyhow!("amount overflow"))?;
                (msats, Some(msats))
            }
            (None, _) => anyhow::bail!("enter an amount in sats for this zero-amount invoice"),
        };
        enforce_send_cap_msats(effective_msats, max_send_sats)?;

        let mut req = PayInvoiceRequest::new(invoice);
        req.amount = req_amount_msats;
        let resp = self
            .request(Request::pay_invoice(req), NWC_PAY_TIMEOUT)
            .await?
            .to_pay_invoice()
            .map_err(|e| anyhow::anyhow!("payment failed: {e}"))?;
        Ok(PayOutcome {
            amount_sats: effective_msats.div_ceil(1000),
            fee_sats: resp.fees_paid.unwrap_or(0) / 1000,
            preimage: resp.preimage,
        })
    }

    pub async fn make_invoice(
        &self,
        amount_sats: u64,
        description: Option<&str>,
    ) -> anyhow::Result<InvoiceOutcome> {
        if amount_sats == 0 {
            anyhow::bail!("enter an amount greater than 0 sats");
        }
        let desc = description
            .map(|d| clean_short(d, MAX_DESCRIPTION_CHARS))
            .filter(|d| !d.is_empty());
        let req = MakeInvoiceRequest {
            amount: amount_sats.saturating_mul(1000),
            description: desc,
            description_hash: None,
            expiry: Some(3600),
        };
        let resp = self
            .request(Request::make_invoice(req), NWC_READ_TIMEOUT)
            .await?
            .to_make_invoice()
            .map_err(|e| anyhow::anyhow!("could not create invoice: {e}"))?;
        Ok(InvoiceOutcome {
            invoice: resp.invoice,
            payment_hash: resp.payment_hash.unwrap_or_default(),
            amount_sats,
        })
    }
}

pub fn enforce_send_cap(amount_sats: u64, max_send_sats: u64) -> anyhow::Result<()> {
    let msats = amount_sats
        .checked_mul(1000)
        .ok_or_else(|| anyhow::anyhow!("amount overflow"))?;
    enforce_send_cap_msats(msats, max_send_sats)
}

pub fn enforce_send_cap_msats(amount_msats: u64, max_send_sats: u64) -> anyhow::Result<()> {
    if amount_msats == 0 {
        anyhow::bail!("payment amount must be greater than 0 sats");
    }
    if max_send_sats > 0 {
        let cap_msats = (max_send_sats as u128) * 1000;
        if (amount_msats as u128) > cap_msats {
            anyhow::bail!(
                "amount ({} sats) exceeds wallet_max_send_sats ({max_send_sats} sats in config.json)",
                amount_msats.div_ceil(1000)
            );
        }
    }
    Ok(())
}

pub fn is_bolt11_invoice(s: &str) -> bool {
    let t = s.trim().to_ascii_lowercase();
    let t = t.strip_prefix("lightning:").unwrap_or(&t);
    t.starts_with("lnbc") || t.starts_with("lntb") || t.starts_with("lnbcrt") || t.starts_with("lntbs")
}

pub fn clean_invoice(raw: &str) -> anyhow::Result<String> {
    let s = raw.trim();
    let s = s
        .strip_prefix("lightning:")
        .or_else(|| s.strip_prefix("LIGHTNING:"))
        .unwrap_or(s)
        .trim();
    if !is_bolt11_invoice(s) || s.len() < 20 || !s.bytes().all(|b| b.is_ascii_alphanumeric()) {
        anyhow::bail!("not a valid Lightning invoice");
    }
    Ok(s.to_ascii_lowercase())
}

/// Parse the exact amount (in millisatoshis) from a BOLT-11 invoice's
/// human-readable part. Returns `None` for zero-amount or malformed invoices.
pub fn bolt11_amount_msats(invoice: &str) -> Option<u64> {
    let lower = invoice.trim().to_ascii_lowercase();
    let inv = lower.strip_prefix("lightning:").unwrap_or(&lower);
    let sep = inv.rfind('1')?;
    let hrp = &inv[..sep];
    let rest = hrp
        .strip_prefix("lnbcrt")
        .or_else(|| hrp.strip_prefix("lntbs"))
        .or_else(|| hrp.strip_prefix("lnbc"))
        .or_else(|| hrp.strip_prefix("lntb"))?;
    if rest.is_empty() {
        return None;
    }
    let last = rest.chars().last()?;
    let (digits, mult) = if last.is_ascii_alphabetic() {
        (&rest[..rest.len() - 1], Some(last))
    } else {
        (rest, None)
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: u128 = digits.parse().ok()?;
    if n == 0 {
        return None;
    }
    // 1 BTC = 100_000_000_000 msat.
    let msats: u128 = match mult {
        None => n.checked_mul(100_000_000_000)?,
        Some('m') => n.checked_mul(100_000_000)?,
        Some('u') => n.checked_mul(100_000)?,
        Some('n') => n.checked_mul(100)?,
        Some('p') => {
            if n % 10 != 0 {
                return None;
            }
            n / 10
        }
        Some(_) => return None,
    };
    u64::try_from(msats).ok().filter(|&m| m > 0)
}

/// Parse the amount (in sats, rounding fractional msats up) from a BOLT-11 invoice.
#[cfg(test)]
pub fn bolt11_amount_sats(invoice: &str) -> Option<u64> {
    bolt11_amount_msats(invoice).map(|m| m.div_ceil(1000))
}

/// Validate a Lightning Address (`user@domain`).
pub fn validate_lud16(raw: &str) -> Option<(String, String)> {
    let s = raw.trim().to_ascii_lowercase();
    let (name, domain) = s.split_once('@')?;
    if name.is_empty() || domain.is_empty() || !domain.contains('.') {
        return None;
    }
    if name.len() > 64 || domain.len() > 253 {
        return None;
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        || !domain
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        || domain.starts_with('.')
        || domain.ends_with('.')
        || domain.contains("..")
    {
        return None;
    }
    Some((name.to_string(), domain.to_string()))
}

/// Resolve a Lightning Address (`user@domain`) into a BOLT-11 invoice for
/// `amount_sats` via hardened `curl` (no `~/.curlrc`, HTTPS only, no redirects,
/// URL passed on stdin). Verifies that the returned invoice matches `amount_sats`.
pub async fn resolve_lud16_invoice(
    lud16: &str,
    amount_sats: u64,
    comment: Option<&str>,
) -> anyhow::Result<String> {
    if amount_sats == 0 {
        anyhow::bail!("enter an amount greater than 0 sats");
    }
    let (name, domain) = validate_lud16(lud16)
        .ok_or_else(|| anyhow::anyhow!("not a valid Lightning address: {lud16}"))?;
    let meta_url = format!("https://{domain}/.well-known/lnurlp/{name}");
    let meta_bytes = fetch_https_json(&meta_url).await.map_err(|_| {
        anyhow::anyhow!("could not look up Lightning address {name}@{domain}")
    })?;
    let meta: Value = serde_json::from_slice(&meta_bytes)
        .map_err(|_| anyhow::anyhow!("invalid LNURL-pay response from {domain}"))?;
    if meta["status"].as_str() == Some("ERROR") {
        let reason = meta["reason"].as_str().unwrap_or("request rejected");
        anyhow::bail!("Lightning address error: {}", clean_short(reason, 120));
    }
    if meta["tag"].as_str() != Some("payRequest") {
        anyhow::bail!("LNURL-pay response from {domain} has invalid tag");
    }

    let callback = meta["callback"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("LNURL-pay response missing callback"))?;
    validate_lnurl_callback(callback)?;

    let amount_msats = amount_sats
        .checked_mul(1000)
        .ok_or_else(|| anyhow::anyhow!("amount overflow"))?;
    if let Some(min_msat) = meta["minSendable"].as_u64()
        && amount_msats < min_msat
    {
        anyhow::bail!(
            "amount is below {}'s minimum ({} sats)",
            lud16,
            min_msat.div_ceil(1000)
        );
    }
    if let Some(max_msat) = meta["maxSendable"].as_u64()
        && amount_msats > max_msat
    {
        anyhow::bail!(
            "amount exceeds {}'s maximum ({} sats)",
            lud16,
            max_msat / 1000
        );
    }

    let sep = if callback.contains('?') { '&' } else { '?' };
    let mut cb_url = format!("{callback}{sep}amount={amount_msats}");
    let comment_allowed = meta["commentAllowed"].as_u64().unwrap_or(0) as usize;
    if comment_allowed > 0
        && let Some(c) = comment.map(|s| clean_short(s, comment_allowed.min(MAX_DESCRIPTION_CHARS)))
        && !c.is_empty()
    {
        cb_url.push_str("&comment=");
        cb_url.push_str(&percent_encode_query(&c));
    }

    let inv_bytes = fetch_https_json(&cb_url)
        .await
        .map_err(|_| anyhow::anyhow!("could not fetch invoice from {domain}"))?;
    let inv_json: Value = serde_json::from_slice(&inv_bytes)
        .map_err(|_| anyhow::anyhow!("invalid invoice response from {domain}"))?;
    if inv_json["status"].as_str() == Some("ERROR") {
        let reason = inv_json["reason"].as_str().unwrap_or("request rejected");
        anyhow::bail!("invoice request rejected: {}", clean_short(reason, 120));
    }
    let pr = inv_json["pr"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("LNURL-pay response missing invoice"))?;
    let invoice = clean_invoice(pr)?;
    if bolt11_amount_msats(&invoice) != Some(amount_msats) {
        anyhow::bail!("received invoice amount does not match requested {amount_sats} sats");
    }
    Ok(invoice)
}

/// Ensure an LNURL-pay callback is a clean public HTTPS URL (no IP literals,
/// localhost, credentials, or characters that could escape curl `-K -` quoting).
pub fn validate_lnurl_callback(callback: &str) -> anyhow::Result<()> {
    if !callback.starts_with("https://")
        || callback
            .chars()
            .any(|c| c.is_control() || c == '"' || c == '\\' || c.is_whitespace())
    {
        anyhow::bail!("LNURL-pay callback URL is not valid HTTPS");
    }
    let parsed = Url::parse(callback)
        .map_err(|_| anyhow::anyhow!("LNURL-pay callback URL is malformed"))?;
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        anyhow::bail!("LNURL-pay callback URL is not valid HTTPS");
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("LNURL-pay callback URL missing host"))?
        .to_ascii_lowercase();
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || !host.contains('.')
        || host.starts_with('[')
        || host.parse::<std::net::IpAddr>().is_ok()
    {
        anyhow::bail!("LNURL-pay callback host is not allowed");
    }
    Ok(())
}

async fn fetch_https_json(url: &str) -> anyhow::Result<Vec<u8>> {
    let args = [
        "-q",
        "-fsS",
        "--proto",
        "=https",
        "--max-redirs",
        "0",
        "--max-time",
        "8",
        "--max-filesize",
        "65536",
        "-K",
        "-",
    ];
    let mut child = tokio::process::Command::new("curl")
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let line = format!("url = \"{url}\"\n");
        stdin.write_all(line.as_bytes()).await?;
    }
    let out = child.wait_with_output().await?;
    if !out.status.success() {
        anyhow::bail!("HTTPS request failed");
    }
    Ok(out.stdout)
}

fn percent_encode_query(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn clean_short(s: &str, max_chars: usize) -> String {
    let one_line: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    one_line
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max_chars)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bolt11_amounts_parse_correctly() {
        assert_eq!(bolt11_amount_sats("lnbc10u1p0abcdef"), Some(1_000));
        assert_eq!(bolt11_amount_sats("lightning:LNBC50u1p0abcdef"), Some(5_000));
        assert_eq!(bolt11_amount_sats("lnbc2500n1p0abcdef"), Some(250));
        assert_eq!(bolt11_amount_sats("lnbc1m1p0abcdef"), Some(100_000));
        assert_eq!(bolt11_amount_sats("lnbc210000p1p0abcdef"), Some(21));
        assert_eq!(bolt11_amount_sats("lntb500u1p0abcdef"), Some(50_000));
        assert_eq!(bolt11_amount_sats("lnbc1p0abcdef"), None); // zero-amount
        assert_eq!(bolt11_amount_sats("notaninvoice"), None);
        // Sub-sat precision: 100,500 msat = 100.5 sats -> exact msats preserved & rounded up for sats.
        assert_eq!(bolt11_amount_msats("lnbc1005000p1p0abcdef"), Some(100_500));
        assert_eq!(bolt11_amount_sats("lnbc1005000p1p0abcdef"), Some(101));
        assert!(enforce_send_cap_msats(100_500, 100).is_err());
        assert!(enforce_send_cap_msats(100_000, 100).is_ok());
    }

    #[test]
    fn lnurl_callback_validation_blocks_unsafe_urls() {
        assert!(validate_lnurl_callback("https://getalby.com/lnurlp/alice/callback").is_ok());
        assert!(validate_lnurl_callback("http://getalby.com/callback").is_err());
        assert!(validate_lnurl_callback("https://127.0.0.1/callback").is_err());
        assert!(validate_lnurl_callback("https://localhost/callback").is_err());
        assert!(validate_lnurl_callback("https://foo.local/callback").is_err());
        assert!(validate_lnurl_callback("https://user:pass@getalby.com/callback").is_err());
        assert!(validate_lnurl_callback("https://getalby.com/cb\" -o /tmp/x").is_err());
    }

    #[test]
    fn lud16_validation_rejects_bad_inputs() {
        assert_eq!(
            validate_lud16("Alice@Example.com"),
            Some(("alice".to_string(), "example.com".to_string()))
        );
        assert!(validate_lud16("alice@localhost").is_none());
        assert!(validate_lud16("alice@ex..com").is_none());
        assert!(validate_lud16("https://evil.com/a@b.com").is_none());
        assert!(validate_lud16("alice@example.com/path").is_none());
    }

    #[test]
    fn send_cap_enforced() {
        assert!(enforce_send_cap(500, 1000).is_ok());
        assert!(enforce_send_cap(1000, 1000).is_ok());
        assert!(enforce_send_cap(1001, 1000).is_err());
        assert!(enforce_send_cap(500_000, 0).is_ok());
        assert!(enforce_send_cap(0, 1000).is_err());
    }

    #[test]
    fn nwc_uri_validation_requires_wss_and_secret() {
        let keys = Keys::generate();
        let secret = Keys::generate().secret_key().to_secret_hex();
        let good = format!(
            "nostr+walletconnect://{}?relay=wss://relay.getalby.com/v1&secret={secret}&lud16=me@getalby.com",
            keys.public_key().to_hex()
        );
        let (uri, relays) = parse_and_validate_uri(&good).unwrap();
        assert_eq!(relays, vec!["wss://relay.getalby.com/v1"]);
        assert_eq!(uri.lud16.as_deref(), Some("me@getalby.com"));

        let bad_scheme = format!(
            "nostr+walletconnect://{}?relay=ws://remote.example&secret={secret}",
            keys.public_key().to_hex()
        );
        assert!(parse_and_validate_uri(&bad_scheme).is_err());
        assert!(parse_and_validate_uri("https://example.com").is_err());
    }

    #[test]
    fn query_percent_encoding() {
        assert_eq!(percent_encode_query("coffee & cake"), "coffee%20%26%20cake");
        assert_eq!(percent_encode_query("ok-1_2.3~"), "ok-1_2.3~");
    }
}
