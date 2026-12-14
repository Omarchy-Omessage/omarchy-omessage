//! The background service: keeps relay connections, unwraps NIP-17 gift
//! wraps addressed to this device, stores messages, sends notifications and
//! answers the QML panel over a unix socket.

use std::collections::HashSet;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nostr::nips::{nip17, nip65};
use nostr_sdk::prelude::*;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::broadcast;

use crate::config::Config;
use crate::store::{NewMessage, Store};
use crate::wallet::{NwcWallet, WalletState};
use crate::{identity, paths, wallet};

const SNAPSHOT_MESSAGES: usize = 200;
/// Largest message we send or store, in bytes. Relays commonly cap whole
/// events at 64-128 KiB and a gift wrap roughly doubles the size, so this
/// keeps us well inside every relay's limit and bounds what a sender can
/// make us store per message.
const MAX_MESSAGE_BYTES: usize = 16 * 1024;
/// Largest request line accepted on the control socket.
const MAX_REQUEST_BYTES: u64 = 256 * 1024;
/// Longest profile name we keep for a contact.
const MAX_NAME_CHARS: usize = 64;
const INBOX_CACHE_SECS: i64 = 3600;
/// Retry missed profile lookups after an hour; refresh known profiles weekly.
const PROFILE_MISS_RETRY_SECS: i64 = 3600;
const PROFILE_REFRESH_SECS: i64 = 7 * 86_400;
/// Give up on a pending self-copy wrap after this many failed publish attempts.
const SELF_WRAP_MAX_ATTEMPTS: i64 = 8;
/// How long a handled gift wrap id is remembered.
const SEEN_WRAP_MAX_AGE_SECS: i64 = 30 * 86_400;

/// Message requests kept at once, and messages kept per request.
const MAX_REQUESTS: usize = 50;
const MAX_REQUEST_MESSAGES: usize = 20;

/// A newly stored message: whose conversation, and the notification to show.
struct Incoming {
    peer: PublicKey,
    notice: Option<(String, String)>,
}

/// What a watcher needs to refresh.
#[derive(Clone, Debug)]
enum Change {
    Status,
    Peer(String),
}

pub struct App {
    keys: Keys,
    me: PublicKey,
    /// Connections to your own relays (`inbox_relays` and `relays`). They
    /// subscribe to gift wraps addressed to you and are the only ones that
    /// answer NIP-42 AUTH with your key. They never look anyone up and never
    /// carry messages to other people.
    client: Client,
    /// Connections for lookups (profiles, other people's relay lists). They
    /// never authenticate and never ask for anything addressed to you.
    lookup: Client,
    store: Mutex<Store>,
    /// Hex pubkey of the conversation currently focused in an open panel, so
    /// desktop notifications stay quiet while actively chatting in that thread.
    focused_peer: Mutex<Option<String>>,
    /// Optional NWC (NIP-47) wallet running on its own isolated relay pool.
    wallet: tokio::sync::Mutex<Option<NwcWallet>>,
    wallet_state: Mutex<WalletState>,
    cfg: Config,
    changed: broadcast::Sender<Change>,
    started: Timestamp,
}

pub async fn run() -> anyhow::Result<()> {
    let cfg = Config::load()?;
    let (keys, created) = identity::load_or_create()?;
    let me = keys.public_key();
    let store = Store::open()?;
    let _ = store.fail_pending();

    // Control socket first, so a second instance fails fast.
    paths::private_dir(&paths::runtime_dir())?;
    let sock = paths::socket_path();
    if sock.exists() {
        if UnixStream::connect(&sock).await.is_ok() {
            anyhow::bail!("omessaged is already running ({})", sock.display());
        }
        let _ = std::fs::remove_file(&sock);
    }
    let listener = UnixListener::bind(&sock)?;
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;

    let client = Client::builder()
        .authenticator(SignerAuthenticator::new(keys.clone()))
        .build();
    for url in cfg.reader_relays() {
        if let Err(e) = client.add_relay(url.as_str()).await {
            eprintln!("omessaged: skipping relay {url}: {e}");
        }
    }
    let lookup = Client::default();
    for url in cfg.lookup_relays() {
        if let Err(e) = lookup.add_relay(url.as_str()).await {
            eprintln!("omessaged: skipping relay {url}: {e}");
        }
    }

    let (changed, _) = broadcast::channel(64);
    let max_send = cfg.wallet_max_send_sats;
    let app = Arc::new(App {
        keys,
        me,
        client,
        lookup,
        store: Mutex::new(store),
        focused_peer: Mutex::new(None),
        wallet: tokio::sync::Mutex::new(None),
        wallet_state: Mutex::new(WalletState::unconfigured(max_send)),
        cfg,
        changed,
        started: Timestamp::now(),
    });
    eprintln!(
        "omessaged: {} identity {}",
        if created { "created" } else { "loaded" },
        identity::npub(&me)
    );

    // Notifications must be subscribed before the REQ goes out.
    let mut notifications = app.client.notifications();
    {
        let app = app.clone();
        tokio::spawn(async move {
            while let Some(n) = notifications.next().await {
                if let ClientNotification::Event { event, .. } = n {
                    // One task per event: a panic loses that event, not the
                    // whole receive loop.
                    let app = app.clone();
                    let _ = tokio::spawn(async move { app.handle_event(&event).await }).await;
                }
            }
        });
    }

    tokio::join!(
        app.client.connect().and_wait(Duration::from_secs(8)),
        app.lookup.connect().and_wait(Duration::from_secs(8)),
    );
    app.subscribe().await;
    {
        let app = app.clone();
        tokio::spawn(async move { app.publish_inbox_list().await });
    }
    {
        let app = app.clone();
        tokio::spawn(async move { app.init_wallet().await });
    }
    {
        let app = app.clone();
        tokio::spawn(app.housekeeping());
    }

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                if let Ok((stream, _)) = accepted {
                    let app = app.clone();
                    tokio::spawn(async move { let _ = app.serve(stream).await; });
                }
            }
            _ = tokio::signal::ctrl_c() => break,
            _ = term.recv() => break,
        }
    }
    let _ = std::fs::remove_file(&sock);
    if let Some(w) = app.wallet.lock().await.take() {
        w.shutdown().await;
    }
    tokio::join!(app.client.shutdown(), app.lookup.shutdown());
    Ok(())
}

