//! Boris Nostr layer: Keychain-held keys, a local nostrdb store, relays.
//!
//! **Local-first.** Every event any relay sends us is stored in nostrdb
//! (nostr-sdk writes received events into the client's database). Reads go
//! to nostrdb first and return in microseconds; the network only fills gaps
//! and refreshes in the background. The `*_local` methods never touch the
//! network; the others query relays and then answer from the (updated) store.
//!
//! The store sits behind nostr-sdk's `NostrDatabase` trait, so swapping
//! nostrdb (GPL-3.0) for nostr-lmdb (MIT) is a one-line change in [`open_db`].

pub mod keychain;
pub mod relays;
pub mod remote;
pub mod signer;

pub use signer::Signer;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use boris_core::events::{
    build_reading_list, delete_web_bookmark_template, kind, EventTemplate, Highlight, ItemTarget, LongForm, RawEvent,
    ReadingItem, WebBookmark,
};
use boris_core::{note, Document, Meta};
use nostr_sdk::prelude::*;

pub use nostr::prelude::{Keys, PublicKey};

/// Relays shared with the browser extension (`relays.json` at the repo root):
/// both publish to the same write set and the app reads from all of them.
#[derive(Debug, serde::Deserialize)]
pub struct RelayConfig {
    /// Open relays bookmarks/highlights are published to (and read from).
    pub write: Vec<String>,
    /// Profile and relay-list indexers (read only).
    pub indexers: Vec<String>,
    /// Extra places to look up notes by id (read only).
    pub search: Vec<String>,
}

pub fn relay_config() -> &'static RelayConfig {
    static CONFIG: std::sync::OnceLock<RelayConfig> = std::sync::OnceLock::new();
    CONFIG.get_or_init(|| serde_json::from_str(include_str!("../../../relays.json")).expect("relays.json"))
}

/// One relay's role and state, for the status view.
#[derive(Debug, Clone)]
pub struct RelayReport {
    pub url: String,
    pub connected: bool,
    pub status: String,
    pub read: bool,
    pub write: bool,
}

/// Hard cap for one network query.
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);
/// Stop early once no new events have arrived for this long.
const SETTLE: Duration = Duration::from_millis(800);
/// The live subscription's filter (set when watching starts).
static LIVE_FILTER: std::sync::Mutex<Option<Filter>> = std::sync::Mutex::new(None);

/// After the first relay connects, how long to wait for the others.
const STRAGGLER_WAIT: Duration = Duration::from_millis(1200);
/// How long a query waits for a first relay connection.
const CONNECT_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("{0}")]
    Nostr(String),
    #[error("{0}")]
    Invalid(String),
    #[error("No relay accepted the event: {0}")]
    NotPublished(String),
}

/// NIP-51 private items, decrypted by `signer` (NIP-04 if legacy, else NIP-44).
async fn decrypt_with(signer: &Signer, pk: PublicKey, content: &str) -> Option<Vec<Vec<String>>> {
    let plain = if content.contains("?iv=") { signer.nip04_decrypt(&pk, content).await } else { signer.nip44_decrypt(&pk, content).await }.ok()?;
    serde_json::from_str(&plain).ok()
}

fn err(e: impl std::fmt::Display) -> SessionError {
    SessionError::Nostr(e.to_string())
}

/// Timing log: `~/Library/Logs/Boris/boris.log` (always), and stderr when
/// `BORIS_DEBUG` is set. A handful of lines per action; truncated at 1 MB.
pub fn log(msg: impl FnOnce() -> String) {
    use std::io::Write;
    static FILE: std::sync::OnceLock<Option<std::sync::Mutex<std::fs::File>>> = std::sync::OnceLock::new();
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let start = START.get_or_init(Instant::now);
    let line = format!("{:>8.3}s  {}", start.elapsed().as_secs_f64(), msg());
    if std::env::var_os("BORIS_DEBUG").is_some() {
        eprintln!("[boris] {line}");
    }
    let file = FILE.get_or_init(|| {
        let dir = Path::new(&std::env::var_os("HOME")?).join("Library/Logs/Boris");
        std::fs::create_dir_all(&dir).ok()?;
        let path = dir.join("boris.log");
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > 1_000_000) {
            let _ = std::fs::remove_file(&path);
        }
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).ok()?;
        let _ = writeln!(f, "---- launch {} ----", chrono_now());
        Some(std::sync::Mutex::new(f))
    });
    if let Some(f) = file {
        if let Ok(mut f) = f.lock() {
            let _ = writeln!(f, "{line}");
        }
    }
}

fn chrono_now() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    format!("unix {secs}")
}

fn debug(msg: impl FnOnce() -> String) {
    log(msg)
}

#[derive(Debug, Clone, Default)]
pub struct Profile {
    pub name: Option<String>,
    pub picture: Option<String>,
}

#[derive(Clone)]
pub struct Session {
    client: Client,
    /// Direct handle on the store, for queries the generic adapter gets wrong.
    ndb: Option<nostr_ndb::NdbDatabase>,
    /// Set once the user's own NIP-65 relays have been added.
    user_relays: Arc<tokio::sync::OnceCell<bool>>,
    pubkey: PublicKey,
    /// Signs for the user: a Keychain key or a remote signer. `None` = read-only.
    signer: Option<Signer>,
    /// Decrypted private list items, by ciphertext — a remote signer is asked
    /// once per list version, not on every list refresh.
    decrypted: Arc<std::sync::Mutex<HashMap<String, Decrypted>>>,
}

#[derive(Clone)]
enum Decrypted {
    /// Asked the signer; no answer yet.
    Pending,
    /// The signer's answer (`None` = it refused or couldn't decrypt).
    Done(Option<Vec<Vec<String>>>),
}

/// How long a reading-list refresh waits on a remote signer to decrypt
/// private items before showing the list without them (the answer is kept
/// for the next refresh).
const LIST_DECRYPT_WAIT: Duration = Duration::from_secs(4);
/// How long editing a list waits for the remote signer.
const EDIT_DECRYPT_WAIT: Duration = Duration::from_secs(90);

/// Highlights the Explore feed keeps (newest first).
pub const FEED_LIMIT: usize = 1000;

/// Web-of-trust relays: they only accept events from trusted authors.
pub const WOT_RELAYS: [&str; 2] = ["wss://wot.dergigi.com", "wss://wot.rejecttheframe.xyz"];

/// Authors the feed's "Trusted" filter lets through, and how that was decided.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Trust {
    pub pubkeys: HashSet<String>,
    pub source: TrustSource,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum TrustSource {
    /// Not worked out yet.
    #[default]
    Unknown,
    /// From the WoT relays (how many answered).
    WotRelays(usize),
    /// WoT relays unreachable: people your follows follow.
    FollowsOfFollows,
}

pub fn now() -> i64 {
    Timestamp::now().as_secs() as i64
}

fn to_raw(ev: &Event) -> RawEvent {
    serde_json::from_value(serde_json::to_value(ev).expect("event json")).expect("raw event")
}

/// Opens the local event store.
fn open_db(dir: &Path) -> Option<nostr_ndb::NdbDatabase> {
    std::fs::create_dir_all(dir).ok()?;
    match nostr_ndb::NdbDatabase::open(dir) {
        Ok(db) => Some(db),
        Err(e) => {
            eprintln!("[nostr] couldn't open nostrdb at {}: {e} — running without a local store", dir.display());
            None
        }
    }
}

/// The user's relay settings (Boris-only) and where they're saved.
static SETTINGS: std::sync::Mutex<Option<(PathBuf, relays::RelaySettings)>> = std::sync::Mutex::new(None);

/// Temporary read-only relays (hints, authors' outbox relays) → last use.
/// They're asked only for specific events, never written to, kept out of
/// general queries and the live subscription, and dropped when idle.
static TEMP: std::sync::Mutex<Option<HashMap<String, Instant>>> = std::sync::Mutex::new(None);
const TEMP_IDLE: Duration = Duration::from_secs(5 * 60);

fn is_temp(url: &RelayUrl) -> bool {
    TEMP.lock().ok().and_then(|t| t.as_ref().map(|m| m.contains_key(&url.to_string()))).unwrap_or(false)
}

fn touch_temp(url: &RelayUrl) {
    if let Ok(mut t) = TEMP.lock() {
        t.get_or_insert_with(HashMap::new).insert(url.to_string(), Instant::now());
    }
}

/// A copy of the current relay settings.
pub fn relay_settings() -> relays::RelaySettings {
    SETTINGS.lock().ok().and_then(|s| s.as_ref().map(|(_, r)| r.clone())).unwrap_or_else(relays::RelaySettings::defaults)
}

fn modify_settings<R>(f: impl FnOnce(&mut relays::RelaySettings) -> R) -> R {
    let mut guard = SETTINGS.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, settings) = guard.get_or_insert_with(|| (PathBuf::new(), relays::RelaySettings::defaults()));
    let out = f(settings);
    if !dir.as_os_str().is_empty() {
        settings.save(dir);
    }
    out
}

fn caps(read: bool, write: bool) -> RelayCapabilities {
    match (read, write) {
        (true, true) => RelayCapabilities::READ | RelayCapabilities::WRITE,
        (false, true) => RelayCapabilities::WRITE,
        _ => RelayCapabilities::READ,
    }
}

static POOL: tokio::sync::OnceCell<(Client, Option<nostr_ndb::NdbDatabase>)> = tokio::sync::OnceCell::const_new();

/// Opens the store and starts connecting to relays — before anyone has
/// signed in, so connections are warm by the time a session needs them.
/// Idempotent: every caller shares the one pool and store (a store must
/// only be opened once per process).
pub async fn preconnect(data_dir: &Path) -> (Client, Option<nostr_ndb::NdbDatabase>) {
    POOL.get_or_init(|| async {
        let t = Instant::now();
        let ndb = open_db(data_dir);
        let client = match ndb.clone() {
            Some(db) => Client::builder().database(db).build(),
            None => Client::new(),
        };
        // The user's relay settings (Boris's defaults until they edit them),
        // each relay with its read/write role. All connect in parallel.
        let dir = data_dir.parent().map(Path::to_path_buf).unwrap_or_default();
        let settings = relays::RelaySettings::load(&dir);
        for r in settings.relays.iter().filter(|r| r.active()) {
            let _ = client.add_relay(r.url.as_str()).capabilities(caps(r.read, r.write)).await;
        }
        if let Ok(mut s) = SETTINGS.lock() {
            *s = Some((dir, settings));
        }
        client.connect().await; // non-blocking
        // Drop temporary relays that have been idle.
        let janitor = client.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                let idle: Vec<String> = TEMP
                    .lock()
                    .ok()
                    .and_then(|mut t| {
                        let m = t.as_mut()?;
                        let idle: Vec<String> = m.iter().filter(|(_, at)| at.elapsed() > TEMP_IDLE).map(|(u, _)| u.clone()).collect();
                        for u in &idle {
                            m.remove(u);
                        }
                        Some(idle)
                    })
                    .unwrap_or_default();
                for url in idle {
                    let _ = janitor.remove_relay(url.as_str()).force().await;
                    log(|| format!("dropped idle temporary relay {url}"));
                }
            }
        });
        log(|| format!("pool started in {:.1}ms", t.elapsed().as_secs_f64() * 1000.0));
        (client, ndb)
    })
    .await
    .clone()
}