impl App {
    /// The store, even if an earlier panic poisoned the lock: every write is
    /// a single SQLite statement, so the data is still consistent.
    fn db(&self) -> std::sync::MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Relay status or other top-level state changed.
    fn notify_changed(&self) {
        let _ = self.changed.send(Change::Status);
    }

    /// One conversation changed (or was removed).
    fn notify_peer(&self, pk: &PublicKey) {
        let _ = self.changed.send(Change::Peer(pk.to_hex()));
    }

    fn set_focused(&self, peer_hex: Option<String>) {
        *self.focused_peer.lock().unwrap_or_else(|e| e.into_inner()) = peer_hex;
    }

    fn is_focused(&self, peer_hex: &str) -> bool {
        self.focused_peer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_deref()
            == Some(peer_hex)
    }

    async fn subscribe(&self) {
        // Gift wraps carry randomized timestamps up to two days in the past,
        // so look back three days from the last time we were running.
        let last_seen: u64 = {
            let st = self.db();
            st.kv_get("last_seen").ok().flatten().and_then(|v| v.parse().ok())
        }
        .unwrap_or_else(|| Timestamp::now().as_secs());
        let since = Timestamp::from(last_seen.saturating_sub(3 * 86_400));
        let filter = Filter::new().kind(Kind::GiftWrap).pubkey(self.me).since(since);
        match self.client.subscribe(filter).await {
            Ok(out) => eprintln!("omessaged: subscribed on {} relays", out.success.len()),
            Err(e) => eprintln!("omessaged: subscribe failed: {e}"),
        }
    }

    async fn publish_inbox_list(&self) {
        let relays: Vec<RelayUrl> = self
            .cfg
            .inbox_relays
            .iter()
            .filter_map(|r| RelayUrl::parse(r).ok())
            .collect();
        if relays.is_empty() {
            return;
        }
        let event = match nip17::InboxRelayList::new(relays)
            .into_event_builder()
            .finalize(&self.keys)
        {
            Ok(e) => e,
            Err(e) => return eprintln!("omessaged: could not sign inbox list: {e}"),
        };
        // Your own relays get it over your (authenticated) connections;
        // discovery relays get it from a one-off connection that doesn't
        // authenticate, so the lookup connections never carry your key.
        let mine = self.cfg.reader_relays();
        let others: Vec<String> = self
            .cfg
            .all_relays()
            .into_iter()
            .filter(|r| !mine.contains(r))
            .collect();
        let mut ok = 0;
        match self.client.send_event(&event).to(mine.iter().map(|s| s.as_str())).await {
            Ok(out) => ok += out.success.len(),
            Err(e) => eprintln!("omessaged: inbox list publish failed: {e}"),
        }
        if !others.is_empty() {
            match publish_once(&event, &others, None).await {
                Ok((accepted, _)) => ok += accepted.len(),
                Err(e) => eprintln!("omessaged: inbox list publish failed: {e}"),
            }
        }
        eprintln!("omessaged: published kind 10050 inbox list to {ok} relays");
    }

    /// Every 5 s: watch relay status. Every minute: remember we were
    /// running and fetch missing profiles. Every hour: prune seen wraps. Each
    /// round runs in its own task, so a panic skips one round and no more.
    async fn housekeeping(self: Arc<Self>) {
        let mut last_sig = String::new();
        let mut tick: u64 = 0;
        loop {
            let app = self.clone();
            let prev = last_sig.clone();
            if let Ok(sig) = tokio::spawn(async move { app.housekeeping_round(tick, prev).await }).await {
                last_sig = sig;
            }
            tick += 1;
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }

    async fn housekeeping_round(&self, tick: u64, last_sig: String) -> String {
        let sig = self.relay_signature().await;
        if sig != last_sig {
            self.notify_changed();
        }
        self.flush_due_self_wraps().await;
        if tick.is_multiple_of(12) {
            let _ = self.db().kv_set("last_seen", &Timestamp::now().as_secs().to_string());
            self.fetch_profiles().await;
            self.refresh_wallet_if_connected().await;
        }
        if tick.is_multiple_of(720) {
            let _ = self.db().prune_seen(SEEN_WRAP_MAX_AGE_SECS);
        }
        sig
    }

    /// Publish any delayed self-copy wraps whose send window has arrived.
    /// Persisted in SQLite so a restart or suspend during the 5–60s privacy
    /// delay never silently drops a backup copy.
    async fn flush_due_self_wraps(&self) {
        if self.cfg.inbox_relays.is_empty() {
            return;
        }
        let now = Timestamp::now().as_secs() as i64;
        let due = match self.db().due_self_wraps(now) {
            Ok(rows) if !rows.is_empty() => rows,
            _ => return,
        };
        let mine: Vec<&str> = self.cfg.inbox_relays.iter().map(|s| s.as_str()).collect();
        for (id, event_json, attempts) in due {
            let Ok(event) = Event::from_json(&event_json) else {
                let _ = self.db().remove_self_wrap(&id);
                continue;
            };
            match self.client.send_event(&event).to(mine.iter().copied()).await {
                Ok(out) if !out.success.is_empty() => {
                    let _ = self.db().remove_self_wrap(&id);
                }
                _ => {
                    let backoff = 30i64.saturating_mul(1i64 << attempts.clamp(0, 6));
                    let _ = self.db().bump_self_wrap(&id, now + backoff, SELF_WRAP_MAX_ATTEMPTS);
                }
            }
        }
    }

    async fn relay_signature(&self) -> String {
        let v: Vec<String> = self
            .relay_statuses()
            .await
            .iter()
            .map(|(u, s)| format!("{u}={s}"))
            .collect();
        v.join(",")
    }

    /// Every relay with its status, sorted by URL. A relay in both pools
    /// shows the status of your own (reading) connection.
    async fn relay_statuses(&self) -> Vec<(String, RelayStatus)> {
        let mut map: std::collections::BTreeMap<String, RelayStatus> = std::collections::BTreeMap::new();
        for (u, r) in self.lookup.relays().await {
            map.insert(u.to_string(), r.status());
        }
        for (u, r) in self.client.relays().await {
            map.insert(u.to_string(), r.status());
        }
        map.into_iter().collect()
    }

    async fn fetch_profiles(&self) {
        let missing: Vec<PublicKey> = {
            let st = self.db();
            st.contacts_needing_profile(PROFILE_MISS_RETRY_SECS, PROFILE_REFRESH_SECS)
                .unwrap_or_default()
        }
        .iter()
        .filter_map(|h| PublicKey::from_hex(h).ok())
        .collect();
        if missing.is_empty() {
            return;
        }
        let filter = Filter::new().kind(Kind::Metadata).authors(missing.clone());
        let events = match self.lookup.fetch_events(filter).timeout(Duration::from_secs(6)).await {
            Ok(e) => e,
            Err(_) => return,
        };
        let st = self.db();
        let mut found = HashSet::new();
        let mut sorted: Vec<&Event> = events.iter().collect();
        sorted.sort_by_key(|e| e.created_at);
        for ev in sorted {
            if let Ok(meta) = Metadata::from_json(&ev.content) {
                let name = meta
                    .display_name
                    .filter(|s| !s.is_empty())
                    .or(meta.name)
                    .unwrap_or_default();
                let name = clean_name(&name);
                let lud16 = meta
                    .lud16
                    .as_deref()
                    .and_then(wallet::validate_lud16)
                    .map(|(n, d)| format!("{n}@{d}"))
                    .unwrap_or_default();
                let _ = st.set_profile_info(&ev.pubkey.to_hex(), &name, &lud16);
                found.insert(ev.pubkey);
            }
        }
        // Record the attempt without wiping an existing name; misses retry after
        // PROFILE_MISS_RETRY_SECS instead of being forgotten forever.
        for pk in missing.iter().filter(|p| !found.contains(*p)) {
            let _ = st.touch_profile_fetched(&pk.to_hex());
        }
        drop(st);
        if !found.is_empty() {
            for pk in &found {
                self.notify_peer(pk);
            }
        }
    }

    async fn handle_event(&self, event: &Event) {
        if event.kind != Kind::GiftWrap {
            return;
        }
        let wrap_id = event.id.to_hex();
        if self.db().wrap_is_seen(&wrap_id).unwrap_or(true) {
            return;
        }
        match self.store_wrap(event) {
            Ok(stored) => {
                // Only now is the wrap done with; a failed write above leaves
                // it unseen so the next delivery retries it.
                let _ = self.db().mark_wrap_seen(&wrap_id);
                if let Some(incoming) = stored {
                    if let Some((title, body)) = incoming.notice {
                        tokio::spawn(async move { notify(&title, &body).await });
                    }
                    self.notify_peer(&incoming.peer);
                }
            }
            Err(e) => eprintln!("omessaged: could not store message from {}: {e}", event.id),
        }
    }

    /// Unwrap and store one gift wrap. `Ok(None)`: nothing to store (not
    /// for us, invalid, blocked, duplicate). `Ok(Some(_))`: a new message.
    /// `Err`: the database failed and the wrap should be retried.
    fn store_wrap(&self, event: &Event) -> anyhow::Result<Option<Incoming>> {
        let gift = match UnwrappedGift::from_gift_wrap(&self.keys, event) {
            Ok(g) => g,
            Err(e) => {
                eprintln!("omessaged: could not unwrap {}: {e}", event.id);
                return Ok(None);
            }
        };
        let mut rumor = gift.rumor;
        if rumor.kind != Kind::PrivateDirectMessage || rumor.pubkey != gift.sender {
            return Ok(None);
        }
        if rumor.content.len() > MAX_MESSAGE_BYTES {
            eprintln!(
                "omessaged: dropped an oversized message ({} bytes)",
                rumor.content.len()
            );
            return Ok(None);
        }
        // The sender picks created_at; never store it in the future, where it
        // would pin a conversation to the top of the list. (The rumor itself
        // stays untouched so its id, our dedupe key, is stable.)
        let created_at = rumor.created_at.min(Timestamp::now());
        let outgoing = gift.sender == self.me;
        let peer = if outgoing {
            match rumor.tags.public_keys().find(|p| *p != self.me) {
                Some(p) => p,
                None => self.me, // note to self
            }
        } else {
            gift.sender
        };
        rumor.ensure_id();
        let id = rumor.id.map(|i| i.to_hex()).unwrap_or_else(|| event.id.to_hex());
        let peer_hex = peer.to_hex();
        // Strangers land in message requests; blocked senders are dropped.
        // Anything we sent ourselves makes the peer a contact.
        let (known, is_request) = {
            let st = self.db();
            if !outgoing && st.is_blocked(&peer_hex)? {
                return Ok(None);
            }
            let known = st.contact_state(&peer_hex)?;
            (known, !outgoing && known != Some(true))
        };
        let inserted = self.db().insert_message(
            &NewMessage {
                id: &id,
                peer: &peer_hex,
                outgoing,
                content: &rumor.content,
                created_at: created_at.as_secs() as i64,
                status: if outgoing { "sent" } else { "received" },
            },
            !is_request,
        )?;
        if !inserted {
            return Ok(None);
        }
        if is_request {
            self.db().trim_requests(&peer_hex, MAX_REQUEST_MESSAGES, MAX_REQUESTS)?;
        }
        let recent = created_at.as_secs() + 600 >= self.started.as_secs();
        let focused = self.is_focused(&peer_hex);
        let notice = if outgoing || !recent || !self.cfg.notifications || focused {
            None
        } else if is_request {
            // One generic notice per new sender, with nothing they control.
            known.is_none().then(|| {
                (
                    "New message request".to_string(),
                    "Open Omessage to review it.".to_string(),
                )
            })
        } else {
            Some((self.display_name(&peer), rumor.content.clone()))
        };
        Ok(Some(Incoming { peer, notice }))
    }

    fn display_name(&self, pk: &PublicKey) -> String {
        self.db()
            .conversations(1, Some(&pk.to_hex()), &npub_of)
            .ok()
            .and_then(|cs| cs.into_iter().next())
            .and_then(|c| c["name"].as_str().map(|s| s.to_string()))
            .unwrap_or_else(|| crate::store::short_npub(&identity::npub(pk)))
    }

    async fn inbox_relays_for(&self, pk: &PublicKey) -> Vec<String> {
        let hex = pk.to_hex();
        if let Ok(Some(cached)) = self.db().cached_inbox(&hex, INBOX_CACHE_SECS)
            && !cached.is_empty()
        {
            return cached;
        }
        let mut relays: Vec<String> = Vec::new();
        let filter = Filter::new().kind(Kind::InboxRelays).author(*pk).limit(5);
        if let Ok(events) = self.lookup.fetch_events(filter).timeout(Duration::from_secs(6)).await
            && let Some(ev) = events.iter().max_by_key(|e| e.created_at)
        {
            relays = nip17::extract_relay_list(ev).map(|u| u.to_string()).collect();
        }
        if relays.is_empty() {
            // Fall back to the NIP-65 read relays, then to our own relays.
            let filter = Filter::new().kind(Kind::RelayList).author(*pk).limit(5);
            if let Ok(events) = self.lookup.fetch_events(filter).timeout(Duration::from_secs(6)).await
                && let Some(ev) = events.iter().max_by_key(|e| e.created_at)
            {
                relays = nip65::extract_relay_list(ev)
                    .filter(|(_, m)| !matches!(m, Some(RelayMetadata::Write)))
                    .map(|(u, _)| u.to_string())
                    .collect();
            }
        }
        relays.retain(|r| r.starts_with("wss://"));
        relays.truncate(5);
        if relays.is_empty() {
            return self.cfg.relays.clone();
        }
        let _ = self.db().cache_inbox(&hex, &relays);
        relays
    }

    pub async fn send(&self, to: &str, text: &str) -> anyhow::Result<Value> {
        let text = text.trim_end();
        if text.trim().is_empty() {
            anyhow::bail!("message is empty");
        }
        if text.len() > MAX_MESSAGE_BYTES {
            anyhow::bail!(
                "message is too long ({} bytes; the limit is {MAX_MESSAGE_BYTES})",
                text.len()
            );
        }
        let (pk, nip05) = resolve(to).await?;
        // Messaging someone is the clearest way to say you want to hear back.
        self.db().unblock(&pk.to_hex())?;
        if let Some(n) = nip05 {
            self.db().set_contact(&pk.to_hex(), None, Some(&n))?;
        }

        let mut rumor = EventBuilder::new(Kind::PrivateDirectMessage, text)
            .tag(Tag::public_key(pk))
            .finalize_unsigned(self.me);
        rumor.ensure_id();
        let id = rumor.id.map(|i| i.to_hex()).unwrap_or_default();
        {
            let st = self.db();
            st.insert_message(
                &NewMessage {
                    id: &id,
                    peer: &pk.to_hex(),
                    outgoing: true,
                    content: text,
                    created_at: rumor.created_at.as_secs() as i64,
                    status: "sending",
                },
                true,
            )?;
            st.mark_read(&pk.to_hex())?;
        }
        self.notify_peer(&pk);
        self.deliver(pk, rumor, id).await
    }

    /// Send a failed outgoing message again. The rumor is rebuilt from the
    /// stored text and timestamp, so it keeps the same id.
    pub async fn retry(&self, id: &str) -> anyhow::Result<Value> {
        let (peer, content, created_at, status) = self
            .db()
            .outgoing_message(id)?
            .ok_or_else(|| anyhow::anyhow!("no outgoing message {id}"))?;
        if status != "failed" {
            anyhow::bail!("message is {status}, not failed");
        }
        let pk = PublicKey::from_hex(&peer)?;
        let mut rumor = EventBuilder::new(Kind::PrivateDirectMessage, content)
            .tag(Tag::public_key(pk))
            .custom_created_at(Timestamp::from(created_at.max(0) as u64))
            .finalize_unsigned(self.me);
        rumor.ensure_id();
        let new_id = rumor.id.map(|i| i.to_hex()).unwrap_or_default();
        if new_id != id {
            anyhow::bail!("could not rebuild message {id}");
        }
        self.db().set_status(id, "sending")?;
        // Re-discover the recipient's inbox relays on retry instead of hitting
        // stale cached relays that may have just rejected or dropped the send.
        let _ = self.db().invalidate_inbox(&peer);
        self.notify_peer(&pk);
        self.deliver(pk, rumor, new_id).await
    }

    /// Gift-wrap and publish a stored outgoing message. Whatever happens, the
    /// message ends up "sent" or "failed", never stuck in "sending".
    async fn deliver(&self, pk: PublicKey, rumor: UnsignedEvent, id: String) -> anyhow::Result<Value> {
        let result = self.publish(pk, rumor).await;
        let status = match &result {
            Ok((accepted, _, _)) if !accepted.is_empty() => "sent",
            _ => "failed",
        };
        self.db().set_status(&id, status)?;
        if status == "failed" {
            let _ = self.db().invalidate_inbox(&pk.to_hex());
        }
        self.notify_peer(&pk);
        let (accepted, errors) = match result {
            Ok((accepted, errors, self_wrap)) => {
                // Persist our own copy (for restore) and publish it after a
                // random delay from housekeeping so a relay that gets both
                // wraps can't pair them by timing, and restarts don't drop it.
                if status == "sent" {
                    let send_after = (Timestamp::now().as_secs() + self_copy_delay_secs()) as i64;
                    let _ = self
                        .db()
                        .enqueue_self_wrap(&self_wrap.id.to_hex(), &self_wrap.as_json(), send_after);
                }
                (accepted, errors)
            }
            Err(e) => (vec![], vec![e.to_string()]),
        };
        Ok(json!({
            "ok": status == "sent",
            "id": id,
            "to": identity::npub(&pk),
            "status": status,
            "relays": accepted,
            "errors": errors,
        }))
    }

    /// Publish the recipient's wrap. Returns (relays that accepted, per-relay
    /// errors, our own copy to store on our inbox relays).
    async fn publish(&self, pk: PublicKey, rumor: UnsignedEvent) -> anyhow::Result<(Vec<String>, Vec<String>, Event)> {
        let to_wrap = GiftWrapBuilder::new(pk, rumor.clone()).finalize(&self.keys)?;
        let self_wrap = GiftWrapBuilder::new(self.me, rumor).finalize(&self.keys)?;
        let _ = self.db().mark_wrap_seen(&self_wrap.id.to_hex());

        let targets = self.inbox_relays_for(&pk).await;
        // A fresh connection per message: if a relay asks for NIP-42 AUTH it
        // gets a throwaway key, never yours, so it can't tie this wrap (and
        // its recipient) to you.
        let (accepted, errors) = publish_once(&to_wrap, &targets, Some(Keys::generate())).await?;
        Ok((accepted, errors, self_wrap))
    }

    /// Everything the panel shows: top-level state plus every conversation.
    pub async fn snapshot(&self) -> Value {
        let mut v = self.state("snapshot").await;
        v["conversations"] = Value::from(
            self.db()
                .conversations(SNAPSHOT_MESSAGES, None, &npub_of)
                .unwrap_or_default(),
        );
        v
    }

    /// An incremental update: top-level state, the full conversation order
    /// (npubs only, so removals show up), and only the conversations in
    /// `peers` (hex keys) that still exist.
    async fn update(&self, peers: &HashSet<String>) -> Value {
        let mut v = self.state("update").await;
        let st = self.db();
        let mut changed = Vec::new();
        for hex in peers {
            changed.extend(
                st.conversations(SNAPSHOT_MESSAGES, Some(hex), &npub_of)
                    .unwrap_or_default(),
            );
        }
        v["order"] = Value::from(st.conversation_order(&npub_of).unwrap_or_default());
        v["conversations"] = Value::from(changed);
        v
    }

    async fn state(&self, kind: &str) -> Value {
        let relays = self.relay_statuses().await;
        let list: Vec<Value> = relays
            .iter()
            .map(|(u, s)| json!({"url": u, "status": s.to_string()}))
            .collect();
        let connected = relays.iter().filter(|(_, s)| *s == RelayStatus::Connected).count();
        let st = self.db();
        let wallet_json = self
            .wallet_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .to_json();
        json!({
            "type": kind,
            "version": env!("CARGO_PKG_VERSION"),
            "me": { "npub": identity::npub(&self.me), "hex": self.me.to_hex() },
            "relays": list,
            "connected": connected,
            "inboxRelays": self.cfg.inbox_relays,
            "unread": st.unread_total().unwrap_or(0),
            "requests": st.request_count().unwrap_or(0),
            "wallet": wallet_json,
        })
    }

    fn set_wallet_state(&self, next: WalletState) {
        *self.wallet_state.lock().unwrap_or_else(|e| e.into_inner()) = next;
    }

    async fn init_wallet(&self) {
        let Ok(Some(uri)) = wallet::load_uri() else {
            return;
        };
        let lud16 = wallet::parse_and_validate_uri(&uri)
            .ok()
            .and_then(|(u, _)| u.lud16)
            .unwrap_or_default();
        match NwcWallet::connect(&uri).await {
            Ok(w) => {
                let state = w.refresh(self.cfg.wallet_max_send_sats).await;
                let mut guard = self.wallet.lock().await;
                if let Some(old) = guard.replace(w) {
                    old.shutdown().await;
                }
                drop(guard);
                self.set_wallet_state(state);
                self.notify_changed();
            }
            Err(e) => {
                eprintln!("omessaged: wallet connect failed: {e}");
                self.set_wallet_state(WalletState::disconnected(
                    self.cfg.wallet_max_send_sats,
                    lud16,
                    e.to_string(),
                ));
                self.notify_changed();
            }
        }
    }

    async fn refresh_wallet_if_connected(&self) {
        let has_client = self.wallet.lock().await.is_some();
        if !has_client {
            if paths::wallet_path().exists() {
                self.init_wallet().await;
            }
            return;
        }
        let guard = self.wallet.lock().await;
        if let Some(w) = guard.as_ref() {
            let next = w.refresh(self.cfg.wallet_max_send_sats).await;
            drop(guard);
            let changed = {
                let cur = self.wallet_state.lock().unwrap_or_else(|e| e.into_inner());
                cur.balance_sats != next.balance_sats
                    || cur.connected != next.connected
                    || cur.transactions.len() != next.transactions.len()
                    || cur.transactions.first().map(|t| &t.payment_hash)
                        != next.transactions.first().map(|t| &t.payment_hash)
            };
            self.set_wallet_state(next);
            if changed {
                self.notify_changed();
            }
        }
    }

    async fn wallet_connect(&self, raw_uri: &str) -> anyhow::Result<Value> {
        let w = NwcWallet::connect(raw_uri).await?;
        let state = w.refresh(self.cfg.wallet_max_send_sats).await;
        if !state.connected {
            let err = if state.error.is_empty() {
                "could not reach NWC wallet".to_string()
            } else {
                state.error
            };
            w.shutdown().await;
            anyhow::bail!("{err}");
        }
        wallet::save_uri(raw_uri)?;
        let mut guard = self.wallet.lock().await;
        if let Some(old) = guard.replace(w) {
            old.shutdown().await;
        }
        drop(guard);
        let json_state = state.to_json();
        self.set_wallet_state(state);
        self.notify_changed();
        Ok(json!({"ok": true, "wallet": json_state}))
    }

    async fn wallet_disconnect(&self) -> anyhow::Result<Value> {
        if let Some(old) = self.wallet.lock().await.take() {
            old.shutdown().await;
        }
        wallet::remove_uri()?;
        self.set_wallet_state(WalletState::unconfigured(self.cfg.wallet_max_send_sats));
        self.notify_changed();
        Ok(json!({"ok": true}))
    }

    async fn wallet_refresh(&self) -> anyhow::Result<Value> {
        let has_client = self.wallet.lock().await.is_some();
        if !has_client {
            self.init_wallet().await;
        } else {
            let guard = self.wallet.lock().await;
            if let Some(w) = guard.as_ref() {
                let next = w.refresh(self.cfg.wallet_max_send_sats).await;
                drop(guard);
                self.set_wallet_state(next);
                self.notify_changed();
            }
        }
        let state = self
            .wallet_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .to_json();
        Ok(json!({"ok": true, "wallet": state}))
    }

    async fn wallet_pay(
        self: &Arc<Self>,
        target: &str,
        amount_sats: Option<u64>,
        comment: Option<&str>,
        notify_peer: Option<&str>,
    ) -> anyhow::Result<Value> {
        let target = target.trim();
        if target.is_empty() {
            anyhow::bail!("enter a Lightning invoice (lnbc…) or address (name@domain)");
        }
        let max_send = self.cfg.wallet_max_send_sats;

        // Resolve LNURL-pay outside the wallet lock.
        let (invoice, invoice_amount_override) = if wallet::is_bolt11_invoice(target) {
            (target.to_string(), amount_sats)
        } else if wallet::validate_lud16(target).is_some() {
            let sats = amount_sats.ok_or_else(|| anyhow::anyhow!("enter an amount in sats"))?;
            wallet::enforce_send_cap(sats, max_send)?;
            let inv = wallet::resolve_lud16_invoice(target, sats, comment).await?;
            (inv, None)
        } else {
            anyhow::bail!("enter a Lightning invoice (lnbc…) or address (name@domain)");
        };

        let outcome = {
            let guard = self.wallet.lock().await;
            let Some(w) = guard.as_ref() else {
                anyhow::bail!("no NWC wallet connected");
            };
            w.pay_invoice(&invoice, invoice_amount_override, max_send).await?
        };

        // Return the settled payment immediately so a slow balance refresh or
        // DM relay can never cause the RPC client to time out and risk a retry.
        {
            let app = Arc::clone(self);
            tokio::spawn(async move { app.refresh_wallet_if_connected().await });
        }
        if let Some(peer) = notify_peer.map(str::trim).filter(|p| !p.is_empty()) {
            let note = comment.map(str::trim).filter(|c| !c.is_empty());
            let dm = match note {
                Some(n) => format!("⚡ Sent {} sats · {n}", outcome.amount_sats),
                None => format!("⚡ Sent {} sats", outcome.amount_sats),
            };
            let peer = peer.to_string();
            let app = Arc::clone(self);
            tokio::spawn(async move {
                let _ = app.send(&peer, &dm).await;
            });
        }

        Ok(json!({
            "ok": true,
            "amountSats": outcome.amount_sats,
            "feeSats": outcome.fee_sats,
            "preimage": outcome.preimage,
        }))
    }

    async fn wallet_invoice(
        &self,
        amount_sats: u64,
        description: Option<&str>,
        send_to_peer: Option<&str>,
    ) -> anyhow::Result<Value> {
        let outcome = {
            let guard = self.wallet.lock().await;
            let Some(w) = guard.as_ref() else {
                anyhow::bail!("no NWC wallet connected");
            };
            w.make_invoice(amount_sats, description).await?
        };

        if let Some(peer) = send_to_peer.map(str::trim).filter(|p| !p.is_empty()) {
            let note = description.map(str::trim).filter(|c| !c.is_empty());
            let dm = match note {
                Some(n) => format!("⚡ Payment request: {} sats · {n}\n{}", outcome.amount_sats, outcome.invoice),
                None => format!("⚡ Payment request: {} sats\n{}", outcome.amount_sats, outcome.invoice),
            };
            let _ = self.send(peer, &dm).await;
        }

        Ok(json!({
            "ok": true,
            "invoice": outcome.invoice,
            "paymentHash": outcome.payment_hash,
            "amountSats": outcome.amount_sats,
        }))
    }

    async fn dispatch(self: &Arc<Self>, req: &Value) -> Value {
        let cmd = req["cmd"].as_str().unwrap_or("");
        let s = |k: &str| req[k].as_str().unwrap_or("").to_string();
        let res: anyhow::Result<Value> = async {
            match cmd {
                "snapshot" => Ok(self.snapshot().await),
                "send" => self.send(&s("to"), &s("text")).await,
                "retry" => {
                    let id = s("id");
                    if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                        anyhow::bail!("not a message id: {id}");
                    }
                    self.retry(&id.to_lowercase()).await
                }
                "accept" => {
                    let (pk, _) = resolve(&s("who")).await?;
                    self.db().unblock(&pk.to_hex())?;
                    self.db().ensure_contact(&pk.to_hex(), true)?;
                    self.notify_peer(&pk);
                    Ok(json!({"ok": true}))
                }
                "block" => {
                    let (pk, _) = resolve(&s("who")).await?;
                    if pk == self.me {
                        anyhow::bail!("you cannot block yourself");
                    }
                    self.db().block(&pk.to_hex())?;
                    self.notify_peer(&pk);
                    Ok(json!({"ok": true}))
                }
                "unblock" => {
                    let (pk, _) = resolve(&s("who")).await?;
                    let n = self.db().unblock(&pk.to_hex())?;
                    Ok(json!({"ok": true, "unblocked": n}))
                }
                "add" => {
                    let (pk, nip05) = resolve(&s("who")).await?;
                    self.db().unblock(&pk.to_hex())?;
                    let name = req["name"].as_str().map(clean_name);
                    self.db().set_contact(&pk.to_hex(), name.as_deref(), nip05.as_deref())?;
                    self.notify_peer(&pk);
                    Ok(json!({"ok": true, "npub": identity::npub(&pk)}))
                }
                "rename" => {
                    let (pk, _) = resolve(&s("who")).await?;
                    self.db()
                        .set_contact(&pk.to_hex(), Some(&clean_name(&s("name"))), None)?;
                    self.notify_peer(&pk);
                    Ok(json!({"ok": true}))
                }
                "read" => {
                    let (pk, _) = resolve(&s("who")).await?;
                    let n = self.db().mark_read(&pk.to_hex())?;
                    if n > 0 {
                        self.notify_peer(&pk);
                    }
                    Ok(json!({"ok": true, "marked": n}))
                }
                "read_all" => {
                    let peers = self.db().mark_all_read()?;
                    for hex in &peers {
                        let _ = self.changed.send(Change::Peer(hex.clone()));
                    }
                    Ok(json!({"ok": true, "marked": peers.len()}))
                }
                "focus" => {
                    let peer = s("peer");
                    let trimmed = peer.trim();
                    if trimmed.is_empty() {
                        self.set_focused(None);
                    } else {
                        let pk = PublicKey::parse(trimmed)?;
                        self.set_focused(Some(pk.to_hex()));
                    }
                    Ok(json!({"ok": true}))
                }
                "delete" => {
                    let (pk, _) = resolve(&s("who")).await?;
                    self.db().delete_conversation(&pk.to_hex())?;
                    self.notify_peer(&pk);
                    Ok(json!({"ok": true}))
                }
                "wallet_connect" => self.wallet_connect(&s("uri")).await,
                "wallet_disconnect" => self.wallet_disconnect().await,
                "wallet_refresh" => self.wallet_refresh().await,
                "wallet_pay" => {
                    let amount = req["amountSats"].as_u64().filter(|&n| n > 0);
                    let comment = req["comment"].as_str();
                    let peer = req["notifyPeer"].as_str();
                    self.wallet_pay(&s("target"), amount, comment, peer).await
                }
                "wallet_invoice" => {
                    let amount = req["amountSats"].as_u64().unwrap_or(0);
                    let desc = req["description"].as_str();
                    let peer = req["sendToPeer"].as_str();
                    self.wallet_invoice(amount, desc, peer).await
                }
                other => anyhow::bail!("unknown command '{other}'"),
            }
        }
        .await;
        res.unwrap_or_else(|e| json!({"ok": false, "error": e.to_string()}))
    }