/// The reading list's own events (bookmarks, lists, deletions, follows),
/// without reactions: a heavy reactor's thousands of reactions would
/// otherwise crowd the lists out of a capped local query.
fn list_filter(me: PublicKey) -> Filter {
    Filter::new().author(me).kinds([
        Kind::from(kind::WEB_BOOKMARK),
        Kind::from(kind::BOOKMARK_LIST),
        Kind::from(kind::BOOKMARK_SET),
        Kind::from(kind::LEGACY_BOOKMARK_SET),
        Kind::from(kind::DELETION),
        Kind::ContactList,
    ])
}

/// Archive reactions by `me` to these items only (by note id, article
/// address, or page URL), in at most three filters.
fn archive_filters(me: PublicKey, items: &[ReadingItem]) -> Vec<Filter> {
    let (mut ids, mut coords, mut urls) = (Vec::new(), Vec::new(), Vec::new());
    for item in items {
        match &item.target {
            ItemTarget::Event { id } => ids.push(id.clone()),
            ItemTarget::Article { coordinate } => coords.push(coordinate.clone()),
            ItemTarget::Web { url } => urls.push(boris_core::events::archive_url_key(url)),
        }
    }
    let base = |k: u16| Filter::new().author(me).kind(Kind::from(k));
    let mut out = Vec::new();
    if !ids.is_empty() {
        out.push(base(kind::REACTION).custom_tags(SingleLetterTag::LOWERCASE_E, ids));
    }
    if !coords.is_empty() {
        out.push(base(kind::REACTION).custom_tags(SingleLetterTag::LOWERCASE_A, coords));
    }
    if !urls.is_empty() {
        out.push(base(kind::WEBSITE_REACTION).custom_tags(SingleLetterTag::LOWERCASE_R, urls));
    }
    out
}

fn reading_list_filter(me: PublicKey) -> Filter {
    Filter::new().author(me).kinds([
        Kind::from(kind::WEB_BOOKMARK),
        Kind::from(kind::BOOKMARK_LIST),
        Kind::from(kind::BOOKMARK_SET),
        Kind::from(kind::LEGACY_BOOKMARK_SET),
        Kind::from(kind::DELETION),
        // Archive state: 📚 reactions to notes (7) and websites (17).
        Kind::from(kind::REACTION),
        Kind::from(kind::WEBSITE_REACTION),
        // Follow list: highlights are shown from the user and people they follow.
        Kind::ContactList,
    ])
}

fn highlight_filter(target: &ItemTarget) -> Filter {
    let base = Filter::new().kind(Kind::from(kind::HIGHLIGHT)).limit(500);
    match target {
        ItemTarget::Web { url } => base.custom_tag(SingleLetterTag::LOWERCASE_R, url.as_str()),
        ItemTarget::Article { coordinate } => base.custom_tag(SingleLetterTag::LOWERCASE_A, coordinate.as_str()),
        ItemTarget::Event { id } => base.custom_tag(SingleLetterTag::LOWERCASE_E, id.as_str()),
    }
}

fn article_filter(coordinate: &str) -> Option<(PublicKey, Filter)> {
    let (_, pk, d) = parse_coordinate(coordinate)?;
    Some((pk, Filter::new().kind(Kind::LongFormTextNote).author(pk).identifier(d)))
}

fn latest_article(events: &[RawEvent]) -> Option<LongForm> {
    events.iter().filter_map(LongForm::from_event).max_by_key(|a| a.created_at)
}

impl Session {
    /// Opens a session for the user. `data_dir` holds the nostrdb store.
    /// Returns immediately: relays connect in the background, and local
    /// reads work right away.
    pub async fn connect(keys: Keys, data_dir: &Path) -> Self {
        Self::open(keys.public_key(), Some(Signer::Local(keys)), data_dir).await
    }

    /// Session that signs through `signer` (e.g. a NIP-46 remote signer)
    /// for the user `pubkey`.
    pub async fn connect_with_signer(pubkey: PublicKey, signer: Signer, data_dir: &Path) -> Self {
        Self::open(pubkey, Some(signer), data_dir).await
    }

    /// Read-only session for any public key (no signing, no private items).
    pub async fn connect_readonly(pubkey: PublicKey, data_dir: &Path) -> Self {
        Self::open(pubkey, None, data_dir).await
    }

    async fn open(pubkey: PublicKey, signer: Option<Signer>, data_dir: &Path) -> Self {
        let (client, ndb) = preconnect(data_dir).await;
        Session { client, ndb, user_relays: Default::default(), pubkey, signer, decrypted: Default::default() }
    }

    pub fn public_key(&self) -> PublicKey {
        self.pubkey
    }

    pub fn npub(&self) -> String {
        self.pubkey.to_bech32().unwrap_or_default()
    }

    pub fn can_sign(&self) -> bool {
        self.signer.is_some()
    }

    /// Signing goes through a remote signer (NIP-46).
    pub fn uses_remote_signer(&self) -> bool {
        self.signer.as_ref().is_some_and(Signer::is_remote)
    }

    fn signer(&self) -> Result<&Signer, SessionError> {
        self.signer.as_ref().ok_or_else(|| SessionError::Invalid("Read-only session: add your key to save.".into()))
    }

    // -----------------------------------------------------------------------
    // Store and network primitives
    // -----------------------------------------------------------------------

    /// Reads from the local store only. Never touches the network.
    async fn local(&self, filter: Filter) -> Vec<RawEvent> {
        let t = Instant::now();
        let out: Vec<RawEvent> = match self.client.database().query(filter).await {
            Ok(events) => events.iter().map(to_raw).collect(),
            Err(e) => {
                debug(|| format!("local query failed: {e}"));
                Vec::new()
            }
        };
        debug(|| format!("local: {} events in {:.1}ms", out.len(), t.elapsed().as_secs_f64() * 1000.0));
        out
    }