    async fn serve(self: Arc<Self>, stream: UnixStream) -> anyhow::Result<()> {
        let (r, mut w) = stream.into_split();
        let mut lines = BufReader::new(r.take(MAX_REQUEST_BYTES)).lines();
        while let Some(line) = lines.next_line().await? {
            let req: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
            if req["cmd"] == "watch" {
                // One full snapshot, then incremental updates that carry only
                // the conversations that changed. Falls back to a snapshot if
                // this watcher fell behind and missed changes.
                let mut rx = self.changed.subscribe();
                let mut payload = self.snapshot().await;
                let watch_res: anyhow::Result<()> = async {
                    loop {
                        w.write_all(format!("{payload}\n").as_bytes()).await?;
                        w.flush().await?;
                        let mut peers = HashSet::new();
                        let mut full = false;
                        match rx.recv().await {
                            Ok(change) => collect_change(change, &mut peers),
                            Err(broadcast::error::RecvError::Lagged(_)) => full = true,
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                        // Coalesce bursts (initial sync can deliver many wraps).
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        loop {
                            match rx.try_recv() {
                                Ok(change) => collect_change(change, &mut peers),
                                Err(broadcast::error::TryRecvError::Lagged(_)) => full = true,
                                Err(_) => break,
                            }
                        }
                        payload = if full {
                            self.snapshot().await
                        } else {
                            self.update(&peers).await
                        };
                    }
                    Ok(())
                }
                .await;
                // If the panel disconnects or reloads, never leave notifications muted.
                self.set_focused(None);
                return watch_res;
            }
            let resp = self.dispatch(&req).await;
            w.write_all(format!("{resp}\n").as_bytes()).await?;
            w.flush().await?;
        }
        Ok(())
    }
}

fn collect_change(change: Change, peers: &mut HashSet<String>) {
    if let Change::Peer(hex) = change {
        peers.insert(hex);
    }
}

fn npub_of(hex: &str) -> String {
    PublicKey::from_hex(hex).map(|p| identity::npub(&p)).unwrap_or_default()
}

/// Trim a profile name or nickname to one short line.
fn clean_name(s: &str) -> String {
    let one_line: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    one_line
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_NAME_CHARS)
        .collect()
}

/// Show a desktop notification through the org.freedesktop.Notifications
/// D-Bus interface. Talking to the bus directly keeps the sender's name and
/// message text out of any command line (`notify-send` would put them in
/// its arguments, which other local users can list).
async fn notify(title: &str, body: &str) {
    static BUS: tokio::sync::Mutex<Option<zbus::Connection>> = tokio::sync::Mutex::const_new(None);
    let title = notify_text(title, 64);
    let body = notify_text(body, 240);
    let mut bus = BUS.lock().await;
    // One retry with a fresh connection, in case the bus restarted.
    for _ in 0..2 {
        if bus.is_none() {
            match zbus::Connection::session().await {
                Ok(c) => *bus = Some(c),
                Err(e) => return eprintln!("omessaged: no D-Bus session for notifications: {e}"),
            }
        }
        let Some(conn) = bus.as_ref() else { return };
        let mut hints: std::collections::HashMap<&str, zbus::Variant<'_>> = std::collections::HashMap::new();
        hints.insert("category", zbus::Variant::from("im.received"));
        let sent = conn
            .call_method(
                Some("org.freedesktop.Notifications"),
                "/org/freedesktop/Notifications",
                Some("org.freedesktop.Notifications"),
                "Notify",
                &(
                    "Omessage",
                    0u32,
                    "mail-message-new",
                    title.as_str(),
                    body.as_str(),
                    Vec::<&str>::new(),
                    hints,
                    -1i32,
                ),
            )
            .await;
        match sent {
            Ok(_) => return,
            Err(e) => {
                eprintln!("omessaged: notification failed: {e}");
                *bus = None;
            }
        }
    }
}