    /// The relays to query now: waits until every relay has either connected
    /// or failed, or [`STRAGGLER_WAIT`] after the first one connected —
    /// whichever comes first (at most `max` overall).
    async fn connected_relays(&self, max: Duration) -> Vec<RelayUrl> {
        let start = Instant::now();
        let mut first_connected: Option<Instant> = None;
        loop {
            let relays = self.client.relays().await;
            let connected: Vec<RelayUrl> = relays
                .iter()
                .filter(|(u, r)| r.status() == RelayStatus::Connected && r.capabilities().has_read() && !is_temp(u))
                .map(|(u, _)| u.clone())
                .collect();
            let pending = relays
                .iter()
                .filter(|(u, r)| !is_temp(u) && matches!(r.status(), RelayStatus::Initialized | RelayStatus::Pending | RelayStatus::Connecting))
                .count();
            if !connected.is_empty() {
                let first = *first_connected.get_or_insert_with(Instant::now);
                if pending == 0 || first.elapsed() >= STRAGGLER_WAIT {
                    return connected;
                }
            }
            if start.elapsed() >= max {
                return connected;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Queries the *connected* relays. Ends when they have all sent EOSE,
    /// when results settle, or at [`FETCH_TIMEOUT`]. Relays still connecting
    /// (or dead) are not waited for, so a miss costs about one round trip.
    /// Everything received is also written to the local store.
    async fn fetch(&self, filter: Filter) -> Result<Vec<RawEvent>, SessionError> {
        self.fetch_from(filter, &[]).await
    }

    /// Like [`fetch`], additionally querying `extra` relays (added if needed).
    async fn fetch_from(&self, filter: Filter, extra: &[String]) -> Result<Vec<RawEvent>, SessionError> {
        self.fetch_inner(filter, extra, true).await
    }

    /// Queries whichever relays are connected right now — no waiting for
    /// relays still connecting. For latency-critical lookups (visible rows).
    async fn fetch_now(&self, filter: Filter, extra: &[String]) -> Result<Vec<RawEvent>, SessionError> {
        self.fetch_inner(filter, extra, false).await
    }

    async fn fetch_inner(&self, filter: Filter, extra: &[String], wait_for_stragglers: bool) -> Result<Vec<RawEvent>, SessionError> {
        self.fetch_targets(filter, extra, wait_for_stragglers, true).await
    }

    /// Queries only `relays` (joined as temporary read-only relays if needed).
    /// Returns the events and how many of the relays were reachable.
    async fn fetch_only(&self, filter: Filter, relays: &[String]) -> (Vec<RawEvent>, usize) {
        let events = self.fetch_targets(filter, relays, true, false).await.unwrap_or_default();
        let pool = self.client.relays().await;
        let reached = relays
            .iter()
            .filter_map(|u| RelayUrl::parse(u).ok())
            .filter(|u| pool.get(u).is_some_and(|r| r.status() == RelayStatus::Connected))
            .count();
        (events, reached)
    }

    async fn fetch_targets(&self, filter: Filter, extra: &[String], wait_for_stragglers: bool, base: bool) -> Result<Vec<RawEvent>, SessionError> {
        use futures::StreamExt;
        let start = Instant::now();
        let mut targets = if !base {
            Vec::new()
        } else if wait_for_stragglers {
            self.connected_relays(CONNECT_WAIT).await
        } else {
            let now = self.connected_relays(Duration::ZERO).await;
            if now.is_empty() { self.connected_relays(CONNECT_WAIT).await } else { now }
        };
        debug(|| format!("  relays ready after {:.2}s ({} connected)", start.elapsed().as_secs_f64(), targets.len()));
        // Extra relays (hints, authors' relays): asked for this query only.
        // Ones not already in the pool join as temporary, READ-only relays.
        // Relays the user switched off stay off, even when hinted.
        let settings = relay_settings();
        let extra: Vec<RelayUrl> = extra
            .iter()
            .filter(|u| settings.get(u).is_none_or(|r| r.enabled))
            .filter_map(|u| RelayUrl::parse(u).ok())
            .filter(|u| !targets.contains(u))
            .collect();
        if !extra.is_empty() {
            let pool = self.client.relays().await;
            for u in &extra {
                if !pool.contains_key(u) {
                    let _ = self.client.add_relay(u).capabilities(RelayCapabilities::READ).await;
                    touch_temp(u);
                } else if is_temp(u) {
                    touch_temp(u);
                }
            }
            let connects = extra.iter().map(|u| self.client.try_connect_relay(u, Duration::from_millis(1500)));
            futures::future::join_all(connects).await;
            targets.extend(extra);
        }

        if targets.is_empty() {
            return Err(SessionError::Nostr("Couldn't connect to any relay. Check your connection.".into()));
        }
        let target = ReqTarget::manual(targets.iter().map(|u| (u.clone(), vec![filter.clone()])));
        let mut stream = self.client.stream_events(target).timeout(FETCH_TIMEOUT).await.map_err(err)?;
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut last_new: Option<Instant> = None;
        let began = Instant::now();
        loop {
            let hard = FETCH_TIMEOUT.saturating_sub(began.elapsed());
            let wait = match last_new {
                Some(t) => SETTLE.saturating_sub(t.elapsed()).min(hard),
                None => hard,
            };
            match tokio::time::timeout(wait, stream.next()).await {
                Ok(Some((_, Ok(ev)))) => {
                    if seen.insert(ev.id) {
                        out.push(to_raw(&ev));
                        last_new = Some(Instant::now());
                    }
                }
                Ok(Some((_, Err(_)))) => {}
                Ok(None) | Err(_) => break,
            }
        }
        debug(|| format!("network: {} events from {} relays in {:.2}s", out.len(), targets.len(), start.elapsed().as_secs_f64()));
        Ok(out)
    }

    /// Adds the user's NIP-65 relays (once per session). Returns true the
    /// first time if that added any relay.
    pub async fn add_user_relays(&self) -> bool {
        *self.user_relays.get_or_init(|| self.add_relays_of(self.public_key(), true)).await
    }

    /// An author's NIP-65 relay list as (url, marker), local store first.
    async fn relay_list_of(&self, author: PublicKey) -> Vec<(String, Option<String>)> {
        let t = Instant::now();
        let filter = Filter::new().author(author).kind(Kind::RelayList).limit(1);
        let mut events = self.local(filter.clone()).await;
        if events.is_empty() {
            // Relay lists are on the default relays (e.g. purplepag.es): ask
            // whoever is connected now rather than waiting for stragglers.
            events = self.fetch_now(filter, &[]).await.unwrap_or_default();
        }
        log(|| format!("relay list for {}: {} found in {:.2}s", &author.to_hex()[..8], events.len(), t.elapsed().as_secs_f64()));
        let Some(latest) = events.iter().max_by_key(|e| e.created_at) else { return Vec::new() };
        latest
            .tags_named("r")
            .filter_map(|t| Some((t.first()?.clone(), t.get(1).cloned())))
            .filter(|(u, _)| u.starts_with("wss://") || u.starts_with("ws://"))
            .collect()
    }

    /// The user's own published relays join the settings (unless removed)
    /// and the pool. Returns true if any relay was new.
    async fn add_relays_of(&self, author: PublicKey, _all: bool) -> bool {
        let entries = self.relay_list_of(author).await;
        if !modify_settings(|s| s.merge_your_list(&entries)) {
            return false;
        }
        self.apply_relay_settings().await;
        true
    }

    /// Outbox model: an author's write relays, to ask (as temporary relays)
    /// for their events.
    async fn author_write_relays(&self, author: PublicKey) -> Vec<String> {
        self.author_write_relays_up_to(author, 4).await
    }

    async fn author_write_relays_up_to(&self, author: PublicKey, n: usize) -> Vec<String> {
        self.relay_list_of(author).await.into_iter().filter(|(_, m)| m.as_deref() != Some("read")).map(|(u, _)| u).take(n).collect()
    }

    /// Brings the pool in line with the relay settings: adds, removes and
    /// re-roles relays, then re-sends the live subscription.
    pub async fn apply_relay_settings(&self) {
        let settings = relay_settings();
        let wanted: HashMap<String, RelayCapabilities> = settings
            .relays
            .iter()
            .filter(|r| r.active())
            .filter_map(|r| Some((RelayUrl::parse(&r.url).ok()?.to_string(), caps(r.read, r.write))))
            .collect();
        let pool = self.client.relays().await;
        for (url, relay) in &pool {
            if is_temp(url) {
                continue;
            }
            match wanted.get(&url.to_string()) {
                None => {
                    let _ = self.client.remove_relay(url).force().await;
                }
                Some(c) if relay.capabilities().has_read() != c.can_read() || relay.capabilities().has_write() != c.can_write() => {
                    let _ = self.client.remove_relay(url).force().await;
                    let _ = self.client.add_relay(url).capabilities(*c).await;
                }
                _ => {}
            }
        }
        for (url, c) in &wanted {
            if !pool.keys().any(|u| u.to_string() == *url) {
                let _ = self.client.add_relay(url.as_str()).capabilities(*c).await;
            }
        }
        self.client.connect().await;
        self.resubscribe().await;
    }

    /// Edits the relay settings (saved locally, never published) and applies them.
    pub async fn edit_relay_settings(&self, f: impl FnOnce(&mut relays::RelaySettings)) {
        modify_settings(f);
        self.apply_relay_settings().await;
    }

    /// A relay hint for events by `author`: their first write relay (from
    /// their relay list in the store), or for the user, their first write relay.
    pub async fn hint_for_author(&self, author: &str) -> Option<String> {
        if author == self.pubkey.to_hex() {
            return relay_settings().write_relays().into_iter().next();
        }
        let pk = PublicKey::from_hex(author).ok()?;
        let filter = Filter::new().author(pk).kind(Kind::RelayList).limit(1);
        let ev = self.local(filter).await.into_iter().max_by_key(|e| e.created_at)?;
        let hint = ev.tags_named("r").find(|t| t.get(1).map(String::as_str) != Some("read")).and_then(|t| t.first().cloned());
        hint
    }

    async fn publish(&self, template: EventTemplate) -> Result<RawEvent, SessionError> {
        let tags = template
            .tags
            .iter()
            .map(|t| Tag::parse(t.iter().map(String::as_str)).map_err(|e| SessionError::Invalid(e.to_string())))
            .collect::<Result<Vec<_>, _>>()?;
        let builder = EventBuilder::new(Kind::from(template.kind), template.content)
            .tags(tags)
            .custom_created_at(Timestamp::from(template.created_at as u64));
        let event = self.signer()?.sign(builder).await.map_err(err)?;
        let out = self.client.send_event(&event).await.map_err(err)?;
        if out.success.is_empty() {
            let reasons: Vec<String> = out.failed.values().take(3).cloned().collect();
            return Err(SessionError::NotPublished(reasons.join("; ")));
        }
        Ok(to_raw(&event))
    }

    // -----------------------------------------------------------------------
    // Reading list
    // -----------------------------------------------------------------------

    // -----------------------------------------------------------------------
    // Other people
    // -----------------------------------------------------------------------

    /// A read-only view of someone else: the same connection and store, their
    /// public key, no signer. Their reading list and highlights then come
    /// from the usual methods; private bookmarks stay unread (there's nothing
    /// to decrypt them with), and their relays never join your settings.
    pub fn view_of(&self, pubkey: PublicKey) -> Session {
        Session {
            client: self.client.clone(),
            ndb: self.ndb.clone(),
            // Already "done": viewing someone never merges their relays into yours.
            user_relays: Arc::new(tokio::sync::OnceCell::new_with(Some(false))),
            pubkey,
            signer: None,
            decrypted: Default::default(),
        }
    }

    /// Refreshes this person's public reading list from your relays and their
    /// own write relays (asked temporarily), then answers from the store.
    pub async fn sync_profile_list(&self) -> Vec<ReadingItem> {
        let relays = self.author_write_relays(self.pubkey).await;
        let _ = self.fetch_from(list_filter(self.pubkey), &relays).await;
        let items = self.reading_list_local().await;
        for filter in archive_filters(self.pubkey, &items) {
            let _ = self.fetch_from(filter, &relays).await;
        }
        // The notes and articles they saved are usually on *their* relays
        // (often none of yours), spread across several: ask all of them, so
        // titles and contents are in the store before anyone opens one.
        let all = self.author_write_relays_up_to(self.pubkey, 8).await;
        let (ids, coords) = unresolved(&items);
        let notes = async {
            if !ids.is_empty() {
                let _ = self.fetch_only(Filter::new().ids(ids), &all).await;
            }
        };
        let articles = async {
            if !coords.is_empty() {
                let (authors, ds) = split_coords(&coords);
                let _ = self.fetch_only(Filter::new().kind(Kind::LongFormTextNote).authors(authors).identifiers(ds), &all).await;
            }
        };
        tokio::join!(notes, articles);
        let mut list = self.reading_list_local().await;
        // Opening one later looks on their relays too.
        if let Some(theirs) = all.first() {
            for item in list.iter_mut().filter(|i| i.relay_hint.is_none() && !matches!(i.target, ItemTarget::Web { .. })) {
                item.relay_hint = Some(theirs.clone());
            }
        }
        list
    }

    /// Highlights this person made, newest first: stored ones, or (with
    /// `network`) after asking your relays and their write relays.
    pub async fn highlights_by_author(&self, network: bool) -> Vec<Highlight> {
        let filter = Filter::new().author(self.pubkey).kind(Kind::from(kind::HIGHLIGHT)).limit(FEED_LIMIT);
        if network {
            let relays = self.author_write_relays(self.pubkey).await;
            let _ = self.fetch_from(filter.clone(), &relays).await;
        }
        let mut out: Vec<Highlight> = self.local(filter).await.iter().filter_map(Highlight::from_event).collect();
        out.sort_by_key(|h| std::cmp::Reverse(h.created_at));
        out
    }

    /// The reading list from the local store (instant), with titles already
    /// known locally filled in.
    pub async fn reading_list_local(&self) -> Vec<ReadingItem> {
        // Lists first, then only the reactions that archive their items.
        let mut events = self.local(list_filter(self.pubkey)).await;
        let items = self.build_list(events.clone()).await;
        for filter in archive_filters(self.pubkey, &items) {
            events.extend(self.local(filter).await);
        }
        let mut list = self.build_list(events).await;
        self.resolve_titles_local(&mut list).await;
        list
    }

    /// Refreshes the reading list from relays (including the user's own),
    /// then answers from the store. Titles are filled from the store.
    pub async fn sync_reading_list(&self) -> Result<Vec<ReadingItem>, SessionError> {
        let filter = reading_list_filter(self.pubkey);
        let (a, _) = tokio::join!(self.fetch(filter.clone()), self.add_user_relays());
        a?;
        // Second pass reaches the user's relays (just added) as well.
        let _ = self.fetch(filter).await;
        Ok(self.reading_list_local().await)
    }

    /// The reading list, progressively: every relay is asked the moment it
    /// connects (including the user's own relays as soon as they're
    /// discovered), and `on_update` receives the list — with locally known
    /// titles — whenever new events have arrived (at most every 150 ms).
    /// A new user sees their list after the first relay answers; slow or
    /// dead relays delay nothing. Returns the final list.
    pub async fn stream_reading_list<F>(&self, mut on_update: F) -> Vec<ReadingItem>
    where
        F: FnMut(Vec<ReadingItem>) + Send,
    {
        use futures::stream::{SelectAll, StreamExt};
        let filter = reading_list_filter(self.pubkey);
        let mut events: HashMap<String, RawEvent> =
            self.local(filter.clone()).await.into_iter().map(|e| (e.id.clone(), e)).collect();
        let me = self.clone();
        let discover = tokio::spawn(async move { me.add_user_relays().await });
        let start = Instant::now();
        let mut asked: HashSet<RelayUrl> = HashSet::new();
        let mut streams = SelectAll::new();
        let mut dirty = false;
        let mut emitted_at: Option<Instant> = None;
        // Relays that are still connecting are waited for until this deadline,
        // pushed back whenever new relays appear (e.g. the user's own).
        let mut pending_deadline: Option<Instant> = None;
        let mut known_relays = 0;
        loop {
            let relays = self.client.relays().await;
            if relays.len() != known_relays {
                known_relays = relays.len();
                pending_deadline = Some(Instant::now() + Duration::from_secs(3));
            }
            let mut pending = 0;
            for (url, relay) in relays.iter().filter(|(u, r)| !is_temp(u) && r.capabilities().has_read()) {
                match relay.status() {
                    RelayStatus::Connected if !asked.contains(url) => {
                        asked.insert(url.clone());
                        let target = ReqTarget::single(url.clone(), vec![filter.clone()]);
                        if let Ok(stream) = self.client.stream_events(target).timeout(FETCH_TIMEOUT).await {
                            streams.push(stream);
                        }
                    }
                    RelayStatus::Initialized | RelayStatus::Pending | RelayStatus::Connecting => pending += 1,
                    _ => {}
                }
            }
            let waiting_for_relays = pending > 0 && pending_deadline.is_some_and(|d| Instant::now() < d);
            let all_answered = streams.is_empty() && !asked.is_empty();
            if (all_answered && !waiting_for_relays && discover.is_finished()) || start.elapsed() > Duration::from_secs(15) {
                break;
            }
            if streams.is_empty() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            } else if let Ok(Some((_, Ok(ev)))) = tokio::time::timeout(Duration::from_millis(100), streams.next()).await {
                let raw = to_raw(&ev);
                if events.insert(raw.id.clone(), raw).is_none() {
                    dirty = true;
                }
            }
            if dirty && emitted_at.is_none_or(|t| t.elapsed() >= Duration::from_millis(150)) {
                let mut list = self.build_list(events.values().cloned().collect()).await;
                self.resolve_titles_local(&mut list).await;
                if emitted_at.is_none() {
                    log(|| format!("first list: {} items after {:.2}s", list.len(), start.elapsed().as_secs_f64()));
                }
                on_update(list);
                dirty = false;
                emitted_at = Some(Instant::now());
            }
        }
        let mut list = self.build_list(events.values().cloned().collect()).await;
        self.resolve_titles_local(&mut list).await;
        log(|| format!("list complete: {} items from {} relays in {:.2}s", list.len(), asked.len(), start.elapsed().as_secs_f64()));
        if dirty {
            on_update(list.clone());
        }
        list
    }

    /// Every relay in the pool with its role and connection state.
    pub async fn relay_report(&self) -> Vec<RelayReport> {
        let mut out: Vec<RelayReport> = self
            .client
            .relays()
            .await
            .into_iter()
            .filter(|(url, _)| !is_temp(url))
            .map(|(url, r)| {
                let caps = r.capabilities();
                RelayReport {
                    url: url.to_string(),
                    connected: r.status() == RelayStatus::Connected,
                    status: format!("{:?}", r.status()),
                    read: caps.has_read(),
                    write: caps.has_write(),
                }
            })
            .collect();
        out.sort_by(|a, b| b.write.cmp(&a.write).then(b.connected.cmp(&a.connected)).then(a.url.cmp(&b.url)));
        out
    }

    /// (Re)sends the live subscription to the current non-temporary read relays.
    async fn resubscribe(&self) -> bool {
        let Some(filter) = LIVE_FILTER.lock().ok().and_then(|f| f.clone()) else { return false };
        let id = SubscriptionId::new("boris-live");
        let relays: Vec<RelayUrl> = self
            .client
            .relays()
            .await
            .into_iter()
            .filter(|(u, r)| !is_temp(u) && r.capabilities().has_read())
            .map(|(u, _)| u)
            .collect();
        let _ = self.client.unsubscribe(&id).await;
        let target = ReqTarget::manual(relays.into_iter().map(|u| (u, vec![filter.clone()])));
        self.client.subscribe(target).with_id(id).await.is_ok()
    }

    /// Live updates: subscribes to the user's bookmark events from now on
    /// (saved from the browser extension, another client, …) and calls
    /// `on_change` shortly after each arrives (events are in the store by then).
    /// Runs until the client shuts down.
    pub async fn watch_reading_list<F>(&self, on_change: F)
    where
        F: Fn() + Send + 'static,
    {
        use futures::StreamExt;
        let filter = reading_list_filter(self.pubkey).since(Timestamp::now());
        let mut notifications = self.client.notifications();
        let id = SubscriptionId::new("boris-live");
        if let Ok(mut f) = LIVE_FILTER.lock() {
            *f = Some(filter);
        }
        if !self.resubscribe().await {
            log(|| "live updates unavailable".into());
            return;
        }
        log(|| "live updates: watching for new bookmarks".into());
        while let Some(n) = notifications.next().await {
            match n {
                ClientNotification::Event { subscription_id, event, .. } if subscription_id == id => {
                    log(|| format!("live update: kind {} {}", event.kind.as_u16(), &event.id.to_hex()[..8]));
                    // nostrdb ingests asynchronously; let the event land first.
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    on_change();
                }
                ClientNotification::Shutdown => break,
                _ => {}
            }
        }
    }

    async fn build_list(&self, mut events: Vec<RawEvent>) -> Vec<ReadingItem> {
        for ev in events.iter_mut() {
            if matches!(ev.kind, kind::BOOKMARK_LIST | kind::BOOKMARK_SET | kind::LEGACY_BOOKMARK_SET) && !ev.content.is_empty() {
                if let Some(private) = self.decrypt_private_tags(&ev.content, LIST_DECRYPT_WAIT).await {
                    ev.tags.extend(private);
                }
            }
        }
        build_reading_list(&events)
    }

    /// NIP-51 private items: a JSON tag array encrypted to self (NIP-44, or legacy NIP-04).
    /// Encrypts private list items to self, with the scheme the list already uses.
    async fn encrypt_private_tags(&self, tags: &[Vec<String>], legacy_nip04: bool) -> Result<String, SessionError> {
        let signer = self.signer()?;
        let pk = self.public_key();
        let json = serde_json::to_string(tags).map_err(err)?;
        let content = if legacy_nip04 { signer.nip04_encrypt(&pk, &json).await } else { signer.nip44_encrypt(&pk, &json).await }.map_err(err)?;
        // We know what it says: no need to ask the signer to decrypt it later.
        self.decrypted.lock().unwrap().insert(content.clone(), Decrypted::Done(Some(tags.to_vec())));
        Ok(content)
    }

    /// Decrypts private list items. A local key answers at once; a remote
    /// signer is asked once per ciphertext (in the background), and this waits
    /// at most `wait` for its answer.
    async fn decrypt_private_tags(&self, content: &str, wait: Duration) -> Option<Vec<Vec<String>>> {
        let signer = self.signer.clone()?;
        if let Signer::Local(_) = signer {
            return decrypt_with(&signer, self.pubkey, content).await;
        }
        let ask = {
            let mut cache = self.decrypted.lock().unwrap();
            match cache.get(content) {
                Some(Decrypted::Done(v)) => return v.clone(),
                Some(Decrypted::Pending) => false,
                None => {
                    cache.insert(content.to_string(), Decrypted::Pending);
                    true
                }
            }
        };
        if ask {
            let (cache, pk, content) = (self.decrypted.clone(), self.pubkey, content.to_string());
            tokio::spawn(async move {
                let out = decrypt_with(&signer, pk, &content).await;
                if out.is_none() {
                    debug(|| "remote signer couldn't decrypt a private list".into());
                }
                cache.lock().unwrap().insert(content, Decrypted::Done(out));
            });
        }
        let deadline = Instant::now() + wait;
        loop {
            if let Some(Decrypted::Done(v)) = self.decrypted.lock().unwrap().get(content) {
                return v.clone();
            }
            if Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Diagnostic: bookmark list events in the local store.
    pub async fn raw_bookmark_lists_local(&self) -> Vec<RawEvent> {
        let filter = Filter::new()
            .author(self.public_key())
            .kinds([Kind::from(kind::BOOKMARK_LIST), Kind::from(kind::BOOKMARK_SET), Kind::from(kind::LEGACY_BOOKMARK_SET)]);
        self.local(filter).await
    }

    /// Diagnostic: stored events by id.
    pub async fn events_local(&self, ids: &[String]) -> Vec<RawEvent> {
        let ids: Vec<EventId> = ids.iter().filter_map(|i| EventId::from_hex(i).ok()).collect();
        if ids.is_empty() {
            return Vec::new();
        }
        self.local(Filter::new().ids(ids)).await
    }

    /// Diagnostic: the raw bookmark list events (public tags only).
    pub async fn raw_bookmark_lists(&self) -> Vec<RawEvent> {
        let filter = Filter::new().author(self.public_key()).kinds([Kind::from(kind::BOOKMARK_LIST), Kind::from(kind::BOOKMARK_SET)]);
        self.fetch(filter).await.unwrap_or_default()
    }

    // -----------------------------------------------------------------------
    // Titles and prefetch
    // -----------------------------------------------------------------------

    /// Fills in titles of bookmarked notes/articles from the local store.
    pub async fn resolve_titles_local(&self, list: &mut [ReadingItem]) {
        let (ids, coords) = unresolved(list);
        if !ids.is_empty() {
            let events = self.local(Filter::new().ids(ids)).await;
            // Authors and people mentioned in these notes, by name, from the store.
            let mut people: Vec<String> = events.iter().map(|e| e.pubkey.clone()).collect();
            people.extend(events.iter().flat_map(|e| note::nostr_entities(&e.content)).filter_map(|e| entity_pubkey(&e)));
            let names = self.names_local(&people).await;
            apply_titles(list, &events, &names);
        }
        if !coords.is_empty() {
            let (authors, ds) = split_coords(&coords);
            let names = self.names_local(&authors.iter().map(|pk| pk.to_hex()).collect::<Vec<_>>()).await;
            let events = self.local(Filter::new().kind(Kind::LongFormTextNote).authors(authors).identifiers(ds)).await;
            apply_titles(list, &events, &names);
        }
    }

    /// Display names from the local store only.
    async fn names_local(&self, pubkeys: &[String]) -> HashMap<String, String> {
        let pks: HashSet<PublicKey> = pubkeys.iter().filter_map(|p| PublicKey::from_hex(p).ok()).collect();
        if pks.is_empty() {
            return HashMap::new();
        }
        names_from(&self.local(Filter::new().authors(pks).kind(Kind::Metadata)).await)
    }

    /// Fetches every bookmarked note and article that isn't stored yet (one
    /// batch per kind, using relay hints), plus the profiles of their
    /// authors — so opening any item afterwards is a local read. Then fills
    /// in titles.
    /// Titles for the first `visible` rows — one small batch, with the
    /// Primal fallback. Fills them into `list`.
    pub async fn prefetch_top(&self, list: &mut [ReadingItem], visible: usize) {
        let t = Instant::now();
        self.resolve_titles_local(list).await;
        let top: Vec<ReadingItem> = list.iter().take(visible).filter(|i| i.title.is_none() && !i.missing).cloned().collect();
        let (ids, coords) = unresolved(&top);
        if ids.is_empty() && coords.is_empty() {
            return;
        }
        let hints: Vec<String> = top.iter().filter_map(|i| i.relay_hint.clone()).collect::<HashSet<_>>().into_iter().collect();
        let relays = async {
            let notes = async {
                if !ids.is_empty() {
                    let _ = self.fetch_now(Filter::new().ids(ids.clone()), &hints).await;
                }
            };
            let articles = async {
                if !coords.is_empty() {
                    let (authors, ds) = split_coords(&coords);
                    let _ = self.fetch_now(Filter::new().kind(Kind::LongFormTextNote).authors(authors).identifiers(ds), &[]).await;
                }
            };
            tokio::join!(notes, articles);
        };
        relays.await;
        self.resolve_titles_local(list).await;
        log(|| format!("visible titles ready in {:.2}s", t.elapsed().as_secs_f64()));
    }

    pub async fn prefetch(&self, list: &mut [ReadingItem]) {
        self.resolve_titles_local(list).await;
        let misses = Misses::load(&self.misses_path());
        // Recently searched-for and not found anywhere: don't search again yet.
        for item in list.iter_mut().filter(|i| i.title.is_none()) {
            item.missing = misses.recent(&item.key());
        }
        let (ids, coords) = unresolved(&list.iter().filter(|i| !i.missing).cloned().collect::<Vec<_>>());
        log(|| format!("prefetch: {} notes, {} articles to fetch ({} skipped as recently missing)", ids.len(), coords.len(), list.iter().filter(|i| i.missing).count()));
        let hints: Vec<String> = {
            let set: HashSet<String> = list
                .iter()
                .filter(|i| i.title.is_none())
                .filter_map(|i| i.relay_hint.clone())
                .collect();
            set.into_iter().collect()
        };
        let notes = async {
            if !ids.is_empty() {
                let _ = self.fetch_from(Filter::new().ids(ids), &hints).await;
            }
        };
        let articles = async {
            if !coords.is_empty() {
                let (authors, ds) = split_coords(&coords);
                let _ = self.fetch(Filter::new().kind(Kind::LongFormTextNote).authors(authors).identifiers(ds)).await;
            }
        };
        let network_ok = !self.connected_relays(Duration::ZERO).await.is_empty();
        tokio::join!(notes, articles);
        self.resolve_titles_local(list).await;
        if network_ok {
            let mut misses = misses;
            for item in list.iter_mut() {
                let missing = item.title.is_none() && !matches!(item.target, ItemTarget::Web { .. });
                if missing && !item.missing {
                    misses.record(&item.key());
                }
                item.missing = missing;
            }
            misses.save(&self.misses_path());
        }

        // Authors' names, so notes render with names straight from the store.
        let ids: Vec<EventId> = list
            .iter()
            .filter_map(|i| match &i.target {
                ItemTarget::Event { id } => EventId::from_hex(id).ok(),
                _ => None,
            })
            .collect();
        let notes = if ids.is_empty() { Vec::new() } else { self.local(Filter::new().ids(ids)).await };
        let mut people: Vec<String> = notes.iter().map(|e| e.pubkey.clone()).collect();
        people.extend(notes.iter().flat_map(|e| note::nostr_entities(&e.content)).filter_map(|e| entity_pubkey(&e)));
        people.extend(list.iter().filter_map(|i| match &i.target {
            ItemTarget::Article { coordinate } => parse_coordinate(coordinate).map(|(_, pk, _)| pk.to_hex()),
            _ => None,
        }));
        if !people.is_empty() {
            self.names(&people).await;
            // Titles may mention people, and subtitles show authors, whose names just arrived.
            for item in list.iter_mut().filter(|i| !matches!(i.target, ItemTarget::Web { .. })) {
                item.title = None;
            }
            self.resolve_titles_local(list).await;
        }
    }

    /// The last trust answer for this user, saved so the feed's "Trusted"
    /// filter works the moment Boris opens (a fresh check follows).
    pub fn trust_cached(&self) -> Option<Trust> {
        let bytes = std::fs::read(self.trust_path()).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    pub fn save_trust(&self, trust: &Trust) {
        if trust.source == TrustSource::Unknown {
            return;
        }
        if let Ok(json) = serde_json::to_vec(trust) {
            let _ = std::fs::write(self.trust_path(), json);
        }
    }

    fn trust_path(&self) -> std::path::PathBuf {
        let home = std::env::var_os("HOME").unwrap_or_default();
        Path::new(&home).join(format!("Library/Application Support/com.withboris.native/trust-{}.json", &self.pubkey.to_hex()[..16]))
    }

    /// Display names from the store only (no network).
    pub async fn names_stored(&self, pubkeys: &[String]) -> HashMap<String, String> {
        self.names_local(pubkeys).await
    }

    fn misses_path(&self) -> std::path::PathBuf {
        let home = std::env::var_os("HOME").unwrap_or_default();
        Path::new(&home).join("Library/Application Support/com.withboris.native/missing-v2.json")
    }

    // -----------------------------------------------------------------------
    // Content
    // -----------------------------------------------------------------------

    /// Any event by id: local store first, then relays (user's, hint).
    pub async fn fetch_event(&self, id: &str, relay_hint: Option<&str>) -> Result<Option<RawEvent>, SessionError> {
        let eid = EventId::from_hex(id).map_err(|e| SessionError::Invalid(e.to_string()))?;
        let filter = Filter::new().id(eid);
        if let Some(ev) = self.local(filter.clone()).await.into_iter().next() {
            return Ok(Some(ev));
        }
        let extra: Vec<String> = relay_hint.map(str::to_string).into_iter().collect();
        let (found, _) = tokio::join!(self.fetch_from(filter.clone(), &extra), self.add_user_relays());
        if let Some(ev) = found?.into_iter().next() {
            return Ok(Some(ev));
        }
        // The user's relays may have just been added: one more try.
        Ok(self.fetch(filter).await?.into_iter().next())
    }

    /// A long-form article: local store first, then relays, then the
    /// author's own relays (outbox).
    pub async fn fetch_article(&self, coordinate: &str, relay_hint: Option<&str>) -> Result<Option<LongForm>, SessionError> {
        let (pk, filter) = article_filter(coordinate).ok_or_else(|| SessionError::Invalid(coordinate.into()))?;
        if let Some(a) = latest_article(&self.local(filter.clone()).await) {
            return Ok(Some(a));
        }
        // Your relays, plus the hint and the author's own write relays (asked
        // directly, as temporary read-only relays).
        let mut extra: Vec<String> = relay_hint.map(str::to_string).into_iter().collect();
        extra.extend(self.author_write_relays(pk).await);
        if let Some(a) = latest_article(&self.fetch_from(filter.clone(), &extra).await?) {
            return Ok(Some(a));
        }
        self.add_user_relays().await;
        Ok(latest_article(&self.fetch(filter).await?))
    }

    /// Highlights already stored locally (instant).
    /// The user plus everyone they follow (latest kind 3 in the store).
    /// Highlights are only shown from these authors.
    pub async fn circle(&self) -> Vec<PublicKey> {
        let lists = self.local(Filter::new().author(self.pubkey).kind(Kind::ContactList)).await;
        let mut out: HashSet<PublicKey> = lists
            .iter()
            .max_by_key(|e| e.created_at)
            .map(|e| e.tags_named("p").filter_map(|t| t.first()).filter_map(|pk| PublicKey::from_hex(pk).ok()).collect())
            .unwrap_or_default();
        out.insert(self.pubkey);
        out.into_iter().collect()
    }

    /// Stored highlights of an item, by the user and people they follow.
    pub async fn highlights_local(&self, target: &ItemTarget) -> Vec<Highlight> {
        let circle = self.circle().await;
        let events = match target {
            ItemTarget::Event { id } => self.local_referencing(kind::HIGHLIGHT, id),
            _ => self.local(highlight_filter(target).authors(circle.clone())).await,
        };
        let allowed: HashSet<String> = circle.iter().map(|pk| pk.to_hex()).collect();
        events.iter().filter(|e| allowed.contains(&e.pubkey)).filter_map(Highlight::from_event).collect()
    }

    /// Stored events of `kind` with an `e` tag pointing at `id`.
    ///
    /// nostrdb stores 64-hex `e`-tag values as binary ids, so the generic
    /// adapter's string tag filter never matches them; query natively instead.
    fn local_referencing(&self, kind: u16, id: &str) -> Vec<RawEvent> {
        let (Some(db), Ok(eid)) = (self.ndb.as_ref(), EventId::from_hex(id)) else { return Vec::new() };
        let ndb: &nostrdb::Ndb = db;
        let Ok(txn) = nostrdb::Transaction::new(ndb) else { return Vec::new() };
        let filter = nostrdb::Filter::new().kinds([kind as u64]).event(eid.as_bytes()).limit(500).build();
        let out: Vec<RawEvent> = ndb
            .query(&txn, &[filter], 500)
            .map(|results| {
                results.iter().filter_map(|r| r.note.json().ok()).filter_map(|j| serde_json::from_str(&j).ok()).collect()
            })
            .unwrap_or_default();
        debug(|| format!("local #e: {} events", out.len()));
        out
    }

    /// Highlights refreshed from relays (merged with what's stored).
    pub async fn highlights_for(&self, target: &ItemTarget) -> Result<Vec<Highlight>, SessionError> {
        // Only ask relays for highlights by the user and people they follow.
        self.fetch(highlight_filter(target).authors(self.circle().await)).await?;
        Ok(self.highlights_local(target).await)
    }

    // -----------------------------------------------------------------------
    // Explore: the highlight feed
    // -----------------------------------------------------------------------

    /// Stored highlights from everyone, newest first (instant).
    pub async fn highlight_feed_local(&self) -> Vec<Highlight> {
        let mut events = self.local(Filter::new().kind(Kind::from(kind::HIGHLIGHT)).limit(FEED_LIMIT)).await;
        events.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        events.iter().filter_map(Highlight::from_event).collect()
    }

    /// Pulls highlights from the read relays: the newest [`FEED_LIMIT`], or
    /// only what's new since `since`. Returns the stored feed afterwards.
    pub async fn sync_highlight_feed(&self, since: Option<i64>) -> Result<Vec<Highlight>, SessionError> {
        let mut filter = Filter::new().kind(Kind::from(kind::HIGHLIGHT)).limit(FEED_LIMIT);
        if let Some(since) = since {
            filter = filter.since(Timestamp::from(since.max(0) as u64));
        }
        self.fetch(filter).await?;
        Ok(self.highlight_feed_local().await)
    }

    /// Who counts as trusted for the feed's "Trusted" filter, among `authors`.
    ///
    /// WoT relays only accept events from people their operators' web of trust
    /// includes, so anyone they hold a profile or highlight from is trusted.
    /// If none of them can be reached, falls back to people followed by
    /// people you follow. You and your follows are always trusted.
    pub async fn trusted_authors(&self, authors: &[String]) -> Trust {
        let circle: HashSet<String> = self.circle().await.iter().map(|pk| pk.to_hex()).collect();
        let unknown: Vec<PublicKey> = authors
            .iter()
            .filter(|a| !circle.contains(*a))
            .collect::<HashSet<_>>()
            .into_iter()
            .filter_map(|a| PublicKey::from_hex(a).ok())
            .collect();
        let wot: Vec<String> = WOT_RELAYS.iter().map(|s| s.to_string()).collect();
        let mut pubkeys = circle.clone();
        let mut reached = 0;
        for chunk in unknown.chunks(200) {
            let filter = Filter::new().authors(chunk.to_vec()).kinds([Kind::Metadata, Kind::from(kind::HIGHLIGHT)]).limit(4000);
            let (events, r) = self.fetch_only(filter, &wot).await;
            reached = reached.max(r);
            pubkeys.extend(events.into_iter().map(|e| e.pubkey));
            if r == 0 {
                break;
            }
        }
        if unknown.is_empty() {
            // Nothing to check: say whether the WoT relays are up anyway.
            reached = self.fetch_only(Filter::new().kind(Kind::Metadata).limit(1), &wot).await.1;
        }
        if reached > 0 {
            return Trust { pubkeys, source: TrustSource::WotRelays(reached) };
        }
        // Both WoT relays down: people your follows follow.
        let follows: Vec<PublicKey> = circle.iter().filter_map(|p| PublicKey::from_hex(p).ok()).collect();
        let mut lists = self.local(Filter::new().authors(follows.clone()).kind(Kind::ContactList)).await;
        if lists.len() < follows.len() / 2 {
            for chunk in follows.chunks(200) {
                if let Ok(more) = self.fetch(Filter::new().authors(chunk.to_vec()).kind(Kind::ContactList)).await {
                    lists.extend(more);
                }
            }
        }
        for list in &lists {
            pubkeys.extend(list.tags_named("p").filter_map(|t| t.first()).filter(|p| p.len() == 64).cloned());
        }
        Trust { pubkeys, source: TrustSource::FollowsOfFollows }
    }

    /// Display names for pubkeys (hex): local store first, relays for the rest.
    pub async fn names(&self, pubkeys: &[String]) -> HashMap<String, String> {
        let pks: Vec<PublicKey> = {
            let set: HashSet<PublicKey> = pubkeys.iter().filter_map(|p| PublicKey::from_hex(p).ok()).collect();
            set.into_iter().collect()
        };
        if pks.is_empty() {
            return HashMap::new();
        }
        let filter = Filter::new().authors(pks.clone()).kind(Kind::Metadata);
        let mut out = names_from(&self.local(filter).await);
        let missing: Vec<PublicKey> = pks.into_iter().filter(|pk| !out.contains_key(&pk.to_hex())).collect();
        if !missing.is_empty() {
            if let Ok(events) = self.fetch(Filter::new().authors(missing).kind(Kind::Metadata)).await {
                out.extend(names_from(&events));
            }
        }
        out
    }

    /// Renders a note (kind 1, or any text event) as a document, with
    /// author and mentioned people shown by name.
    pub async fn note_document(&self, ev: &RawEvent) -> Document {
        let mut pubkeys = vec![ev.pubkey.clone()];
        pubkeys.extend(note::nostr_entities(&ev.content).iter().filter_map(|e| entity_pubkey(e)));
        let names = self.names(&pubkeys).await;
        let author = names.get(&ev.pubkey).cloned().unwrap_or_else(|| short_npub(&ev.pubkey));
        let resolve = |entity: &str| -> note::Mention {
            let link = Some(format!("https://njump.me/{entity}"));
            match entity_pubkey(entity) {
                Some(pk) => note::Mention { text: format!("@{}", names.get(&pk).cloned().unwrap_or_else(|| short_npub(&pk))), link },
                None => note::Mention { text: "\u{2197} nostr link".into(), link },
            }
        };
        Document {
            meta: Meta { title: format!("Note by {author}"), byline: Some(author), published_at: Some(ev.created_at), ..Default::default() },
            blocks: note::note_to_blocks(&ev.content, &resolve),
        }
    }

    pub async fn profile(&self, pubkey: PublicKey) -> Profile {
        let filter = Filter::new().author(pubkey).kind(Kind::Metadata).limit(1);
        let mut events = self.local(filter.clone()).await;
        if events.is_empty() {
            events = self.fetch(filter).await.unwrap_or_default();
        }
        let Some(ev) = events.iter().max_by_key(|e| e.created_at) else { return Profile::default() };
        let json: serde_json::Value = serde_json::from_str(&ev.content).unwrap_or_default();
        let s = |k: &str| json.get(k).and_then(|v| v.as_str()).map(str::to_string).filter(|v| !v.is_empty());
        Profile { name: s("display_name").or_else(|| s("name")), picture: s("picture") }
    }

    // -----------------------------------------------------------------------
    // Writing
    // -----------------------------------------------------------------------

    /// Saves a link to the reading list (NIP-B0 web bookmark).
    pub async fn save_web_bookmark(
        &self,
        url: &str,
        title: Option<&str>,
        description: Option<&str>,
        tags: &[String],
    ) -> Result<WebBookmark, SessionError> {
        let template = WebBookmark::template(url, title, description, tags, now()).map_err(|e| SessionError::Invalid(e.to_string()))?;
        let ev = self.publish(template).await?;
        WebBookmark::from_event(&ev).ok_or_else(|| SessionError::Invalid("bookmark".into()))
    }

    /// Signs and publishes a highlight (kind 9802).
    pub async fn publish_highlight(&self, template: EventTemplate) -> Result<Highlight, SessionError> {
        let ev = self.publish(template).await?;
        Highlight::from_event(&ev).ok_or_else(|| SessionError::Invalid("highlight".into()))
    }

    pub async fn delete_web_bookmark(&self, bookmark: &WebBookmark) -> Result<(), SessionError> {
        self.publish(delete_web_bookmark_template(bookmark, now())).await.map(|_| ())
    }

    // -----------------------------------------------------------------------
    // Removing, restoring and archiving reading-list items
    // -----------------------------------------------------------------------

    /// The newest version of each of the user's bookmark lists (from the store).
    /// Saves someone else's item to your reading list: a web page as a web
    /// bookmark, a note or article as an entry in your bookmark list (kind
    /// 10003, created if you have none). Already there: nothing changes.
    /// Returns the item as it now is in your list.
    pub async fn save_item(&self, item: &ReadingItem) -> Result<ReadingItem, SessionError> {
        let saved = |item: &ReadingItem| ReadingItem { saved_at: now(), archived: false, archive_reactions: vec![], web_bookmark: None, ..item.clone() };
        let entry = match &item.target {
            ItemTarget::Web { url } => {
                let b = self.save_web_bookmark(url, item.title.as_deref(), item.description.as_deref(), &item.tags).await?;
                return Ok(ReadingItem { saved_at: b.created_at, web_bookmark: Some(b), ..saved(item) });
            }
            ItemTarget::Event { id } => vec!["e".to_string(), id.clone()],
            ItemTarget::Article { coordinate } => vec!["a".to_string(), coordinate.clone()],
        };
        let mut entry = entry;
        if let Some(hint) = &item.relay_hint {
            entry.push(hint.clone());
        }
        // The freshest copy of the list first: republishing a stale one
        // would drop items saved elsewhere meanwhile.
        let _ = self.fetch(Filter::new().author(self.pubkey).kind(Kind::from(kind::BOOKMARK_LIST))).await;
        let list = self.my_lists().await.into_iter().find(|l| l.kind == kind::BOOKMARK_LIST);
        match list {
            Some(list) => {
                let (_, present) = boris_core::events::tags_without(&list.tags, &item.target);
                if present.is_empty() {
                    let mut tags = list.tags.clone();
                    tags.push(entry);
                    self.republish_list(&list, tags, None).await?;
                }
            }
            None => {
                self.publish(EventTemplate { kind: kind::BOOKMARK_LIST, created_at: now(), tags: vec![entry], content: String::new() }).await?;
            }
        }
        Ok(saved(item))
    }

    async fn my_lists(&self) -> Vec<RawEvent> {
        let filter = Filter::new()
            .author(self.pubkey)
            .kinds([Kind::from(kind::BOOKMARK_LIST), Kind::from(kind::BOOKMARK_SET), Kind::from(kind::LEGACY_BOOKMARK_SET)]);
        let mut latest: HashMap<(u16, String), RawEvent> = HashMap::new();
        for ev in self.local(filter).await {
            let key = (ev.kind, ev.tag("d").unwrap_or_default().to_string());
            if latest.get(&key).is_none_or(|p| p.created_at < ev.created_at) {
                latest.insert(key, ev);
            }
        }
        latest.into_values().collect()
    }

    /// Republishes a list with new public tags / private items (same kind, same d).
    async fn republish_list(&self, list: &RawEvent, public: Vec<Vec<String>>, private: Option<Vec<Vec<String>>>) -> Result<RawEvent, SessionError> {
        let content = match private {
            Some(items) if !items.is_empty() => self.encrypt_private_tags(&items, list.content.contains("?iv=")).await?,
            Some(_) => String::new(),
            None => list.content.clone(),
        };
        // Always newer than the version being replaced.
        let created_at = now().max(list.created_at + 1);
        self.publish(EventTemplate { kind: list.kind, created_at, tags: public, content }).await
    }

    /// Removes an item from the reading list. A web bookmark gets a NIP-09
    /// deletion request; an entry in a bookmark list is removed by
    /// republishing the list without it (relays always replace the old list).
    /// The returned [`Removal`] can be [`restore`](Self::restore)d.
    pub async fn remove_item(&self, item: &ReadingItem) -> Result<Removal, SessionError> {
        if let Some(b) = &item.web_bookmark {
            let ev = self.publish(delete_web_bookmark_template(b, now())).await?;
            return Ok(Removal::WebBookmark { bookmark: b.clone(), deletion: ev.id });
        }
        for list in self.my_lists().await {
            let (public, removed) = boris_core::events::tags_without(&list.tags, &item.target);
            if !removed.is_empty() {
                self.republish_list(&list, public, None).await?;
                return Ok(Removal::ListEntry { list_kind: list.kind, d: list.tag("d").map(str::to_string), entries: removed, private: false });
            }
            if list.content.is_empty() {
                continue;
            }
            let Some(items) = self.decrypt_private_tags(&list.content, EDIT_DECRYPT_WAIT).await else { continue };
            let (kept, removed) = boris_core::events::tags_without(&items, &item.target);
            if !removed.is_empty() {
                self.republish_list(&list, list.tags.clone(), Some(kept)).await?;
                return Ok(Removal::ListEntry { list_kind: list.kind, d: list.tag("d").map(str::to_string), entries: removed, private: true });
            }
        }
        Err(SessionError::Invalid("This item wasn't found in your bookmark lists.".into()))
    }

    /// Undoes a [`remove_item`](Self::remove_item).
    pub async fn restore(&self, removal: &Removal) -> Result<(), SessionError> {
        match removal {
            Removal::WebBookmark { bookmark: b, .. } => {
                // A newer bookmark isn't covered by the earlier deletion request.
                self.save_web_bookmark(&b.url, b.title.as_deref(), Some(&b.description), &b.tags).await.map(|_| ())
            }
            Removal::ListEntry { list_kind, d, entries, private } => {
                let list = self
                    .my_lists()
                    .await
                    .into_iter()
                    .find(|l| l.kind == *list_kind && l.tag("d").map(str::to_string) == *d)
                    .ok_or_else(|| SessionError::Invalid("The bookmark list is gone.".into()))?;
                if *private {
                    let mut items = if list.content.is_empty() {
                        Vec::new()
                    } else {
                        self.decrypt_private_tags(&list.content, EDIT_DECRYPT_WAIT)
                            .await
                            .ok_or_else(|| SessionError::Invalid("Couldn't decrypt your private bookmarks.".into()))?
                    };
                    items.extend(entries.iter().cloned());
                    self.republish_list(&list, list.tags.clone(), Some(items)).await.map(|_| ())
                } else {
                    let mut tags = list.tags.clone();
                    tags.extend(entries.iter().cloned());
                    self.republish_list(&list, tags, None).await.map(|_| ())
                }
            }
        }
    }

    /// Marks an item as read/finished: a 📚 reaction, like web Boris.
    /// Returns the reaction's id.
    pub async fn archive_item(&self, item: &ReadingItem) -> Result<String, SessionError> {
        use boris_core::events::{event_archive_template, website_archive_template};
        let template = match &item.target {
            ItemTarget::Web { url } => website_archive_template(url, now()),
            ItemTarget::Event { id } => {
                let ev = self.fetch_event(id, item.relay_hint.as_deref()).await?.ok_or_else(|| SessionError::Invalid("Note not found.".into()))?;
                let coordinate = LongForm::from_event(&ev).map(|a| a.coordinate());
                event_archive_template(id, &ev.pubkey, ev.kind, coordinate.as_deref(), now())
            }
            ItemTarget::Article { coordinate } => {
                let a = self.fetch_article(coordinate, item.relay_hint.as_deref()).await?.ok_or_else(|| SessionError::Invalid("Article not found.".into()))?;
                event_archive_template(&a.event_id, &a.pubkey, kind::LONG_FORM, Some(coordinate), now())
            }
        };
        Ok(self.publish(template).await?.id)
    }

    /// Moves an item back from the archive (deletes its 📚 reactions).
    pub async fn unarchive_item(&self, item: &ReadingItem) -> Result<(), SessionError> {
        if item.archive_reactions.is_empty() {
            return Ok(());
        }
        let of_kind = if matches!(item.target, ItemTarget::Web { .. }) { kind::WEBSITE_REACTION } else { kind::REACTION };
        self.publish(boris_core::events::deletion_template(&item.archive_reactions, of_kind, now())).await.map(|_| ())
    }

    /// After a deletion: how many of the connected write relays still return
    /// the event (`still`, `asked`). Deletion is a request; this shows what
    /// relays actually did.
    pub async fn relays_still_holding(&self, event_id: &str) -> (usize, usize) {
        use futures::StreamExt;
        let Ok(id) = EventId::from_hex(event_id) else { return (0, 0) };
        let relays: Vec<RelayUrl> = self
            .client
            .relays()
            .await
            .into_iter()
            .filter(|(_, r)| r.status() == RelayStatus::Connected && r.capabilities().has_write())
            .map(|(u, _)| u)
            .collect();
        let checks = relays.iter().map(|url| async move {
            let target = ReqTarget::single(url.clone(), vec![Filter::new().id(id)]);
            match self.client.stream_events(target).timeout(Duration::from_secs(4)).await {
                Ok(mut stream) => matches!(tokio::time::timeout(Duration::from_secs(4), stream.next()).await, Ok(Some((_, Ok(_))))),
                Err(_) => false,
            }
        });
        let results = futures::future::join_all(checks).await;
        (results.iter().filter(|still| **still).count(), relays.len())
    }
}

/// What [`Session::remove_item`] did, so it can be undone.
#[derive(Debug, Clone)]
pub enum Removal {
    /// A NIP-09 deletion request was published for this bookmark.
    WebBookmark { bookmark: WebBookmark, deletion: String },
    /// These entries were removed from a bookmark list (public or private part).
    ListEntry { list_kind: u16, d: Option<String>, entries: Vec<Vec<String>>, private: bool },
}

/// Items searched for and not found, with when (unix secs). Retried after 12h.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Misses(HashMap<String, i64>);

impl Misses {
    const RETRY_AFTER: i64 = 12 * 3600;

    fn load(path: &Path) -> Self {
        std::fs::read(path).ok().and_then(|d| serde_json::from_slice(&d).ok()).unwrap_or_default()
    }

    fn save(&self, path: &Path) {
        if let Ok(d) = serde_json::to_vec(self) {
            let _ = std::fs::write(path, d);
        }
    }

    fn recent(&self, key: &str) -> bool {
        self.0.get(key).is_some_and(|&at| now() - at < Self::RETRY_AFTER)
    }

    fn record(&mut self, key: &str) {
        self.0.insert(key.to_string(), now());
    }
}

/// Unresolved note ids and article coordinates in a list.
fn unresolved(list: &[ReadingItem]) -> (Vec<EventId>, Vec<String>) {
    let mut ids = Vec::new();
    let mut coords = Vec::new();
    for item in list.iter().filter(|i| i.title.is_none()) {
        match &item.target {
            ItemTarget::Event { id } => ids.extend(EventId::from_hex(id).ok()),
            ItemTarget::Article { coordinate } => coords.push(coordinate.clone()),
            ItemTarget::Web { .. } => {}
        }
    }
    (ids, coords)
}

fn split_coords(coords: &[String]) -> (HashSet<PublicKey>, HashSet<String>) {
    let mut authors = HashSet::new();
    let mut ds = HashSet::new();
    for c in coords {
        if let Some((_, pk, d)) = parse_coordinate(c) {
            authors.insert(pk);
            ds.insert(d);
        }
    }
    (authors, ds)
}

fn apply_titles(list: &mut [ReadingItem], events: &[RawEvent], names: &HashMap<String, String>) {
    let name = |entity: &str| entity_pubkey(entity).map(|pk| names.get(&pk).cloned().unwrap_or_else(|| short_npub(&pk)));
    for item in list.iter_mut().filter(|i| i.title.is_none()) {
        match &item.target {
            ItemTarget::Event { id } => {
                let Some(ev) = events.iter().find(|e| &e.id == id) else { continue };
                item.author = names.get(&ev.pubkey).cloned();
                item.event_kind = Some(ev.kind);
                if let Some(a) = LongForm::from_event(ev) {
                    item.title = Some(a.title);
                    item.description = a.summary;
                } else {
                    // The note's link: an article, or failing that a video file.
                    item.description = note::article_url(&ev.content)
                        .or_else(|| note::urls(&ev.content).into_iter().find(|u| boris_core::events::is_video_url(u)));
                    item.title = note::note_title(&ev.content, 90, &name).or_else(|| {
                        let urls = note::urls(&ev.content);
                        if item.description.as_deref().is_some_and(boris_core::events::is_video_url) {
                            Some("Video".into())
                        } else if let Some(link) = item.description.as_deref() {
                            Some(format!("Link: {}", link.split("://").nth(1).unwrap_or(link).split('/').next().unwrap_or(link)))
                        } else if urls.iter().any(|u| note::is_image_url(u)) {
                            Some("Image".into())
                        } else if !urls.is_empty() {
                            Some("Video".into())
                        } else {
                            Some("Note".into())
                        }
                    });
                }
            }
            ItemTarget::Article { coordinate } => {
                let found = events.iter().filter_map(LongForm::from_event).filter(|a| &a.coordinate() == coordinate).max_by_key(|a| a.created_at);
                if let Some(a) = found {
                    item.author = names.get(&a.pubkey).cloned();
                    item.title = Some(a.title);
                    item.description = a.summary;
                }
            }
            ItemTarget::Web { .. } => {}
        }
    }
}

fn names_from(events: &[RawEvent]) -> HashMap<String, String> {
    let mut latest: HashMap<&str, &RawEvent> = HashMap::new();
    for ev in events {
        if latest.get(ev.pubkey.as_str()).is_none_or(|p| p.created_at < ev.created_at) {
            latest.insert(&ev.pubkey, ev);
        }
    }
    latest
        .into_iter()
        .filter_map(|(pk, ev)| {
            let json: serde_json::Value = serde_json::from_str(&ev.content).ok()?;
            let name = ["display_name", "name"]
                .iter()
                .find_map(|k| json.get(k).and_then(|v| v.as_str()).map(str::trim).filter(|v| !v.is_empty()).map(str::to_string))?;
            Some((pk.to_string(), name))
        })
        .collect()
}

/// Pubkey (hex) named by an npub/nprofile entity.
fn entity_pubkey(entity: &str) -> Option<String> {
    match Nip19::from_bech32(entity).ok()? {
        Nip19::Pubkey(pk) => Some(pk.to_hex()),
        Nip19::Profile(p) => Some(p.public_key.to_hex()),
        _ => None,
    }
}

fn short_npub(hex: &str) -> String {
    PublicKey::from_hex(hex)
        .ok()
        .and_then(|pk| pk.to_bech32().ok())
        .map(|n| format!("{}\u{2026}{}", &n[..10], &n[n.len() - 4..]))
        .unwrap_or_else(|| hex.chars().take(8).collect())
}

fn parse_coordinate(c: &str) -> Option<(u16, PublicKey, String)> {
    let mut parts = c.splitn(3, ':');
    let k = parts.next()?.parse().ok()?;
    let pk = PublicKey::from_hex(parts.next()?).ok()?;
    Some((k, pk, parts.next().unwrap_or_default().to_string()))
}

/// `naddr1…` for a `kind:pubkey:d` coordinate.
pub fn naddr(coordinate: &str) -> Option<String> {
    let (k, pk, d) = parse_coordinate(coordinate)?;
    let c = Coordinate { kind: Kind::from(k), public_key: pk, identifier: d };
    Nip19Coordinate::new(c, Vec::<RelayUrl>::new()).to_bech32().ok()
}

/// `note1…` for a hex event id.
pub fn nevent(id: &str) -> Option<String> {
    EventId::from_hex(id).ok()?.to_bech32().ok()
}

/// Parses an npub or hex public key.
pub fn parse_public_key(s: &str) -> Option<PublicKey> {
    let s = s.trim().trim_start_matches("nostr:");
    PublicKey::parse(s).ok().or_else(|| Nip19Profile::from_bech32(s).ok().map(|p| p.public_key))
}

/// A public key as an npub.
pub fn npub_of(pk: &PublicKey) -> String {
    pk.to_bech32().unwrap_or_else(|_| pk.to_hex())
}

#[cfg(test)]
mod tests {
    //! Reading-list changes against a real (in-process) relay and a real
    //! nostrdb store: these rewrite the user's own lists, so they're tested
    //! end to end, including the encrypted private part.
    use super::*;
    use boris_core::events::{ItemTarget, ReadingItem};
    use nostr_sdk::prelude::MockRelay;

    async fn setup() -> (Session, MockRelay, std::path::PathBuf) {
        let relay = MockRelay::run().await.unwrap();
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("boris-test-{}-{n}", std::process::id()));
        let ndb = open_db(&dir);
        let client = Client::builder().database(ndb.clone().unwrap()).build();
        client.add_relay(relay.url().await).capabilities(RelayCapabilities::READ | RelayCapabilities::WRITE).await.unwrap();
        client.connect().and_wait(Duration::from_secs(3)).await;
        let keys = Keys::generate();
        let session = Session { client, ndb, user_relays: Default::default(), pubkey: keys.public_key(), signer: Some(Signer::Local(keys)), decrypted: Default::default() };
        (session, relay, dir)
    }

    fn item(target: ItemTarget) -> ReadingItem {
        ReadingItem {
            target,
            title: None,
            description: None,
            tags: vec![],
            saved_at: 0,
            web_bookmark: None,
            relay_hint: None,
            missing: false,
            position: 0,
            author: None,
            event_kind: None,
            archived: false,
            archive_reactions: vec![],
        }
    }

    async fn settle() {
        tokio::time::sleep(Duration::from_millis(300)).await; // nostrdb ingests asynchronously
    }

    async fn latest_list(s: &Session) -> RawEvent {
        s.my_lists().await.into_iter().find(|l| l.kind == kind::BOOKMARK_LIST).expect("list")
    }

    fn has(tags: &[Vec<String>], name: &str, value: &str) -> bool {
        tags.iter().any(|t| t.first().map(String::as_str) == Some(name) && t.get(1).map(String::as_str) == Some(value))
    }

    #[tokio::test]
    async fn remove_and_restore_public_and_private_list_entries() {
        let (s, _relay, dir) = setup().await;
        let private = s.encrypt_private_tags(&[vec!["e".into(), "bb".repeat(32)]], false).await.unwrap();
        s.publish(EventTemplate {
            kind: kind::BOOKMARK_LIST,
            created_at: now() - 10,
            tags: vec![vec!["e".into(), "aa".repeat(32)], vec!["r".into(), "https://x.com/1".into()]],
            content: private,
        })
        .await
        .unwrap();
        settle().await;

        // Public entry: removed from the tags; the private part is untouched.
        let removal = s.remove_item(&item(ItemTarget::Event { id: "aa".repeat(32) })).await.unwrap();
        settle().await;
        let list = latest_list(&s).await;
        assert!(!has(&list.tags, "e", &"aa".repeat(32)));
        assert!(has(&list.tags, "r", "https://x.com/1"));
        assert!(has(&s.decrypt_private_tags(&list.content, EDIT_DECRYPT_WAIT).await.unwrap(), "e", &"bb".repeat(32)), "private items kept");
        s.restore(&removal).await.unwrap();
        settle().await;
        assert!(has(&latest_list(&s).await.tags, "e", &"aa".repeat(32)), "undo puts it back");

        // Private entry: re-encrypted without it; public tags untouched.
        let removal = s.remove_item(&item(ItemTarget::Event { id: "bb".repeat(32) })).await.unwrap();
        assert!(matches!(removal, Removal::ListEntry { private: true, .. }));
        settle().await;
        let list = latest_list(&s).await;
        assert!(s.decrypt_private_tags(&list.content, EDIT_DECRYPT_WAIT).await.unwrap_or_default().is_empty());
        assert!(has(&list.tags, "e", &"aa".repeat(32)) && has(&list.tags, "r", "https://x.com/1"));
        s.restore(&removal).await.unwrap();
        settle().await;
        let list = latest_list(&s).await;
        assert!(has(&s.decrypt_private_tags(&list.content, EDIT_DECRYPT_WAIT).await.unwrap(), "e", &"bb".repeat(32)), "undo restores the private entry");

        // The reading list reflects it all.
        let reading = s.reading_list_local().await;
        assert_eq!(reading.len(), 3, "{reading:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn parses_npub_nprofile_hex_and_nostr_links() {
        let pk = Keys::generate().public_key();
        let npub = npub_of(&pk);
        let nprofile = Nip19Profile::new(pk, [RelayUrl::parse("wss://relay.damus.io").unwrap()]).to_bech32().unwrap();
        for s in [npub.clone(), format!("nostr:{npub}"), nprofile, pk.to_hex(), format!("  {npub} ")] {
            assert_eq!(parse_public_key(&s), Some(pk), "{s}");
        }
        assert_eq!(parse_public_key("name@example.com"), None);
    }

    /// Viewing someone: their public bookmarks and highlights, never their
    /// private items, and no signing.
    #[tokio::test]
    async fn view_of_someone_is_public_and_read_only() {
        let (s, _relay, dir) = setup().await;
        let private = s.encrypt_private_tags(&[vec!["e".into(), "bb".repeat(32)]], false).await.unwrap();
        s.publish(EventTemplate {
            kind: kind::BOOKMARK_LIST,
            created_at: now() - 10,
            tags: vec![vec!["e".into(), "aa".repeat(32)], vec!["r".into(), "https://x.com/1".into()]],
            content: private,
        })
        .await
        .unwrap();
        let template = boris_core::events::highlight_template("a fine line", &ItemTarget::Web { url: "https://x.com/1".into() }, None, None, None, now(), None, None);
        s.publish_highlight(template).await.unwrap();
        settle().await;

        // Someone else (no key of theirs) looking at this user.
        let viewer = s.view_of(s.public_key());
        assert!(!viewer.can_sign());
        let list = viewer.reading_list_local().await;
        assert_eq!(list.len(), 2, "public items only: {list:?}");
        assert!(!list.iter().any(|i| i.target == ItemTarget::Event { id: "bb".repeat(32) }), "private item stays private");
        let hs = viewer.highlights_by_author(false).await;
        assert_eq!(hs.len(), 1);
        assert_eq!(hs[0].text, "a fine line");
        assert!(viewer.publish(EventTemplate { kind: 1, created_at: now(), tags: vec![], content: "x".into() }).await.is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// With a remote signer, private list items are decrypted by the signer,
    /// once per ciphertext; later reads come from the cache.
    #[tokio::test]
    async fn remote_signer_decrypts_private_items_once() {
        let (mut s, _relay, dir) = setup().await;
        let Some(Signer::Local(user)) = s.signer.clone() else { panic!() };
        let (_signer_relay, link) = remote::tests::run_signer(&user, None).await;
        s.signer = Some(remote::pair_bunker(&link).await.unwrap().signer);

        let items = vec![vec!["e".to_string(), "cc".repeat(32)]];
        let content = s.encrypt_private_tags(&items, false).await.unwrap();
        s.decrypted.lock().unwrap().clear();
        assert_eq!(s.decrypt_private_tags(&content, EDIT_DECRYPT_WAIT).await, Some(items.clone()), "decrypted by the signer");
        assert!(matches!(s.decrypted.lock().unwrap().get(&content), Some(Decrypted::Done(Some(_)))), "answer cached");
        assert_eq!(s.decrypt_private_tags(&content, Duration::ZERO).await, Some(items), "served from cache");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Saving someone else's note and article to your list: a new bookmark
    /// list at first, then added to it (keeping what's there, and the
    /// private part), never twice.
    #[tokio::test]
    async fn save_item_adds_to_your_bookmark_list() {
        let (s, _relay, dir) = setup().await;
        let note = ReadingItem { relay_hint: Some("wss://their.relay".into()), ..item(ItemTarget::Event { id: "cc".repeat(32) }) };
        s.save_item(&note).await.unwrap();
        settle().await;
        let list = latest_list(&s).await;
        assert!(list.tags.iter().any(|t| t == &vec!["e".to_string(), "cc".repeat(32), "wss://their.relay".to_string()]), "{:?}", list.tags);

        // A private entry is kept when another item is added.
        let private = s.encrypt_private_tags(&[vec!["e".into(), "bb".repeat(32)]], false).await.unwrap();
        s.publish(EventTemplate { kind: kind::BOOKMARK_LIST, created_at: now() + 1, tags: list.tags.clone(), content: private }).await.unwrap();
        settle().await;
        let coordinate = format!("30023:{}:essay", "dd".repeat(32));
        let article = item(ItemTarget::Article { coordinate: coordinate.clone() });
        s.save_item(&article).await.unwrap();
        s.save_item(&article).await.unwrap(); // twice: still once
        settle().await;
        let list = latest_list(&s).await;
        assert_eq!(list.tags.iter().filter(|t| t.first().map(String::as_str) == Some("a")).count(), 1, "{:?}", list.tags);
        assert!(has(&list.tags, "e", &"cc".repeat(32)));
        assert!(has(&s.decrypt_private_tags(&list.content, EDIT_DECRYPT_WAIT).await.unwrap(), "e", &"bb".repeat(32)), "private part kept");
        assert_eq!(s.reading_list_local().await.len(), 3);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Someone who reacts a lot: more reactions than one local query returns
    /// (nostrdb caps at 10,000), all newer than their bookmarks. The list and
    /// its archive state must still come through.
    #[tokio::test]
    async fn heavy_reactor_still_has_a_reading_list() {
        let (s, _relay, dir) = setup().await;
        let Some(Signer::Local(keys)) = s.signer.clone() else { panic!() };
        s.save_web_bookmark("https://blog.example/kept", Some("Kept"), None, &[]).await.unwrap();
        s.save_web_bookmark("https://blog.example/done", Some("Done"), None, &[]).await.unwrap();
        settle().await;
        let list = s.reading_list_local().await;
        let done = list.iter().find(|i| i.title.as_deref() == Some("Done")).unwrap().clone();
        s.archive_item(&done).await.unwrap();
        // 10,100 ordinary reactions to other notes, straight into the store.
        let db = s.client.database();
        for n in 0..10_100u32 {
            let ev = EventBuilder::new(Kind::Reaction, "+")
                .tag(Tag::event(EventId::from_hex(&format!("{n:064x}")).unwrap()))
                .custom_created_at(Timestamp::from(now() as u64 + 10 + n as u64))
                .finalize(&keys)
                .unwrap();
            db.save_event(&ev).await.unwrap();
        }
        settle().await;
        let list = s.reading_list_local().await;
        assert_eq!(list.len(), 2, "{list:?}");
        assert!(list.iter().find(|i| i.title.as_deref() == Some("Done")).unwrap().archived);
        assert!(!list.iter().find(|i| i.title.as_deref() == Some("Kept")).unwrap().archived);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn web_bookmarks_delete_restore_archive() {
        let (s, _relay, dir) = setup().await;
        s.save_web_bookmark("https://blog.example/post", Some("Post"), None, &[]).await.unwrap();
        settle().await;
        let mut list = s.reading_list_local().await;
        assert_eq!(list.len(), 1);

        // Archive → archived; unarchive → back.
        s.archive_item(&list[0]).await.unwrap();
        settle().await;
        list = s.reading_list_local().await;
        assert!(list[0].archived);
        s.unarchive_item(&list[0]).await.unwrap();
        settle().await;
        list = s.reading_list_local().await;
        assert!(!list[0].archived, "{list:?}");

        // Delete → gone from the list; check relays; undo → back.
        let removal = s.remove_item(&list[0]).await.unwrap();
        settle().await;
        assert!(s.reading_list_local().await.is_empty());
        let Removal::WebBookmark { bookmark, .. } = &removal else { panic!() };
        let (still, asked) = s.relays_still_holding(&bookmark.event_id).await;
        assert_eq!(asked, 1);
        println!("relay still holds the deleted bookmark: {still} of {asked}");
        tokio::time::sleep(Duration::from_secs(1)).await; // restore must be newer than the deletion
        s.restore(&removal).await.unwrap();
        settle().await;
        assert_eq!(s.reading_list_local().await.len(), 1, "undo restores it");
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A `boris://a/<naddr>` target: kind 30023 only. Returns the article target
/// and the naddr's first relay hint.
pub fn resolve_naddr(naddr: &str) -> Option<(ItemTarget, Option<String>)> {
    let c = Nip19Coordinate::from_bech32(naddr).ok()?;
    if c.kind != Kind::LongFormTextNote {
        return None;
    }
    let coordinate = format!("{}:{}:{}", kind::LONG_FORM, c.public_key.to_hex(), c.identifier);
    Some((ItemTarget::Article { coordinate }, c.relays.first().map(|r| r.to_string())))
}