/// Publish one event to `targets` from a short-lived pool of its own, so the
/// connections carry nothing else. `auth`: the key used if a relay asks for
/// NIP-42 AUTH (`None`: never authenticate). Returns (relays that accepted,
/// per-relay errors).
async fn publish_once(
    event: &Event,
    targets: &[String],
    auth: Option<Keys>,
) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    let client = match auth {
        Some(k) => Client::builder().authenticator(SignerAuthenticator::new(k)).build(),
        None => Client::default(),
    };
    let mut added = Vec::new();
    for url in targets {
        if client.add_relay(url.as_str()).await.is_ok() {
            added.push(url.clone());
        }
    }
    if added.is_empty() {
        anyhow::bail!("no usable relays");
    }
    client.connect().and_wait(Duration::from_secs(10)).await;
    let out = client.send_event(event).to(added.iter().map(|s| s.as_str())).await;
    tokio::spawn(async move { client.shutdown().await });
    let out = out?;
    let accepted: Vec<String> = out.success.keys().map(|u| u.to_string()).collect();
    let errors: Vec<String> = out.failed.iter().map(|(u, e)| format!("{u}: {e}")).collect();
    Ok((accepted, errors))
}

/// Seconds to wait before publishing our own copy of a sent message.
fn self_copy_delay_secs() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    // Randomly keyed SipHash of nothing: plenty random for a delay.
    let r = std::collections::hash_map::RandomState::new().build_hasher().finish();
    5 + r % 56
}

/// Make untrusted text safe for a notification: drop control characters,
/// cap the length and escape the Pango/HTML markup that mako and other
/// notification daemons interpret.
fn notify_text(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for c in s.chars().filter(|c| !c.is_control() || *c == '\n').take(max_chars) {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    out
}

/// curl arguments for a NIP-05 lookup. `-q` must come first: it stops curl
/// from reading ~/.curlrc, which could turn on redirects or change where the
/// answer comes from. NIP-05 fetchers must ignore redirects, so they're
/// refused outright, and the reply size is capped. The URL itself is read
/// from stdin (`-K -`, see [`nip05_curl_config`]).
fn nip05_curl_args() -> [&'static str; 12] {
    [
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
    ]
}

/// The curl config line carrying the URL. `resolve` only builds URLs from
/// ASCII letters, digits and `.-_`, so nothing here needs escaping.
fn nip05_curl_config(url: &str) -> String {
    debug_assert!(!url.contains(['"', '\\', '\n']));
    format!("url = \"{url}\"\n")
}

/// Accept npub, nprofile, hex, `nostr:` URIs and NIP-05 identifiers.
pub async fn resolve(who: &str) -> anyhow::Result<(PublicKey, Option<String>)> {
    let who = who.trim().trim_start_matches("nostr:");
    if who.is_empty() {
        anyhow::bail!("enter an npub or a NIP-05 address");
    }
    if who.starts_with("nprofile1") {
        return Ok((Nip19Profile::from_bech32(who)?.public_key, None));
    }
    if let Ok(pk) = PublicKey::parse(who) {
        return Ok((pk, None));
    }
    if who.contains('.') {
        let (name, domain) = match who.split_once('@') {
            Some((n, d)) => (n.to_lowercase(), d.to_lowercase()),
            None => ("_".to_string(), who.to_lowercase()),
        };
        if !domain
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
            || !name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        {
            anyhow::bail!("not a valid NIP-05 address: {who}");
        }
        let url = format!("https://{domain}/.well-known/nostr.json?name={name}");
        // The URL goes to curl on stdin (`-K -`), so the address being
        // looked up never shows up in the process list.
        let mut child = tokio::process::Command::new("curl")
            .args(nip05_curl_args())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(nip05_curl_config(&url).as_bytes()).await?;
        }
        let out = child.wait_with_output().await?;
        if !out.status.success() {
            anyhow::bail!("NIP-05 lookup failed for {who}");
        }
        let v: Value = serde_json::from_slice(&out.stdout)?;
        let hex = v["names"][&name]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("{who} is not listed at {domain}"))?;
        let pk = PublicKey::from_hex(hex)?;
        return Ok((
            pk,
            Some(if name == "_" {
                domain
            } else {
                format!("{name}@{domain}")
            }),
        ));
    }
    anyhow::bail!("not an npub, hex key or NIP-05 address: {who}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notify_text_escapes_markup_and_strips_controls() {
        assert_eq!(
            notify_text("<b>hi</b> & \u{1b}[31mx", 100),
            "&lt;b&gt;hi&lt;/b&gt; &amp; [31mx"
        );
        assert_eq!(notify_text("line1\nline2", 100), "line1\nline2");
        assert_eq!(notify_text("abcdef", 3), "abc");
    }

    #[test]
    fn nip05_curl_ignores_curlrc_and_redirects() {
        let args = nip05_curl_args();
        assert_eq!(args[0], "-q", "-q only works as the first argument");
        assert!(
            !args
                .iter()
                .any(|a| a.starts_with("http") || *a == "-L" || *a == "--location")
        );
        let i = args.iter().position(|a| *a == "--max-redirs").unwrap();
        assert_eq!(args[i + 1], "0");
        assert_eq!(&args[args.len() - 2..], ["-K", "-"]);
        assert_eq!(
            nip05_curl_config("https://example.com/.well-known/nostr.json?name=bob"),
            "url = \"https://example.com/.well-known/nostr.json?name=bob\"\n"
        );
    }

    #[test]
    fn self_copy_delay_is_bounded() {
        for _ in 0..100 {
            let d = self_copy_delay_secs();
            assert!((5..=60).contains(&d));
        }
    }

    #[test]
    fn clean_name_is_one_short_line() {
        assert_eq!(clean_name("  Mom\n\t <3  "), "Mom <3");
        assert_eq!(clean_name(&"x".repeat(500)).chars().count(), MAX_NAME_CHARS);
    }
}
