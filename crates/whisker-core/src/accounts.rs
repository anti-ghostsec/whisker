//! Every account, on every server, logged in at once.
//!
//! Accounts live in vaults. A data directory can hold several vault files,
//! each opened by its own passphrase, so hidden alts can sit in a vault that
//! the main passphrase doesn't open: until it's unlocked, nothing on screen
//! (or in the main vault) says those accounts exist.

use crate::events::ClientEvent;
use crate::profile::{AccountId, AccountKind, AccountRecord, Profile, normalize_tag};
use crate::stores;
use crate::vault::{self, Attachments, Vault, VaultError, random_secret};
use anyhow::{Context, Result, anyhow, bail};
use matrix_sdk::config::SyncSettings;
use crate::timeline::{self, HistoryItem};
use matrix_sdk::ruma::api::client::filter::{FilterDefinition, LazyLoadOptions};
use matrix_sdk::ruma::events::room::encrypted::OriginalSyncRoomEncryptedEvent;
use matrix_sdk::ruma::events::room::message::OriginalSyncRoomMessageEvent;
use matrix_sdk::ruma::events::room::redaction::OriginalSyncRoomRedactionEvent;
use matrix_sdk::ruma::{MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedMxcUri, OwnedRoomId, OwnedUserId, UInt, UserId};
use matrix_sdk::{Client, LoopCtrl, Room};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{RwLock, broadcast};
use tokio::task::JoinHandle;

/// Which vault file an account came from (its file stem).
pub type VaultId = String;

struct OpenVault {
    vault: Vault,
    profile: Profile,
    /// Packed stores of this vault's accounts (see [`stores`]), keyed
    /// `store/<account id>`.
    attachments: Attachments,
    /// Goes up with every change to `profile` or `attachments`.
    version: u64,
    /// The version in the file (see [`AccountManager::save_vault`]).
    written: Arc<std::sync::Mutex<u64>>,
    /// When it was opened, counting up: the account list shows each
    /// vault's accounts together, the main vault's (opened first) on top.
    opened: u64,
}

fn next_opened() -> u64 {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn store_key(id: AccountId) -> String {
    format!("store/{id}")
}

/// An account's media cache, when it's kept in the vault.
fn media_key(id: AccountId) -> String {
    format!("media/{id}")
}

/// How often running stores are packed into their vault.
const SNAPSHOT_EVERY: std::time::Duration = std::time::Duration::from_secs(10 * 60);
/// How often the encryption-key database is checked for changes. New keys
/// (a message sent with a new room key, keys received) reach the vault this
/// soon, instead of waiting for [`SNAPSHOT_EVERY`]: the running store is in
/// RAM, so keys not yet in the vault are lost if the computer shuts down.
const KEYS_CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(15);
/// Shortest time between two saves for new keys: each save rewrites the
/// whole vault (tens of megabytes), and in busy encrypted rooms the key
/// database changes nearly all the time. Locking, logging out and shutting
/// down still save straight away.
const KEYS_SAVE_GAP: std::time::Duration = std::time::Duration::from_secs(120);

struct LiveAccount {
    record: AccountRecord,
    /// Display name and avatar from the server profile (not stored in the vault).
    profile_name: Option<String>,
    avatar: Option<OwnedMxcUri>,
    vault: VaultId,
    client: Client,
    sync: Option<JoinHandle<()>>,
}

impl Drop for LiveAccount {
    fn drop(&mut self) {
        if let Some(h) = self.sync.take() {
            h.abort();
        }
    }
}

/// A snapshot of one account for the UI.
#[derive(Debug, Clone)]
pub struct AccountSummary {
    pub id: AccountId,
    pub vault: VaultId,
    pub kind: AccountKind,
    pub user_id: String,
    pub homeserver: String,
    pub display_name: String,
    pub avatar: Option<OwnedMxcUri>,
    /// Display name on the server (what others see), if set.
    pub profile_name: Option<String>,
    pub tags: BTreeSet<String>,
    pub position: u32,
}

#[derive(Default)]
struct Inner {
    vaults: HashMap<VaultId, OpenVault>,
    live: HashMap<AccountId, LiveAccount>,
}

/// Newest message per room, for room-list previews and ordering.
type Latest = HashMap<(AccountId, OwnedRoomId), HistoryItem>;

#[derive(Clone)]
pub struct AccountManager {
    data_dir: PathBuf,
    inner: Arc<RwLock<Inner>>,
    latest: Arc<std::sync::Mutex<Latest>>,
    events: broadcast::Sender<ClientEvent>,
    /// Device name shown to servers and other users. Deliberately generic.
    device_name: Arc<str>,
    /// RAM-backed folder the running stores live in (see [`stores`]).
    runtime: PathBuf,
    /// Each account's folder there: a random name for this run, not the
    /// account's id, so a folder left on disk (Windows, after a crash)
    /// can't be matched to an account record.
    run_names: Arc<std::sync::Mutex<HashMap<AccountId, String>>>,
    /// Held while this Whisker runs: says the folder is in use (see
    /// [`stores::claim`]). None when another Whisker already has it.
    _runtime_lock: Option<Arc<std::fs::File>>,
    /// Whether the periodic store snapshot task is running.
    snapshotter: Arc<std::sync::atomic::AtomicBool>,
    /// Who gets the keys to read messages sent from here: see
    /// [`AccountManager::set_key_sharing`].
    key_sharing: Arc<std::sync::atomic::AtomicU8>,
    /// The last proxy [`AccountManager::any_proxy`] found, kept once the
    /// vaults lock so Whisker's own fetches don't go out directly then.
    last_proxy: Arc<std::sync::Mutex<Option<String>>>,
    /// Most bytes each account's media cache may hold; see
    /// [`AccountManager::set_media_cache_limit`].
    media_cache: Arc<std::sync::atomic::AtomicU64>,
    /// Keep the media cache in the vault (packed in on lock, back at
    /// unlock) instead of only in memory.
    media_in_vault: Arc<std::sync::atomic::AtomicBool>,
    /// Read receipts go to everyone (off: private, unless each other member is in `read_receipts_to`).
    reads_to_everyone: Arc<std::sync::atomic::AtomicBool>,
    /// anoncat's signed address list (see [`crate::addresses`]).
    addresses: Arc<tokio::sync::Mutex<crate::addresses::Store>>,
    /// Whether the daily address list check is running.
    address_checks: Arc<std::sync::atomic::AtomicBool>,
    /// Held while accounts are put in a new order, so two drags in a row
    /// don't each start from the other's half-saved order.
    order_lock: Arc<tokio::sync::Mutex<()>>,
    /// Held while stores are copied into their vault: two copies at once
    /// (the regular save and the one on lock) could each put an older one
    /// in the other's place.
    pack_lock: Arc<tokio::sync::Mutex<()>>,
}

pub struct LoginRequest<'a> {
    pub vault: &'a str,
    /// Create the account instead of signing in to an existing one.
    pub register: bool,
    /// Registration token, for servers that hand them out to new members.
    pub token: Option<&'a str>,
    pub homeserver: &'a str,
    pub username: &'a str,
    pub password: &'a str,
    pub kind: AccountKind,
    pub tags: BTreeSet<String>,
    pub proxy: Option<String>,
    /// Asks the person through a sign-up step the server needs (a captcha,
    /// or one done on the server's own page). `None`: steps like that end
    /// the sign-up with an error saying what the server wants.
    pub ask: Option<&'a SignupAsk>,
}

/// A sign-up step only the person can do. See [`LoginRequest::ask`].
#[derive(Debug, Clone)]
pub enum SignupStep {
    /// The server's own captcha ([`crate::signup::CAPTCHA`]): type what the
    /// picture (PNG or JPEG bytes) says. `retry`: why the last answer failed.
    Captcha { image: Vec<u8>, retry: Option<String> },
    /// The server's terms: agree to these documents (name, link) with
    /// [`SignupAnswer::Done`].
    Terms { documents: Vec<(String, String)> },
    /// A step done on the server's own page (`url`), in a browser: then
    /// say [`SignupAnswer::Done`]. `stage` says what it is.
    Fallback { stage: String, url: String, retry: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignupAnswer {
    /// The captcha's answer.
    Text(String),
    /// Another captcha picture, please.
    NewPicture,
    /// The step on the server's page is done.
    Done,
    Cancel,
}

pub type SignupAsk = dyn Fn(SignupStep) -> futures_util::future::BoxFuture<'static, SignupAnswer> + Send + Sync;

impl AccountManager {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        let (events, _) = broadcast::channel(1024);
        let data_dir: PathBuf = data_dir.into();
        crate::stores::set_scratch_root(&data_dir);
        std::thread::spawn(crate::stores::wipe_old_temp_files);
        // Key files older versions moved through this folder, left by a
        // crash (passphrase-locked, but their names show twins are used).
        if let Ok(dir) = std::fs::read_dir(&data_dir) {
            for e in dir.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if (name.starts_with("twin-keys-") && name.ends_with(".tmp")) || (name.starts_with("keys-") && name.ends_with(".txt")) {
                    crate::stores::shred_file(&e.path());
                }
            }
        }
        // Owner-only, including folders and files made by older versions.
        for d in [data_dir.clone(), data_dir.join("vaults"), data_dir.join("stores")] {
            if d.is_dir() {
                vault::owner_only(&d, true);
            }
        }
        for sub in ["vaults", "stores"] {
            for e in std::fs::read_dir(data_dir.join(sub)).into_iter().flatten().flatten() {
                vault::owner_only(&e.path(), e.path().is_dir());
            }
        }
        vault::recover(&data_dir.join("vaults"));
        let runtime = stores::runtime_root(&data_dir);
        // Nothing of an earlier run's accounts stays readable in it.
        let runtime_lock = stores::claim(&runtime).map(Arc::new);
        Self {
            runtime,
            run_names: Default::default(),
            _runtime_lock: runtime_lock,
            snapshotter: Arc::default(),
            key_sharing: Arc::new(std::sync::atomic::AtomicU8::new(1)),
            last_proxy: Arc::default(),
            media_cache: Arc::new(std::sync::atomic::AtomicU64::new(DEFAULT_MEDIA_CACHE)),
            media_in_vault: Arc::default(),
            reads_to_everyone: Arc::default(),
            addresses: Arc::default(),
            address_checks: Arc::default(),
            order_lock: Arc::default(),
            pack_lock: Arc::default(),
            data_dir,
            inner: Arc::default(),
            latest: Arc::default(),
            events,
            device_name: crate::devices::SESSION_NAME.into(),
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Which devices messages sent from here are readable on, for accounts
    /// signed in from now on: 0 every device (including ones nobody signed
    /// for, which a server can add), 1 devices their owner has signed (the
    /// default), 2 only devices you have verified.
    pub fn set_key_sharing(&self, mode: u8) {
        self.key_sharing.store(mode.min(2), std::sync::atomic::Ordering::Relaxed);
    }

    /// A proxy one of the accounts in the unlocked vaults uses, if any
    /// does (whether or not that account is connected just now): what isn't
    /// any one account's (looking for updates) goes through it, so someone
    /// who only ever connects through a proxy still does. Once one has been
    /// seen it stays, after the vaults lock too, until Whisker quits.
    pub async fn any_proxy(&self) -> Option<String> {
        let now = self.inner.read().await.vaults.values().flat_map(|v| v.profile.accounts.iter()).find_map(|r| r.proxy.clone());
        let mut last = self.last_proxy.lock().unwrap();
        if now.is_some() {
            last.clone_from(&now);
        }
        last.clone()
    }

    /// The most each account's media cache (pictures and videos already
    /// downloaded, kept with the running stores: in memory, gone on lock)
    /// may hold. The oldest go first when it's full. Accounts opened from
    /// now on get it; [`Self::apply_media_cache_limit`] gives it to open ones.
    pub fn set_media_cache_limit(&self, bytes: u64) {
        self.media_cache.store(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether public read receipts go to everyone ("Let others see what
    /// I've read"), not only to people they're turned on for.
    pub fn set_reads_to_everyone(&self, on: bool) {
        self.reads_to_everyone.store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether the media cache is kept in the vault: packed into it when the
    /// vault locks, and back in place at the next unlock, so pictures show
    /// at once. Off (the default), it lives in memory only and is gone on
    /// lock. Turned off, the copy in the vault goes at its next save.
    pub fn set_media_in_vault(&self, on: bool) {
        self.media_in_vault.store(on, std::sync::atomic::Ordering::Relaxed);
    }

    fn keeps_media(&self) -> bool {
        self.media_in_vault.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Gives the open accounts the limit last set.
    pub async fn apply_media_cache_limit(&self) {
        let bytes = self.media_cache.load(std::sync::atomic::Ordering::Relaxed);
        for c in self.live_clients().await {
            apply_media_cache(&c, bytes).await;
        }
    }

    /// How many bytes the open accounts' media caches use now.
    pub async fn media_cache_used(&self) -> u64 {
        let mut total = 0u64;
        for c in self.live_clients().await {
            if let Ok(store) = c.media_store().lock().await
                && let Ok(Some(n)) = store.get_size().await
            {
                total += n as u64;
            }
        }
        total
    }

    /// Empties the open accounts' media caches.
    pub async fn clear_media_cache(&self) {
        let limit = self.media_cache.load(std::sync::atomic::Ordering::Relaxed);
        for c in self.live_clients().await {
            // A limit of nothing drops everything; then the real one again.
            apply_media_cache(&c, 0).await;
            if let Ok(store) = c.media_store().lock().await {
                // Gives the freed space back (the file shrinks).
                let _ = store.optimize().await;
            }
            apply_media_cache(&c, limit).await;
        }
    }

    async fn live_clients(&self) -> Vec<Client> {
        self.inner.read().await.live.values().map(|a| a.client.clone()).collect()
    }

    /// For code that reports progress into the shared event stream.
    pub fn event_sender(&self) -> broadcast::Sender<ClientEvent> {
        self.events.clone()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ClientEvent> {
        self.events.subscribe()
    }

    fn vaults_dir(&self) -> PathBuf {
        self.data_dir.join("vaults")
    }

    /// The running store of an account (RAM-backed, see [`stores`]).
    fn store_dir(&self, id: AccountId) -> PathBuf {
        self.run_dir(id).join("store")
    }

    fn cache_dir(&self, id: AccountId) -> PathBuf {
        self.run_dir(id).join("cache")
    }

    fn run_dir(&self, id: AccountId) -> PathBuf {
        let name = self
            .run_names
            .lock()
            .unwrap()
            .entry(id)
            .or_insert_with(|| {
                let name = random_secret()[..16].to_owned();
                stores::in_use(&name);
                name
            })
            .clone();
        self.runtime.join(name)
    }

    /// Where versions before stores moved into vaults kept them.
    fn legacy_store_dir(&self, id: AccountId) -> PathBuf {
        self.data_dir.join("stores").join(id.to_string())
    }

    /// Readies `record`'s running store: one already there stays (another
    /// Whisker is running it), else the vault's snapshot, else an old on-disk
    /// store, which is copied. Returns true when it copied an old store.
    fn prepare_store(&self, record: &AccountRecord, packed: Option<&[u8]>, media: Option<&[u8]>) -> Result<bool> {
        let store = self.store_dir(record.id);
        if stores::has_store(&store) {
            return Ok(false);
        }
        stores::make_private_dir(&self.runtime)?;
        stores::make_private_dir(&self.run_dir(record.id))?;
        if let Some(packed) = packed {
            stores::unpack(packed, &store)?;
            if let Some(media) = media.filter(|_| self.keeps_media())
                && let Err(e) = stores::unpack_media(media, &self.cache_dir(record.id))
            {
                tracing::warn!("couldn't restore the media cache: {e:#}");
            }
            return Ok(false);
        }
        let legacy = self.legacy_store_dir(record.id);
        if stores::has_store(&legacy) {
            stores::copy_legacy(&legacy, &store)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Packs the running stores of `vault`'s accounts into it and saves it
    /// if anything changed. Old on-disk stores of those accounts are then
    /// deleted, now that the vault holds them.
    pub async fn persist(&self, vault: &str) -> Result<()> {
        self.persist_with(vault, false).await
    }

    /// [`Self::persist`]; with `media`, also packs the media caches in (when
    /// they're kept in the vault). That's a big copy, so it's done on lock
    /// only: other saves keep the copy from the last lock.
    ///
    /// An error also when only some stores couldn't be copied (the others
    /// are saved): [`Self::lock`] then keeps the running ones.
    async fn persist_with(&self, vault: &str, media: bool) -> Result<()> {
        let _one = self.pack_lock.lock().await;
        let ids: Vec<AccountId> = {
            let inner = self.inner.read().await;
            let Some(ov) = inner.vaults.get(vault) else { return Ok(()) };
            ov.profile.accounts.iter().map(|a| a.id).collect()
        };
        let keeps_media = self.keeps_media();
        let dirs: Vec<(AccountId, PathBuf, PathBuf)> = ids.iter().map(|id| (*id, self.store_dir(*id), self.cache_dir(*id))).collect();
        // How long saving takes and how much it writes (RUST_LOG=debug), to
        // judge whether copying whole stores needs replacing.
        let started = std::time::Instant::now();
        let (packed, medias, missed) = tokio::task::spawn_blocking(move || {
            let mut missed = None;
            let mut packed = Vec::new();
            let mut medias = Vec::new();
            for (id, d, cache) in dirs.into_iter().filter(|(_, d, _)| stores::has_store(d)) {
                match stores::snapshot(&d) {
                    Ok(p) => packed.push((id, p)),
                    Err(e) => {
                        tracing::warn!("couldn't snapshot store of {id}: {e:#}");
                        missed = Some(e);
                    }
                }
                if media && keeps_media {
                    match stores::snapshot_media(&cache) {
                        Ok(Some(m)) => medias.push((id, m)),
                        Ok(None) => {}
                        Err(e) => tracing::warn!("couldn't snapshot the media cache of {id}: {e:#}"),
                    }
                }
            }
            (packed, medias, missed)
        })
        .await?;
        let copied = started.elapsed();
        let bytes: usize = packed.iter().map(|(_, p)| p.len()).sum::<usize>() + medias.iter().map(|(_, m)| m.len()).sum::<usize>();
        let changed_any = {
            let mut inner = self.inner.write().await;
            let Some(ov) = inner.vaults.get_mut(vault) else { return Ok(()) };
            let mut changed = false;
            for (id, p) in packed {
                if ov.attachments.get(&store_key(id)) != Some(&p) {
                    ov.attachments.insert(store_key(id), p);
                    changed = true;
                }
            }
            for (id, m) in medias {
                if ov.attachments.get(&media_key(id)) != Some(&m) {
                    ov.attachments.insert(media_key(id), m);
                    changed = true;
                }
            }
            // Media copies stay only while the setting is on.
            let keep: BTreeSet<String> = ov
                .profile
                .accounts
                .iter()
                .flat_map(|a| [Some(store_key(a.id)), keeps_media.then(|| media_key(a.id))])
                .flatten()
                .collect();
            let before = ov.attachments.len();
            ov.attachments.retain(|k, _| keep.contains(k));
            changed |= ov.attachments.len() != before;
            if changed {
                ov.version += 1;
            }
            changed
        };
        self.save_vault(vault).await?;
        tracing::debug!(
            "vault saved: {} accounts, {} KiB of stores copied in {copied:?}, {} in all {:?}",
            ids.len(),
            bytes / 1024,
            if changed_any { "changed" } else { "unchanged" },
            started.elapsed()
        );
        if let Some(e) = missed {
            return Err(e.context("couldn't copy an account's store"));
        }
        for id in ids {
            let legacy = self.legacy_store_dir(id);
            if legacy.exists() && self.inner.read().await.vaults.get(vault).is_some_and(|ov| ov.attachments.contains_key(&store_key(id))) {
                let _ = tokio::fs::remove_dir_all(&legacy).await;
            }
        }
        // Drop the old folder once nothing is left in it.
        let _ = std::fs::remove_dir(self.data_dir.join("stores"));
        Ok(())
    }

    /// How the encryption-key databases of `vault`'s accounts look on disk
    /// (time changed and size, with their write-ahead logs), to notice changes
    /// without reading them.
    async fn keys_state(&self, vault: &str) -> Vec<Option<(std::time::SystemTime, u64)>> {
        let ids: Vec<AccountId> = {
            let inner = self.inner.read().await;
            inner
                .vaults
                .get(vault)
                .map(|ov| ov.profile.accounts.iter().map(|a| a.id).collect())
                .unwrap_or_default()
        };
        let mut out = Vec::new();
        for id in ids {
            for name in [stores::KEYS_DB, &format!("{}-wal", stores::KEYS_DB)] {
                let meta = std::fs::metadata(self.store_dir(id).join(name)).ok();
                out.push(meta.and_then(|m| Some((m.modified().ok()?, m.len()))));
            }
        }
        out
    }

    /// Starts the periodic store snapshot task (once).
    fn ensure_snapshotter(&self) {
        if self.snapshotter.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let mgr = self.clone();
        tokio::spawn(async move {
            // Per vault: when it was last saved, and how its key databases looked.
            let mut seen: HashMap<
                VaultId,
                (
                    std::time::Instant,
                    Vec<Option<(std::time::SystemTime, u64)>>,
                ),
            > = HashMap::new();
            loop {
                tokio::time::sleep(KEYS_CHECK_EVERY).await;
                for v in mgr.open_vaults().await {
                    let now = mgr.keys_state(&v).await;
                    let due = match seen.get(&v) {
                        Some((at, before)) => (*before != now && at.elapsed() >= KEYS_SAVE_GAP) || at.elapsed() >= SNAPSHOT_EVERY,
                        None => true,
                    };
                    if !due {
                        continue;
                    }
                    match mgr.persist(&v).await {
                        Ok(()) => {
                            seen.insert(v, (std::time::Instant::now(), now));
                        }
                        Err(e) => {
                            tracing::warn!("couldn't save stores: {e:#}");
                            // Again after the usual gap, not at every check.
                            seen.insert(v, (std::time::Instant::now(), Vec::new()));
                        }
                    }
                }
                let open = mgr.open_vaults().await;
                seen.retain(|v, _| open.contains(v));
            }
        });
    }

    /// Adds `n` decoy vault files (see [`vault::write_decoy`]).
    fn add_decoys(dir: &Path, n: u8) -> Result<(), VaultError> {
        for _ in 0..n {
            vault::write_decoy(&dir.join(format!("{}.vault", &random_secret()[..16])))?;
        }
        Ok(())
    }

    /// Keeps the decoy count unpredictable: tops a folder up to at least a
    /// few files (first run, or an install from before decoys), and now and
    /// then adds one more, so files don't only appear when a vault is made.
    ///
    /// Files are made in bursts, and a burst made while unlocking looks like
    /// one made with a new vault: both are 1 to 3 files (more on the first
    /// run), and a new vault sits at a random place in its burst. So when
    /// files were created (which [`vault::blend`] can't change) doesn't show
    /// which one is a vault, or that a second vault was made.
    fn decoys_needed(dir: &Path, created_vault: bool) -> u8 {
        let count = std::fs::read_dir(dir).map(|d| d.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "vault")).count()).unwrap_or(0);
        let r = random_byte();
        if count < 4 {
            (4 + r % 5).saturating_sub(count as u8 + u8::from(created_vault))
        } else if created_vault || (r.is_multiple_of(10) && count < 32) {
            // A new vault adds 0-2 decoys (a burst of 1-3 files); an unlock
            // now and then adds 1-3 decoys alone.
            let n = (r / 10) % 3;
            if created_vault { n } else { n + 1 }
        } else {
            0
        }
    }

    fn stir_decoys(dir: &Path, created_vault: bool) -> Result<(), VaultError> {
        Self::add_decoys(dir, Self::decoys_needed(dir, created_vault))
    }

    /// True if no vault exists yet (first run).
    pub fn is_empty(&self) -> bool {
        std::fs::read_dir(self.vaults_dir())
            .map(|mut d| d.next().is_none())
            .unwrap_or(true)
    }

    /// Creates a new vault under `passphrase` and keeps it open.
    pub async fn create_vault(&self, passphrase: &str) -> Result<VaultId> {
        if passphrase.chars().count() < 8 {
            bail!("use a passphrase of at least 8 characters");
        }
        let id = random_secret()[..16].to_string();
        let path = self.vaults_dir().join(format!("{id}.vault"));
        let pass = passphrase.to_owned();
        let profile = Profile::default();
        let vault = tokio::task::spawn_blocking(move || -> Result<Vault, VaultError> {
            let dir = path.parent().unwrap().to_owned();
            std::fs::create_dir_all(&dir)?;
            // The vault goes in at a random place among its decoys.
            let decoys = Self::decoys_needed(&dir, true);
            let before = random_byte() % (decoys + 1);
            // The key first (the slow part), so no pause in the burst
            // gives away which file came after it.
            let v = Vault::create(&path, &pass)?;
            Self::add_decoys(&dir, before)?;
            v.save(&Profile::default())?;
            Self::add_decoys(&dir, decoys - before)?;
            Ok(v)
        })
        .await??;
        self.inner.write().await.vaults.insert(id.clone(), OpenVault { vault, profile, attachments: Attachments::new(), version: 0, written: Default::default(), opened: next_opened() });
        self.ensure_snapshotter();
        Ok(id)
    }

    /// Whether `passphrase` opens any vault file other than `except`: the
    /// open ones included (the main vault is always open when a hidden one
    /// is made). One passphrase opening two vaults would open both at once,
    /// so handing it over would give away the hidden one. Nothing is opened.
    pub async fn passphrase_in_use(&self, passphrase: &str, except: Option<&str>) -> Result<bool> {
        let mut files = Vec::new();
        if let Ok(dir) = std::fs::read_dir(self.vaults_dir()) {
            for e in dir.flatten() {
                let p = e.path();
                let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                if p.extension().is_some_and(|x| x == "vault") && Some(stem.as_str()) != except {
                    files.push(p);
                }
            }
        }
        let pass = passphrase.to_owned();
        Ok(tokio::task::spawn_blocking(move || {
            let threads = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(1, 4);
            let chunk = files.len().div_ceil(threads).max(1);
            std::thread::scope(|s| {
                let handles: Vec<_> = files
                    .chunks(chunk)
                    .map(|part| {
                        let pass = &pass;
                        s.spawn(move || part.iter().any(|p| Vault::open::<Profile>(p, pass).is_ok()))
                    })
                    .collect();
                handles.into_iter().any(|h| h.join().unwrap_or(false))
            })
        })
        .await?)
    }

    /// Tries `passphrase` against every vault that isn't open yet, restores
    /// the accounts of each one it opens, and starts syncing them.
    /// Returns the ids of the vaults it opened (empty means a wrong passphrase).
    pub async fn unlock(&self, passphrase: &str) -> Result<Vec<VaultId>> {
        let already: BTreeSet<VaultId> = self.inner.read().await.vaults.keys().cloned().collect();
        let mut files = Vec::new();
        if let Ok(dir) = std::fs::read_dir(self.vaults_dir()) {
            for e in dir.flatten() {
                let p = e.path();
                if p.extension().is_some_and(|x| x == "vault") {
                    let stem = p.file_stem().unwrap().to_string_lossy().into_owned();
                    if !already.contains(&stem) {
                        files.push((stem, p));
                    }
                }
            }
        }

        let pass = passphrase.to_owned();
        let dir = self.vaults_dir();
        let opened = tokio::task::spawn_blocking(move || {
            // Every file is tried (decoys included), a few at once: 64 MiB each.
            let threads = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(1, 4);
            let chunk = files.len().div_ceil(threads).max(1);
            let opened: Vec<_> = std::thread::scope(|s| {
                let handles: Vec<_> = files
                    .chunks(chunk)
                    .map(|part| {
                        let pass = &pass;
                        s.spawn(move || {
                            part.iter()
                                .filter_map(|(id, p)| match Vault::open_with::<Profile>(p, pass) {
                                    Ok((v, prof, att)) => Some((id.clone(), p.clone(), v, prof, att)),
                                    Err(VaultError::Decrypt) => None,
                                    Err(e) => {
                                        tracing::warn!("skipping vault {id}: {e}");
                                        None
                                    }
                                })
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
            });
            // Bring vaults from older versions to the common size steps.
            for (_, p, v, prof, att) in &opened {
                if std::fs::metadata(p).is_ok_and(|m| !vault::is_stepped(m.len()))
                    && let Err(e) = v.save_with(prof, att)
                {
                    tracing::warn!("couldn't re-pad vault: {e}");
                }
            }
            if !opened.is_empty()
                && let Err(e) = Self::stir_decoys(&dir, false)
            {
                tracing::warn!("couldn't add decoy: {e}");
            }
            opened.into_iter().map(|(id, _, v, prof, att)| (id, v, prof, att)).collect::<Vec<_>>()
        })
        .await?;

        let mut ids = Vec::new();
        for (id, vault, profile, attachments) in opened {
            let records = profile.accounts.clone();
            let mut migrated = false;
            let mut unready = HashMap::new();
            for rec in &records {
                match self.prepare_store(rec, attachments.get(&store_key(rec.id)).map(Vec::as_slice), attachments.get(&media_key(rec.id)).map(Vec::as_slice)) {
                    Ok(m) => migrated |= m,
                    Err(e) => {
                        tracing::warn!("couldn't prepare store of {}: {e:#}", rec.user_id);
                        unready.insert(rec.id, format!("couldn't put its saved data back: {e:#}"));
                    }
                }
            }
            if let Some(kept) = profile.extras.get(crate::addresses::VAULT_KEY) {
                self.addresses.lock().await.adopt(kept);
            }
            self.inner.write().await.vaults.insert(id.clone(), OpenVault { vault, profile, attachments, version: 0, written: Default::default(), opened: next_opened() });
            // All at once: one slow account shouldn't hold up the rest. Each
            // waits a moment first, at random, so the servers don't see a
            // vault's accounts connect in the same instant: up to 3 s, or up
            // to 15 behind a proxy (Tor), where it's about not being linked.
            let many = records.len() > 1;
            futures_util::future::join_all(records.into_iter().map(|rec| {
                let id = &id;
                let unready = unready.remove(&rec.id);
                async move {
                    // Not started without its store: it would run on a new,
                    // empty one, which then replaces the copy in the vault
                    // and with it the account's keys.
                    if let Some(message) = unready {
                        let _ = self.events.send(ClientEvent::AccountError { account: rec.id, message });
                        return;
                    }
                    if many {
                        tokio::time::sleep(jitter(if rec.proxy.is_some() { 15_000 } else { 3_000 })).await;
                    }
                    if let Err(e) = self.restore(id, rec.clone()).await {
                        tracing::warn!("couldn't restore {}: {e:#}", rec.user_id);
                        let _ = self.events.send(ClientEvent::AccountError {
                            account: rec.id,
                            message: format!("{e:#}"),
                        });
                    }
                }
            }))
            .await;
            // Places saved by older versions were numbered across vaults:
            // close the gaps in this one's.
            let mine: Vec<(AccountId, u32)> = self.accounts().await.into_iter().filter(|a| a.vault == id).map(|a| (a.id, a.position)).collect();
            if mine.iter().enumerate().any(|(i, (_, p))| *p != i as u32) {
                let order: Vec<AccountId> = mine.iter().map(|(a, _)| *a).collect();
                let _ = self.renumber(&order).await;
            }
            // Stores copied from the old per-account folders: move them into
            // the vault now, so those folders can go.
            if migrated && let Err(e) = self.persist(&id).await {
                tracing::warn!("couldn't move stores into the vault: {e:#}");
            }
            ids.push(id);
        }
        self.ensure_snapshotter();
        Ok(ids)
    }

    /// Accounts of open vaults that aren't running because they couldn't be
    /// started (or not yet): vault, account and user id.
    pub async fn not_loaded(&self) -> Vec<(VaultId, AccountId, String)> {
        let inner = self.inner.read().await;
        let mut out = Vec::new();
        for (v, ov) in &inner.vaults {
            for r in ov.profile.accounts.iter().filter(|r| !inner.live.contains_key(&r.id)) {
                out.push((v.clone(), r.id, r.user_id.clone()));
            }
        }
        out
    }

    /// Tries again to start an account [`Self::unlock`] couldn't.
    pub async fn load_again(&self, id: AccountId) -> Result<()> {
        let (vault, record, packed, media) = {
            let inner = self.inner.read().await;
            if inner.live.contains_key(&id) {
                return Ok(());
            }
            let (v, ov, r) = inner
                .vaults
                .iter()
                .find_map(|(v, ov)| ov.profile.accounts.iter().find(|r| r.id == id).map(|r| (v, ov, r)))
                .ok_or_else(|| anyhow!("the account's vault is locked"))?;
            (v.clone(), r.clone(), ov.attachments.get(&store_key(id)).cloned(), ov.attachments.get(&media_key(id)).cloned())
        };
        self.prepare_store(&record, packed.as_deref(), media.as_deref()).context("couldn't put its saved data back")?;
        self.restore(&vault, record).await
    }

    /// Stops every account in `vault` and forgets its key. Its accounts
    /// vanish from the UI until the vault is unlocked again.
    pub async fn lock_vault(&self, vault: &str) {
        self.lock(Some(vault)).await;
    }

    pub async fn lock_all(&self) {
        self.lock(None).await;
    }

    /// Stops the vault's accounts (all vaults for `None`), packs their
    /// stores into their vaults, wipes the running copies, and forgets their
    /// post-quantum keys and newest messages (and, when no vault is left
    /// open, everything else remembered about rooms and people).
    async fn lock(&self, only: Option<&str>) {
        let vaults: Vec<VaultId> = self.open_vaults().await.into_iter().filter(|v| only.is_none_or(|o| o == v)).collect();
        // Stop the clients first, so the snapshot catches their last writes.
        let stopped: Vec<LiveAccount> = {
            let mut inner = self.inner.write().await;
            let ids: Vec<AccountId> = inner.live.iter().filter(|(_, a)| vaults.contains(&a.vault)).map(|(id, _)| *id).collect();
            ids.iter().filter_map(|id| inner.live.remove(id)).collect()
        };
        // Their post-quantum keys and rooms' newest messages go with them.
        {
            let mut latest = self.latest.lock().unwrap();
            for a in &stopped {
                crate::secure::forget(&a.client);
            }
            let gone: std::collections::HashSet<AccountId> = stopped.iter().map(|a| a.record.id).collect();
            latest.retain(|(id, _), _| !gone.contains(id));
        }
        drop(stopped);
        // A vault whose save fails (a full disk, say) keeps its accounts'
        // running stores: wiped, the next unlock would go back to the copy
        // saved before, and an encryption account set back in time is
        // broken for good (one-time keys the server already has under the
        // same names, sessions others use that it no longer has: every
        // key sent to it after that is lost). Kept, the next unlock in this
        // run carries on from them.
        let mut unsaved = std::collections::HashSet::new();
        for v in &vaults {
            let mut saved = false;
            for attempt in 0..3 {
                match self.persist_with(v, attempt == 0).await {
                    Ok(()) => {
                        saved = true;
                        break;
                    }
                    Err(e) => {
                        tracing::warn!("couldn't save stores of vault (try {}): {e:#}", attempt + 1);
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    }
                }
            }
            if !saved {
                tracing::error!("a vault's stores couldn't be saved; they're kept running here so nothing is lost when it's unlocked again");
                unsaved.insert(v.clone());
            }
        }
        let ids: Vec<AccountId> = {
            let mut inner = self.inner.write().await;
            let ids = vaults.iter().filter(|v| !unsaved.contains(*v)).filter_map(|v| inner.vaults.get(v)).flat_map(|ov| ov.profile.accounts.iter().map(|a| a.id)).collect();
            for v in &vaults {
                inner.vaults.remove(v);
            }
            if inner.vaults.is_empty() {
                // Nothing open: nothing about any vault's rooms stays in memory.
                crate::forget_run_state();
                self.latest.lock().unwrap().clear();
            }
            ids
        };
        for id in ids {
            let dir = self.run_dir(id);
            if let Some(name) = self.run_names.lock().unwrap().remove(&id) {
            stores::let_go(&name);
        }
            let _ = tokio::task::spawn_blocking(move || stores::shred_dir(&dir)).await;
        }
        let _ = self.events.send(ClientEvent::AccountsChanged);
    }

    /// Moves a signed-in account from its vault into another open one
    /// (a hidden vault, say), session, keys and all: it keeps running, and
    /// from now on appears only when that vault is unlocked. Its old vault
    /// keeps nothing of it. Not AI accounts (their agent lives in the
    /// vault's list of agents).
    pub async fn move_to_vault(&self, id: AccountId, to: &str) -> Result<()> {
        let from = {
            let mut inner = self.inner.write().await;
            let live = inner.live.get(&id).ok_or_else(|| anyhow!("that account isn't signed in"))?;
            if live.record.kind == AccountKind::Agent {
                bail!("AI accounts can't be moved to another vault yet");
            }
            let from = live.vault.clone();
            if from == to {
                return Ok(());
            }
            if !inner.vaults.contains_key(to) {
                bail!("that vault is locked");
            }
            let src = inner.vaults.get_mut(&from).ok_or_else(|| anyhow!("the account's vault is locked"))?;
            let Some(at) = src.profile.accounts.iter().position(|r| r.id == id) else { bail!("the account isn't in its vault") };
            let record = src.profile.accounts.remove(at);
            let packed: Vec<(String, Vec<u8>)> = [store_key(id), media_key(id)].into_iter().filter_map(|k| src.attachments.remove(&k).map(|v| (k, v))).collect();
            // Things kept about this account alone (its card picture…).
            let mine = id.to_string();
            let extras: Vec<(String, serde_json::Value)> = src.profile.extras.keys().filter(|k| k.ends_with(&mine)).cloned().collect::<Vec<_>>().into_iter().filter_map(|k| src.profile.extras.remove(&k).map(|v| (k, v))).collect();
            src.version += 1;
            let dst = inner.vaults.get_mut(to).expect("checked above");
            let mut record = record;
            record.position = dst.profile.accounts.iter().map(|r| r.position + 1).max().unwrap_or(0);
            dst.profile.accounts.push(record.clone());
            dst.attachments.extend(packed);
            dst.profile.extras.extend(extras);
            dst.version += 1;
            if let Some(l) = inner.live.get_mut(&id) {
                l.vault = to.to_owned();
                l.record = record;
            }
            from
        };
        // Into the new vault first: a crash in between leaves it in both,
        // never in neither.
        self.save_vault(to).await?;
        self.save_vault(&from).await?;
        let _ = self.events.send(ClientEvent::AccountsChanged);
        Ok(())
    }

    /// The vault file `passphrase` opens, open or locked (`None` if none
    /// does). Nothing is opened.
    pub async fn vault_for_passphrase(&self, passphrase: &str) -> Result<Option<VaultId>> {
        let mut files = Vec::new();
        if let Ok(dir) = std::fs::read_dir(self.vaults_dir()) {
            for e in dir.flatten() {
                let p = e.path();
                if p.extension().is_some_and(|x| x == "vault") {
                    files.push(p);
                }
            }
        }
        let pass = passphrase.to_owned();
        Ok(tokio::task::spawn_blocking(move || {
            let threads = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(1, 4);
            let chunk = files.len().div_ceil(threads).max(1);
            std::thread::scope(|s| {
                let handles: Vec<_> = files
                    .chunks(chunk)
                    .map(|part| {
                        let pass = &pass;
                        s.spawn(move || part.iter().find(|p| Vault::open::<Profile>(p, pass).is_ok()).cloned())
                    })
                    .collect();
                handles.into_iter().find_map(|h| h.join().ok().flatten())
            })
            .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        })
        .await?)
    }

    /// Deletes an open vault for good: its accounts stop and are signed out
    /// on their servers (in the background), their running stores are
    /// shredded, and the vault file is overwritten into a decoy
    /// ([`vault::destroy`]), so no passphrase opens it again and the folder
    /// looks as it did.
    pub async fn delete_vault(&self, vault: &str) -> Result<()> {
        let (stopped, ov) = {
            let mut inner = self.inner.write().await;
            let ov = inner.vaults.remove(vault).ok_or_else(|| anyhow!("that vault is locked"))?;
            let ids: Vec<AccountId> = inner.live.iter().filter(|(_, a)| a.vault == vault).map(|(id, _)| *id).collect();
            let stopped: Vec<LiveAccount> = ids.iter().filter_map(|id| inner.live.remove(id)).collect();
            (stopped, ov)
        };
        let ids: Vec<AccountId> = ov.profile.accounts.iter().map(|a| a.id).collect();
        let _ = self.events.send(ClientEvent::AccountsChanged);
        // A save already under way finishes first (it holds this), so it
        // can't write the vault back after it's gone.
        let written = ov.written.clone();
        let path = ov.vault.path().to_owned();
        drop(ov);
        tokio::task::spawn_blocking(move || -> Result<(), VaultError> {
            let _wait = written.lock().unwrap_or_else(|e| e.into_inner());
            vault::destroy(&path)
        })
        .await??;
        for id in ids {
            let dir = self.run_dir(id);
            if let Some(name) = self.run_names.lock().unwrap().remove(&id) {
                stores::let_go(&name);
            }
            let _ = tokio::task::spawn_blocking(move || stores::shred_dir(&dir)).await;
        }
        tokio::spawn(async move {
            futures_util::future::join_all(stopped.into_iter().map(|live| async move {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(20), live.client.logout()).await;
            }))
            .await;
        });
        Ok(())
    }

/// Destroys every vault that isn't open (and every decoy, which can't be
    /// told from them): for a hidden vault whose passphrase is forgotten.
    /// The open ones are left as they are; saves to them wait meanwhile.
    /// Accounts in the destroyed vaults can't be signed out (their keys go
    /// with them): their sessions stay listed on their servers, unusable.
    pub async fn wipe_unopened(&self) -> Result<()> {
        let inner = self.inner.write().await;
        if inner.vaults.is_empty() {
            bail!("no vault is open, so every vault would go");
        }
        let keep: std::collections::HashSet<PathBuf> = inner.vaults.values().map(|ov| ov.vault.path().to_owned()).collect();
        let locks: Vec<Arc<std::sync::Mutex<u64>>> = inner.vaults.values().map(|ov| ov.written.clone()).collect();
        let dir = self.vaults_dir();
        tokio::task::spawn_blocking(move || -> Result<usize, VaultError> {
            let _held: Vec<_> = locks.iter().map(|l| l.lock().unwrap_or_else(|e| e.into_inner())).collect();
            vault::wipe_except(&dir, &keep)
        })
        .await??;
        drop(inner);
        Ok(())
    }

    pub async fn open_vaults(&self) -> Vec<VaultId> {
        self.inner.read().await.vaults.keys().cloned().collect()
    }

    /// `homeserver` is the client API's URL, already found (at sign-in by
    /// [`resolve_homeserver`]): the SDK's own discovery is network round
    /// trips on every unlock, and gives up on servers it needn't.
    async fn build_client(&self, id: AccountId, homeserver: &str, store_pass: &str, proxy: Option<&str>) -> Result<Client> {
        // The homeserver sees a common browser, as with Element on the web,
        // not which app this is.
        let mut b = Client::builder().user_agent(crate::BROWSER_AGENT);
        // See `crate::tls`: the system's check doesn't work on Android.
        #[cfg(target_os = "android")]
        {
            b = b.disable_built_in_root_certificates().add_root_certificates(crate::tls::roots());
        }
        b = b.homeserver_url(homeserver);
        // Every request gets longer than the SDK's 30 seconds: in big
        // encrypted rooms, the keys asked for before a message goes out can
        // take that long to come on a slow connection, and were cut off
        // halfway ("error decoding response body").
        b = b.request_config(matrix_sdk::config::RequestConfig::default().timeout(std::time::Duration::from_secs(90)));
        // The SDK's event cache is on by default since 0.20 and would keep
        // every message it sees in one more database: Whisker doesn't use it.
        b = b.with_event_cache(false);
        let mut b = b.sqlite_store_with_cache_path(self.store_dir(id), self.cache_dir(id), Some(store_pass));
        if let Some(p) = proxy {
            // Its own Tor circuit (see `crate::circuit`).
            b = b.proxy(crate::circuit::account(p, store_pass));
        }
        // Older messages' keys are fetched from the account's key backup
        // when a message can't be read (once the recovery key has been
        // entered). The SDK leaves that off unless asked, so a new sign-in
        // could read nothing sent before it, recovery key or not.
        b = b.with_encryption_settings(matrix_sdk::encryption::EncryptionSettings {
            backup_download_strategy: matrix_sdk::encryption::BackupDownloadStrategy::AfterDecryptionFailure,
            ..Default::default()
        });
        use matrix_sdk_base::crypto::CollectStrategy;
        b = b.with_room_key_recipient_strategy(match self.key_sharing.load(std::sync::atomic::Ordering::Relaxed) {
            0 => CollectStrategy::AllDevices,
            2 => CollectStrategy::OnlyTrustedDevices,
            _ => CollectStrategy::IdentityBasedStrategy,
        });
        let client = b.build().await?;
        apply_media_cache(&client, self.media_cache.load(std::sync::atomic::Ordering::Relaxed)).await;
        client
            .set_media_fetcher(std::sync::Arc::new(
                crate::media_fetch::WithFallback::default(),
            ))
            .await;
        Ok(client)
    }

    /// Records that `record`'s server is at `now` (the old address kept in
    /// [`AccountRecord::homeservers_used`]), in `record` and the vault.
    async fn save_move(&self, vault: &str, record: &mut AccountRecord, now: String) -> Result<()> {
        tracing::info!("{} moved from {} to {now}", record.user_id, record.homeserver);
        let old = std::mem::replace(&mut record.homeserver, now);
        crate::moves::remember(&mut record.homeservers_used, &old);
        record.homeservers_used.retain(|u| *u != record.homeserver.trim_end_matches('/'));
        let (id, hs, used) = (record.id, record.homeserver.clone(), record.homeservers_used.clone());
        self.mutate_profile(vault, |p| {
            if let Some(r) = p.accounts.iter_mut().find(|r| r.id == id) {
                r.homeserver = hs;
                r.homeservers_used = used;
            }
        })
        .await
    }

    /// An account whose server can't be reached: if it has moved (and the
    /// new address checks out, see [`crate::moves`]), carries on there with
    /// the same session and keys, no sign-in. Says
    /// [`ClientEvent::Moved`] when it did.
    ///
    /// Boxed: it starts a sync that may call it again.
    pub fn follow_move(&self, account: AccountId) -> futures_util::future::BoxFuture<'_, ()> {
        Box::pin(self.follow_move_inner(account, false))
    }

    /// Like [`Self::follow_move`], for an account that works: moves it to a
    /// faster address its server names, if there is one (anoncat's direct
    /// port, for an account that signed in through its relay).
    pub fn prefer_direct(&self, account: AccountId) -> futures_util::future::BoxFuture<'_, ()> {
        Box::pin(self.follow_move_inner(account, true))
    }

    async fn follow_move_inner(&self, account: AccountId, better_only: bool) {
        let Some((vault, mut record)) = self.inner.read().await.live.get(&account).map(|a| (a.vault.clone(), a.record.clone())) else { return };
        let Some(server) = record.user_id.split_once(':').map(|s| s.1.to_owned()) else { return };
        let named = discover(&record).await;
        let token = record.session.tokens.access_token.clone();
        let list = if better_only {
            let Some(named) = &named else { return };
            let better = crate::moves::better(named, &record.homeserver);
            crate::moves::candidates(Some(&better), &server, &record.homeserver, &record.homeservers_used)
        } else {
            crate::moves::candidates(named.as_deref(), &server, &record.homeserver, &record.homeservers_used)
        };
        let mut found = None;
        for c in list {
            if crate::moves::confirm(&c, &record.user_id, &token, record.circuit().as_deref()).await {
                found = Some(c);
                break;
            }
        }
        // Not where the server says (or it couldn't be asked): where
        // anoncat's signed list says, fetched again if it's been a while.
        if found.is_none() && !better_only && crate::addresses::enabled() {
            self.check_addresses(crate::addresses::AT_MOST).await;
            let listed = {
                let st = self.addresses.lock().await;
                st.current().map(|l| crate::addresses::homeservers(l, &server, &record.homeserver, record.proxy.is_some())).unwrap_or_default()
            };
            for c in listed {
                if crate::moves::confirm(&c, &record.user_id, &token, record.circuit().as_deref()).await {
                    found = Some(c);
                    break;
                }
            }
        }
        let Some(now) = found else { return };
        // Locked, or signed out, while this was checking.
        if !self.inner.read().await.live.contains_key(&account) {
            return;
        }
        if let Err(e) = self.save_move(&vault, &mut record, now).await {
            tracing::warn!("couldn't save {account}'s new server address: {e:#}");
            return;
        }
        // The SDK can't change a client's address, so a new client on the
        // same store and session: the old one's sync stops first, so the
        // two never handle keys at once.
        let client = match self.build_client(account, &record.homeserver, &record.store_passphrase, record.proxy.as_deref()).await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("couldn't move {account} to its new server address: {e:#}");
                return;
            }
        };
        if let Some(sync) = self.inner.write().await.live.get_mut(&account).and_then(|a| a.sync.take()) {
            sync.abort();
        }
        if let Err(e) = client.restore_session(record.session.clone()).await {
            tracing::warn!("couldn't move {account} to its new server address: {e:#}");
            let _ = self.events.send(ClientEvent::AccountError { account, message: format!("couldn't move to the server's new address: {e}") });
            return;
        }
        let profile = self.inner.read().await.live.get(&account).map(|a| (a.profile_name.clone(), a.avatar.clone()));
        if self.go_live(&vault, record, client).await.is_err() {
            return;
        }
        if let Some((name, avatar)) = profile
            && let Some(a) = self.inner.write().await.live.get_mut(&account)
        {
            a.profile_name = a.profile_name.take().or(name);
            a.avatar = a.avatar.take().or(avatar);
        }
        let _ = self.events.send(ClientEvent::Moved { account });
    }

    /// Fetches anoncat's address list again if it's been `since` (and an
    /// account here is on a server it's about). Through such an account's
    /// proxy, if one has one.
    async fn check_addresses(&self, since: std::time::Duration) {
        if !crate::addresses::enabled() {
            return;
        }
        let accounts: Vec<(String, Option<String>)> = self
            .inner
            .read()
            .await
            .live
            .values()
            .filter_map(|a| Some((a.record.user_id.split_once(':')?.1.to_owned(), a.record.proxy.clone())))
            .collect();
        let proxy = {
            let st = self.addresses.lock().await;
            if st.fetched.is_some_and(|t| t.elapsed() < since) {
                return;
            }
            let ours: Vec<_> = accounts.into_iter().filter(|(s, _)| st.covers(s)).collect();
            if ours.is_empty() {
                return;
            }
            ours.into_iter().find_map(|(_, p)| p)
        };
        let proxy = proxy.map(|p| crate::circuit::app(&p, "addresses"));
        if crate::addresses::fetch(&self.addresses, proxy.as_deref()).await {
            self.keep_addresses().await;
        }
    }

    /// Puts the newest address list in each open vault with an account it's
    /// about, where it isn't already.
    async fn keep_addresses(&self) {
        let (kept, ours) = {
            let st = self.addresses.lock().await;
            let Some(kept) = st.kept() else { return };
            let inner = self.inner.read().await;
            let ours: Vec<VaultId> = inner
                .vaults
                .iter()
                .filter(|(_, ov)| ov.profile.extras.get(crate::addresses::VAULT_KEY) != Some(&kept))
                .filter(|(_, ov)| ov.profile.accounts.iter().any(|r| r.user_id.split_once(':').is_some_and(|(_, s)| st.covers(s))))
                .map(|(id, _)| id.clone())
                .collect();
            (kept, ours)
        };
        for vault in ours {
            let k = kept.clone();
            if let Err(e) = self.mutate_profile(&vault, |p| {
                p.extras.insert(crate::addresses::VAULT_KEY.to_owned(), k);
            })
            .await
            {
                tracing::warn!("couldn't keep the address list in a vault: {e:#}");
            }
        }
    }

    /// Starts the daily address list check, once.
    fn start_address_checks(&self) {
        if !crate::addresses::enabled() || self.address_checks.swap(true, std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let mgr = self.clone();
        tokio::spawn(async move {
            // Not with everything else that happens at unlock.
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            loop {
                mgr.check_addresses(crate::addresses::EVERY).await;
                // A vault unlocked since (or with a new account) gets the newest copy.
                mgr.keep_addresses().await;
                tokio::time::sleep(std::time::Duration::from_secs(60 * 60)).await;
            }
        });
    }

    async fn restore(&self, vault: &str, mut record: AccountRecord) -> Result<()> {
        // Saved by an older version as socks5:// (names looked up outside the proxy).
        if let Some(p) = &record.proxy
            && proxy_url(p) != *p
        {
            record.proxy = Some(proxy_url(p));
            let (id, proxy) = (record.id, record.proxy.clone());
            self.mutate_profile(vault, |prof| {
                if let Some(r) = prof.accounts.iter_mut().find(|r| r.id == id) {
                    r.proxy = proxy;
                }
            })
            .await
            // Saved with the vault's next save; no reason not to start.
            .unwrap_or_else(|e| tracing::warn!("couldn't save an account's proxy address: {e:#}"));
        }
        // Servers move (the saved URL can go dead), so ask the server name
        // where it lives now, but don't let a slow answer hold up unlocking.
        // Only a checked answer is used (see `crate::moves`).
        // A faster address it names (anoncat's direct port, not its relay)
        // is taken too, if it can be reached from here.
        if let Some(server) = record.user_id.split_once(':').map(|s| s.1.to_owned())
            && let Some(named) = discover(&record).await
        {
            let better = crate::moves::better(&named, &record.homeserver);
            for now in crate::moves::candidates(Some(&better), &server, &record.homeserver, &record.homeservers_used) {
                if crate::moves::confirm(&now, &record.user_id, &record.session.tokens.access_token, record.circuit().as_deref()).await {
                    if let Err(e) = self.save_move(vault, &mut record, now).await {
                        tracing::warn!("couldn't save an account's new server address: {e:#}");
                    }
                    break;
                }
            }
        }
        let client = self
            .build_client(record.id, &record.homeserver, &record.store_passphrase, record.proxy.as_deref())
            .await?;
        client.restore_session(record.session.clone()).await?;
        self.go_live(vault, record, client).await
    }

    /// Starts syncing `client` and lists the account; an error (and nothing
    /// left running) if its vault was locked in the meantime.
    async fn go_live(&self, vault: &str, record: AccountRecord, client: Client) -> Result<()> {
        let account = record.id;
        self.start_address_checks();
        self.load_secure_keys(vault, account, &client).await;

        let (tx, latest) = (self.events.clone(), self.latest.clone());
client.add_event_handler(move |ev: OriginalSyncRoomMessageEvent, room: Room, info: Option<matrix_sdk::deserialized_responses::EncryptionInfo>| {
            let (tx, latest) = (tx.clone(), latest.clone());
            async move {
                // A room with the lock: what's sealed comes through the raw
                // handler below, opened; unsealed messages aren't shown as
                // such, except the creator's notice for other apps.
                if crate::secure::kind(&room).await.pq && !crate::secure::is_notice_for_others(&ev.content) {
                    return;
                }
                on_message(&tx, &latest, account, &room, ev, info.as_ref()).await
            }
        });
        // Stickers: shown like pictures.
        let (tx, latest) = (self.events.clone(), self.latest.clone());
        client.add_event_handler(move |ev: matrix_sdk::ruma::events::sticker::OriginalSyncStickerEvent, room: Room, info: Option<matrix_sdk::deserialized_responses::EncryptionInfo>| {
            let (tx, latest) = (tx.clone(), latest.clone());
            async move {
                if crate::secure::kind(&room).await.pq {
                    return;
                }
                on_sticker(&tx, &latest, account, &room, ev, info.as_ref()).await
            }
        });
        // Someone wants to verify with us (to-device: usually our own other sessions).
        let tx = self.events.clone();
        client.add_event_handler(move |ev: matrix_sdk::ruma::events::key::verification::request::ToDeviceKeyVerificationRequestEvent, c: Client| {
            let tx = tx.clone();
            async move {
                let me = c.user_id().map(ToOwned::to_owned);
                let _ = tx.send(ClientEvent::Verification {
                    account,
                    flow_id: ev.content.transaction_id.to_string(),
                    state: crate::verify::VerifyState::Incoming { self_verification: me.as_ref() == Some(&ev.sender) },
                    user: ev.sender,
                });
            }
        });
        let (tx, latest) = (self.events.clone(), self.latest.clone());
        client.add_event_handler(move |ev: OriginalSyncRoomRedactionEvent, room: Room| {
            let (tx, latest) = (tx.clone(), latest.clone());
            async move {
                if let Some(target) = ev.content.redacts.clone().or(ev.redacts.clone()) {
                    // The room list's preview mustn't keep showing a deleted
                    // message: the newest one left takes its place.
                    let key = (account, room.room_id().to_owned());
                    let was_latest = {
                        let mut l = latest.lock().unwrap();
                        let hit = l.get(&key).is_some_and(|m| m.event_id == target);
                        if hit {
                            l.remove(&key);
                        }
                        hit
                    };
                    if was_latest
                        && let Ok(page) = timeline::history(&room, None, 5).await
                        && let Some(last) = page.items.iter().rev().find(|i| !i.notice && i.event_id != target)
                    {
                        latest.lock().unwrap().entry(key).or_insert_with(|| last.clone());
                    }
                    let _ = tx.send(ClientEvent::Redacted { account, room_id: room.room_id().to_owned(), target });
                }
            }
        });
        let tx = self.events.clone();
        client.add_event_handler(move |ev: matrix_sdk::ruma::events::reaction::OriginalSyncReactionEvent, room: Room| {
            let tx = tx.clone();
            async move {
                if crate::secure::kind(&room).await.pq {
                    return;
                }
                let reaction = timeline::Reaction { event_id: ev.event_id, target: ev.content.relates_to.event_id, key: ev.content.relates_to.key, sender: ev.sender };
                let _ = tx.send(ClientEvent::Reaction { account, room_id: room.room_id().to_owned(), reaction });
            }
        });
        let tx = self.events.clone();
        client.add_event_handler(move |ev: matrix_sdk::ruma::events::typing::SyncTypingEvent, room: Room| {
            let tx = tx.clone();
            async move {
                let me = room.own_user_id().to_owned();
                // Someone you blocked (ignored) doesn't show as typing
                // either: servers pass their typing on all the same.
                let client = room.client();
                let mut users = Vec::new();
                for u in ev.content.user_ids {
                    if u != me && !client.is_user_ignored(&u).await {
                        users.push(u);
                    }
                }
                let _ = tx.send(ClientEvent::Typing { account, room_id: room.room_id().to_owned(), users });
            }
        });
        let tx = self.events.clone();
        client.add_event_handler(move |_: matrix_sdk::ruma::events::receipt::SyncReceiptEvent, room: Room| {
            let tx = tx.clone();
            async move {
                let _ = tx.send(ClientEvent::Receipts { account, room_id: room.room_id().to_owned() });
            }
        });

        // Messages we can't decrypt (yet) still show up, labelled.
        let (tx, latest) = (self.events.clone(), self.latest.clone());
        client.add_event_handler(move |ev: OriginalSyncRoomEncryptedEvent, room: Room| {
            let (tx, latest) = (tx.clone(), latest.clone());
            async move {
                crate::secure::note_undecryptable(&room);
                let m = Msg { body: timeline::UNDECRYPTABLE.into(), is_text: false, is_notice: false, reply_to: None, media: None, thread: None, pills: Vec::new(), shield: None, poll: None };
                publish(&tx, &latest, account, &room, ev.event_id, &ev.sender, m, ev.origin_server_ts).await;
            }
        });

        // Events other apps don't show (made-up types, ones that don't read
        // as what they say), for "Show hidden events".
        let tx = self.events.clone();
        let latest = self.latest.clone();
        // Post-quantum room secrets handed to this device.
        client.add_event_handler(move |raw: matrix_sdk::ruma::serde::Raw<matrix_sdk::ruma::events::AnyToDeviceEvent>, c: Client, info: Option<matrix_sdk::deserialized_responses::EncryptionInfo>| async move {
            crate::secure::take_to_device(&c, &raw, info.as_ref()).await;
        });
        client.add_event_handler(move |raw: matrix_sdk::ruma::serde::Raw<matrix_sdk::ruma::events::AnySyncTimelineEvent>, room: Room, info: Option<matrix_sdk::deserialized_responses::EncryptionInfo>| {
            let (tx, latest) = (tx.clone(), latest.clone());
            async move {
                // A secure room's own events: keys learned, sealed ones
                // opened and then handled as what they are.
                let raw = match crate::secure::take(&room, &raw, info.as_ref()).await {
                    crate::secure::Taken::Plain => raw,
                    crate::secure::Taken::Used => {
                        // Housekeeping of the lock: kept for "Show hidden events".
                        if crate::secure::is_housekeeping(&raw)
                            && raw.get_field::<String>("sender").ok().flatten().as_deref() != Some(room.own_user_id().as_str())
                        {
                            crate::secure::note_hidden_unread(&room, &raw);
                        }
                        if crate::secure::is_housekeeping(&raw)
                            && let Some(item) = timeline::hidden_item(&room, &raw, &mut HashMap::new()).await
                        {
                            let _ = tx.send(ClientEvent::Notice { account, room_id: room.room_id().to_owned(), item: Box::new(item) });
                        }
                        return;
                    }
                    t @ (crate::secure::Taken::Waiting | crate::secure::Taken::Unsealed | crate::secure::Taken::Untrusted) => {
                        let body = match t {
                            crate::secure::Taken::Waiting => crate::secure::WAITING,
                            crate::secure::Taken::Untrusted => crate::secure::UNTRUSTED,
                            _ => crate::secure::UNSEALED,
                        };
                        let (Ok(Some(id)), Ok(Some(sender)), Ok(Some(ts))) = (raw.get_field::<OwnedEventId>("event_id"), raw.get_field::<OwnedUserId>("sender"), raw.get_field::<MilliSecondsSinceUnixEpoch>("origin_server_ts")) else { return };
                        let m = Msg { body: body.into(), is_text: false, is_notice: false, reply_to: None, media: None, thread: None, pills: Vec::new(), shield: None, poll: None };
                        publish(&tx, &latest, account, &room, id, &sender, m, ts).await;
                        return;
                    }
                    crate::secure::Taken::Opened(inner) => {
                        use matrix_sdk::ruma::events::{AnySyncMessageLikeEvent as M, AnySyncTimelineEvent as T, SyncMessageLikeEvent as S};
                        match inner.deserialize() {
                            Ok(T::MessageLike(M::RoomMessage(S::Original(ev)))) => return on_message(&tx, &latest, account, &room, ev, info.as_ref()).await,
                            Ok(T::MessageLike(M::Sticker(S::Original(ev)))) => return on_sticker(&tx, &latest, account, &room, ev, info.as_ref()).await,
                            Ok(T::MessageLike(M::Reaction(S::Original(ev)))) => {
                                let reaction = timeline::Reaction { event_id: ev.event_id, target: ev.content.relates_to.event_id, key: ev.content.relates_to.key, sender: ev.sender };
                                let _ = tx.send(ClientEvent::Reaction { account, room_id: room.room_id().to_owned(), reaction });
                                return;
                            }
                            _ => inner,
                        }
                    }
                };
                // Calls: for whatever is ringing or talking, never shown.
                if let Some((sender, said, ts)) = call_event(&raw) {
                    let _ = tx.send(ClientEvent::Call { account, room_id: room.room_id().to_owned(), sender, said, ts });
                    return;
                }
                // Polls: shown as one, votes and ends counted into it.
                match timeline::poll_event(&room, &raw, &mut HashMap::new()).await {
                    Some(timeline::PollEvent::Start(item)) => {
                        let item = *item;
                        let m = Msg { body: item.body, is_text: false, is_notice: false, reply_to: None, media: None, thread: item.thread, pills: Vec::new(), shield: timeline::shield(info.as_ref()), poll: item.poll };
                        publish(&tx, &latest, account, &room, item.event_id, &item.sender, m, item.ts).await;
                        return;
                    }
                    Some(timeline::PollEvent::Vote(vote)) => {
                        let _ = tx.send(ClientEvent::Vote { account, room_id: room.room_id().to_owned(), vote });
                        return;
                    }
                    None => {}
                }
                if let Some(item) = timeline::hidden_item(&room, &raw, &mut HashMap::new()).await {
                    let _ = tx.send(ClientEvent::Notice { account, room_id: room.room_id().to_owned(), item: Box::new(item) });
                }
            }
        });

        let sync_client = client.clone();
        let proxied = record.proxy.is_some();
        let tx = self.events.clone();
        let keys_client = client.clone();
        let mgr = self.clone();
        let sync = tokio::spawn(async move {
            // Room keys often arrive just after the messages they unlock:
            // say so, so those messages can be shown again. Stops with the sync.
            let keys_tx = tx.clone();
            let _keys = AbortOnDrop(tokio::spawn(async move {
                use futures_util::StreamExt;
                let Some(stream) = keys_client.encryption().room_keys_received_stream().await else { return };
                let mut stream = std::pin::pin!(stream);
                while let Some(got) = stream.next().await {
                    let Ok(infos) = got else { continue };
                    let mut rooms: Vec<OwnedRoomId> = infos.into_iter().map(|i| i.room_id).collect();
                    rooms.sort();
                    rooms.dedup();
                    // A hidden name whose key just came: open it now.
                    let mut renamed = false;
                    for id in &rooms {
                        if let Some(room) = keys_client.get_room(id)
                            && room.name().is_none()
                        {
                            renamed |= crate::secure::repair_hidden_state(&room).await.unwrap_or(false);
                        }
                    }
                    // Keys and secrets of the post-quantum lock that synced
                    // before their room key: read now.
                    for id in &rooms {
                        if let Some(room) = keys_client.get_room(id) {
                            tokio::spawn(async move { crate::secure::reread(&room).await });
                        }
                    }
                    let _ = keys_tx.send(ClientEvent::RoomKeys { account, rooms });
                    if renamed {
                        let _ = keys_tx.send(ClientEvent::AccountsChanged);
                    }
                }
            }));
            // This device's post-quantum key, published in the profile so
            // senders include it in rooms it hasn't opened (or while it's off).
            let _published = AbortOnDrop(tokio::spawn(crate::secure::keep_published(sync_client.clone())));
            // Room secrets this device is missing, asked for until they come.
            let _asking = AbortOnDrop(tokio::spawn(crate::secure::keep_asking(sync_client.clone())));
            // Whose identity changed, so the verified marks on their
            // messages are looked up again rather than kept for the run.
            let (ids_client, ids_tx) = (sync_client.clone(), tx.clone());
            let _identities = AbortOnDrop(tokio::spawn(async move {
                use futures_util::StreamExt;
                let Ok(stream) = ids_client.encryption().user_identities_stream().await else { return };
                let mut stream = std::pin::pin!(stream);
                while let Some(u) = stream.next().await {
                    let users: Vec<OwnedUserId> = u.new.into_keys().chain(u.changed.into_keys()).collect();
                    if !users.is_empty() {
                        let _ = ids_tx.send(ClientEvent::Identities { account, users });
                    }
                }
            }));
            // Hidden names that couldn't be opened when they synced: tried
            // again soon after starting, then now and then (keys come from
            // the backup or other devices later).
            let (names_client, names_tx) = (sync_client.clone(), tx.clone());
            let _names = AbortOnDrop(tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(20)).await;
                loop {
                    if crate::secure::repair_all_hidden_state(&names_client).await {
                        let _ = names_tx.send(ClientEvent::AccountsChanged);
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(600)).await;
                }
            }));
            // Everyone's device lists fetched again now and then. Senders
            // only look again when the server says a list changed; one such
            // notice missed and a device stays left out of every key sent
            // from here (or another app's device list stays one short) until
            // that person's devices change again. Five minutes after start,
            // then every six hours: one batched keys query, for everyone in
            // every room, so a big account's is a big request. Not at start:
            // the SDK sends it inside the sync loop, so the first sync (the
            // room list, a room's messages) waited for everyone's devices.
            let fresh_client = sync_client.clone();
            let _fresh = AbortOnDrop(tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(5 * 60)).await;
                for hour in 0u64.. {
                    if hour % 6 == 0
                        && let Some(m) = crate::olm_machine(&fresh_client).await.as_ref()
                        && let Err(e) = m.mark_all_tracked_users_as_dirty().await
                    {
                        tracing::info!("couldn't ask for device lists again: {e:#}");
                    }
                    // Devices whose published post-quantum key turned up
                    // since get the room secrets they're owed (nothing is
                    // announced in rooms to set that off any more). Hourly.
                    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    crate::secure::catch_up_all(&fresh_client).await;
                    tokio::time::sleep(std::time::Duration::from_secs(59 * 60)).await;
                }
            }));
            // Lazy-load members: the first sync of a big account stays small and fast.
            let mut filter = FilterDefinition::default();
            filter.room.state.lazy_load_options = LazyLoadOptions::Enabled { include_redundant_members: false };
            filter.room.timeline.lazy_load_options = LazyLoadOptions::Enabled { include_redundant_members: false };
            filter.room.timeline.limit = Some(UInt::from(20u32));
            // Never "online": presence would show all of a vault's accounts
            // coming and going together, which ties alts to each other.
            let settings = SyncSettings::default().filter(filter.into()).set_presence(matrix_sdk::ruma::presence::PresenceState::Offline);
            // `sync_with_callback` only returns on an error; back off and keep going.
            // Starts short again after syncing has worked, so one dropped
            // connection now and then doesn't leave later ones waiting a minute.
            let mut delay = 1u64;
            let worked = Arc::new(std::sync::atomic::AtomicBool::new(false));
            // Unreachable since when, and when its address was last checked.
            let (mut down_since, mut checked): (Option<std::time::Instant>, Option<std::time::Instant>) = (None, None);
            // Failed tries in a row that couldn't reach the server. One alone
            // isn't news: a connection the server (or a proxy in front of it)
            // closed while idle fails once and the retry just works, so
            // "Reconnecting…" waits for a second failure.
            let mut misses = 0u32;
            // After a failure the next try doesn't wait for news (a long poll
            // can sit 30 seconds when nothing's said): one quick sync shows
            // at once that the server's back, then the usual waiting ones.
            // The first one too: after unlocking, an account with nothing
            // new showed "Syncing rooms…" for those 30 seconds.
            let mut quick = true;
            // Failed syncs since one worked: once one does, keys missed or
            // owed meanwhile are seen to (all of it after starting or a real
            // absence; a single dropped connection only sends what waited).
            let mut away = 2u32;
            let mut _back: Option<AbortOnDrop> = None;
            loop {
                let (tx2, c2, worked2) = (tx.clone(), sync_client.clone(), worked.clone());
                let these = if quick { settings.clone().timeout(std::time::Duration::ZERO) } else { settings.clone() };
                let res = sync_client
                    .sync_with_callback(these, move |resp| {
                        let (tx, c) = (tx2.clone(), c2.clone());
                        worked2.store(true, std::sync::atomic::Ordering::Relaxed);
                        async move {
                            // Room events that just happened (in the timeline, not the
                            // room's full state) become notices: "Alice joined".
                            for room_id in resp.rooms.left.keys() {
                                crate::secure::left(&c, room_id);
                            }
                            for (room_id, update) in &resp.rooms.joined {
                                let Some(room) = c.get_room(room_id) else { continue };
                                // Joins in one pass over the events: our own (from an
                                // invite, or back after leaving), and others'.
                                let me = room.own_user_id();
                                let mut joined = false;
                                let mut others: Vec<matrix_sdk::ruma::OwnedUserId> = Vec::new();
                                for ev in &update.timeline.events {
                                    use matrix_sdk::ruma::events::room::member::{MembershipChange, SyncRoomMemberEvent};
                                    if ev.raw().get_field::<&str>("type").ok().flatten() != Some("m.room.member") {
                                        continue;
                                    }
                                    if let Ok(SyncRoomMemberEvent::Original(m)) = ev.raw().deserialize_as_unchecked::<SyncRoomMemberEvent>()
                                        && matches!(m.membership_change(), MembershipChange::Joined | MembershipChange::InvitationAccepted | MembershipChange::KnockAccepted)
                                    {
                                        if m.state_key == me {
                                            joined = true;
                                        } else {
                                            others.push(m.state_key);
                                        }
                                    }
                                }
                                if joined {
                                    // Those who came while we were away haven't
                                    // seen this device's post-quantum key.
                                    crate::secure::joined(&room);
                                    let room = room.clone();
                                    tokio::spawn(async move {
                                        if let Err(e) = crate::secure::announce(&room).await {
                                            tracing::info!("couldn't announce this device's post-quantum key: {e:#}");
                                        }
                                    });
                                }
                                // Someone else joined: a hidden name is said again for them.
                                let others_joined = !others.is_empty();
                                if others_joined {
                                    // Their published keys are looked up and handed the
                                    // room's secrets (they no longer say them in the room).
                                    tokio::spawn(crate::secure::someone_joined(room.clone(), others.clone()));
                                    let room = room.clone();
                                    tokio::spawn(async move {
                                        if let Err(e) = crate::secure::resay_hidden_state(&room).await {
                                            tracing::info!("couldn't say a hidden name again: {e:#}");
                                        }
                                    });
                                }
                                if joined || update.timeline.limited {
                                    let _ = tx.send(ClientEvent::Gap { account, room_id: room_id.clone(), joined });
                                }
                                // Unread messages, rooms that don't notify included.
                                crate::unread::synced(&room, &update.timeline.events).await;
                                let mut profiles = HashMap::new();
                                for ev in &update.timeline.events {
                                    let Some(st) = timeline::state_event(ev.raw()) else { continue };
                                    if let Some(item) = timeline::state_notice(&room, ev.raw(), &st, &mut profiles).await {
                                        let _ = tx.send(ClientEvent::Notice { account, room_id: room_id.clone(), item: Box::new(item) });
                                    }
                                }
                            }
                            let _ = tx.send(ClientEvent::Synced { account });
                            if quick { LoopCtrl::Break } else { LoopCtrl::Continue }
                        }
                    })
                    .await;
                quick = res.is_err();
                if worked.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    delay = 1;
                    down_since = None;
                    misses = 0;
                    let failed = std::mem::take(&mut away);
                    if failed > 0 {
                        crate::secure::ask_now(&sync_client);
                    }
                    if failed > 1 {
                        _back = Some(AbortOnDrop(tokio::spawn(crate::secure::back_online(sync_client.clone()))));
                    }
                }
                if let Err(e) = res {
                    away = away.saturating_add(1);
                    if unreachable(&e) {
                        // Unreachable a while: it may have moved. Checked
                        // apart from this loop, which a move replaces.
                        let since = *down_since.get_or_insert_with(std::time::Instant::now);
                        if since.elapsed() >= crate::moves::CHECK_AFTER && checked.is_none_or(|t| t.elapsed() >= crate::moves::CHECK_EVERY) {
                            checked = Some(std::time::Instant::now());
                            let mgr = mgr.clone();
                            tokio::spawn(async move { mgr.follow_move(account).await });
                        }
                        misses += 1;
                    } else {
                        down_since = None;
                        misses = 0;
                    }
                    if misses != 1 {
                        let _ = tx.send(ClientEvent::AccountError { account, message: e.to_string() });
                    } else {
                        tracing::debug!("sync for {account} failed once, retrying: {e}");
                    }
                    // And a random bit more: after the network comes back
                    // (a wake from sleep, a new Wi-Fi, Tor restarting) every
                    // account fails at once, and shouldn't come back at once.
                    tokio::time::sleep(std::time::Duration::from_secs(delay) + jitter(if proxied { 10_000 } else { 2_000 })).await;
                    delay = (delay * 2).min(60);
                }
            }
        });

        let live = LiveAccount { record, profile_name: None, avatar: None, vault: vault.to_owned(), client: client.clone(), sync: Some(sync) };
        let locked = {
            let mut inner = self.inner.write().await;
            if inner.vaults.contains_key(vault) {
                inner.live.insert(account, live);
                None
            } else {
                Some(live)
            }
        };
        if let Some(live) = locked {
            // Locked while it was starting: nothing of it stays.
            crate::secure::forget(&live.client);
            drop(live);
            let dir = self.run_dir(account);
            if let Some(name) = self.run_names.lock().unwrap().remove(&account) {
                stores::let_go(&name);
            }
            let _ = tokio::task::spawn_blocking(move || stores::shred_dir(&dir)).await;
            bail!("the vault was locked");
        }
        let _ = self.events.send(ClientEvent::AccountsChanged);

        // A new account gets cross-signing keys so its session counts as
        // verified (most servers allow the first upload without a password;
        // `login` passes one for the rest). Then your own accounts vouch for
        // each other.
        let (mgr, c) = (self.clone(), client.clone());
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            if let Err(e) = crate::verify::ensure_identity(&c, None).await {
                tracing::warn!("couldn't set up cross-signing for {account}: {e:#}");
            }
            mgr.vouch_own().await;
        });

        // Fetch the profile in the background; the list updates when it
        // lands. Asked again (less and less often) until the server answers:
        // a request lost while all the accounts connect at once used to leave
        // the account without its name and picture until it was edited.
        let (mgr, c) = (self.clone(), client);
        tokio::spawn(async move {
            let acc = c.account();
            let mut wait = 5u64;
            loop {
                let (name, avatar) = tokio::join!(acc.get_display_name(), acc.get_avatar_url());
                let answered = name.is_ok() && avatar.is_ok();
                {
                    let mut inner = mgr.inner.write().await;
                    let Some(l) = inner.live.get_mut(&account) else { return };
                    if let Ok(n) = name {
                        l.profile_name = n;
                    }
                    if let Ok(a) = avatar {
                        l.avatar = a;
                    }
                }
                let _ = mgr.events.send(ClientEvent::AccountsChanged);
                if answered {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
                wait = (wait * 2).min(300);
            }
        });
        Ok(())
    }

    /// Re-reads an account's server profile (after changing it).
    pub async fn refresh_profile(&self, account: AccountId) {
        let Some(c) = self.client(account).await else { return };
        let acc = c.account();
        let name = acc.get_display_name().await.ok().flatten();
        let avatar = acc.get_avatar_url().await.ok().flatten();
        if let Some(l) = self.inner.write().await.live.get_mut(&account) {
            l.profile_name = name;
            l.avatar = avatar;
        }
        let _ = self.events.send(ClientEvent::AccountsChanged);
    }

    /// The newest message we've seen in `room` (from sync or history).
    pub fn latest(&self, account: AccountId, room: &OwnedRoomId) -> Option<HistoryItem> {
        self.latest.lock().unwrap().get(&(account, room.clone())).cloned()
    }

    /// Logs in a new account and saves it into `req.vault`.
    pub async fn login(&self, mut req: LoginRequest<'_>) -> Result<AccountId> {
        req.proxy = req.proxy.as_deref().map(str::trim).filter(|p| !p.is_empty()).map(proxy_url);
        if !self.inner.read().await.vaults.contains_key(req.vault) {
            bail!("vault is locked");
        }
        let id = AccountId::new();
        let store_passphrase = random_secret();
        // Found here, leniently: the SDK's own lookup gives up on a server
        // whose well-known file is missing or odd.
        let circuit = req.proxy.as_deref().map(|p| crate::circuit::account(p, &store_passphrase));
        let homeserver = resolve_homeserver(req.homeserver, circuit.as_deref()).await;
        let client = self
            .build_client(id, &homeserver, &store_passphrase, req.proxy.as_deref())
            .await
            .with_context(|| format!("couldn't use {homeserver} as the homeserver"))?;
        if req.register {
            self.register_on(&client, req.username, req.password, req.token, req.ask).await?;
        } else {
            client
                .matrix_auth()
                .login_username(req.username, req.password)
                .initial_device_display_name(&self.device_name)
                .send()
                .await
                .context("login failed")?;
        }
        let session = client.matrix_auth().session().ok_or_else(|| anyhow!("no session after login"))?;
        // Counted within the vault only: places numbered across vaults would
        // leave gaps in the main vault that hint at accounts kept elsewhere.
        let position = self.inner.read().await.live.values().filter(|a| a.vault == req.vault).map(|a| a.record.position).max().map_or(0, |p| p + 1);

        let record = AccountRecord {
            id,
            kind: req.kind,
            user_id: session.meta.user_id.to_string(),
            homeserver: client.homeserver().to_string(),
            label: None,
            tags: req.tags.iter().filter_map(|t| normalize_tag(t)).collect(),
            proxy: req.proxy,
            room_order: Vec::new(),
            read_receipts_to: BTreeSet::new(),
            session,
            store_passphrase,
            position,
            homeservers_used: Vec::new(),
        };
        self.mutate_profile(req.vault, |p| p.accounts.push(record.clone())).await?;
        self.go_live(req.vault, record, client.clone()).await?;
        // Signed in through a relay: the server's direct address, if it
        // names one and it can be reached from here, is faster.
        let mgr = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            mgr.prefer_direct(id).await;
        });
        match crate::verify::ensure_identity(&client, Some(req.password)).await {
            Ok(_) => self.vouch_own().await,
            Err(e) => tracing::warn!("couldn't set up cross-signing for the new account: {e:#}"),
        }
        // Save the new device's keys into the vault right away, and again
        // once the first sync has settled.
        if let Err(e) = self.persist(req.vault).await {
            tracing::warn!("couldn't save the new account's store: {e:#}");
        }
        let (mgr, vault) = (self.clone(), req.vault.to_owned());
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            let _ = mgr.persist(&vault).await;
        });
        Ok(id)
    }

    /// Creates an account, answering the server's sign-up checks: those that
    /// can be done in-app (none, a registration token, the server's own
    /// captcha), and, through `ask`, any other on the server's own page
    /// (except an email or phone number). Otherwise a clear error.
    async fn register_on(&self, client: &Client, username: &str, password: &str, token: Option<&str>, ask: Option<&SignupAsk>) -> Result<()> {
        use crate::signup::{self, CAPTCHA};
        use matrix_sdk::ruma::api::client::account::register::v3::Request;
        use matrix_sdk::ruma::api::client::uiaa::{AuthData, AuthType, Dummy, RegistrationToken};

        let mut auth: Option<AuthData> = None;
        // Each round is one answer (a captcha tried, a new picture asked
        // for): plenty for a person, and an end to a server that never stops.
        for _ in 0..40 {
            let mut req = Request::new();
            req.username = Some(username.to_owned());
            req.password = Some(password.to_owned());
            req.initial_device_display_name = Some(self.device_name.to_string());
            let sent = auth.take();
            let sent_type = sent.as_ref().map(|a| a.auth_type().map(|t| t.to_string()));
            req.auth = sent;
            let err = match client.matrix_auth().register(req).await {
                Ok(_) => return Ok(()),
                Err(e) => e,
            };
            let Some(info) = err.as_uiaa_response() else {
                return Err(anyhow!("couldn't create the account: {err}"));
            };
            let inline = |t: &AuthType| {
                matches!(t, AuthType::Dummy)
                    || (matches!(t, AuthType::RegistrationToken) && token.is_some())
                    || (ask.is_some() && (t.as_str() == CAPTCHA || matches!(t, AuthType::Terms)))
            };
            // Done on the server's page: anything but an email, phone number
            // or registration token (those are asked for elsewhere).
            let on_page = |t: &AuthType| ask.is_some() && !matches!(t, AuthType::EmailIdentity | AuthType::Msisdn | AuthType::RegistrationToken);
            // Everything here first; else the fewest steps in a browser.
            let flow = info
                .flows
                .iter()
                .filter(|f| f.stages.iter().all(|s| inline(s) || on_page(s)))
                .min_by_key(|f| f.stages.iter().filter(|s| !inline(s)).count());
            let Some(flow) = flow else {
                let needs: BTreeSet<String> = info.flows.iter().flat_map(|f| f.stages.iter().map(signup::describe)).collect();
                let needs: Vec<_> = needs.into_iter().collect();
                bail!(
                    "this server's sign-up needs {}. Enter a registration token if you have one, or sign up on the server's website and then log in here",
                    needs.join(" or ")
                );
            };
            let Some(next) = flow.stages.iter().find(|s| !info.completed.contains(s)) else {
                bail!("the server didn't accept the sign-up");
            };
            let session = info.session.clone();
            // Why the last answer failed, if it did.
            let retry = info.auth_error.as_ref().map(|e| e.message.clone());
            let again = sent_type.flatten().as_deref() == Some(next.as_str());
            auth = match next {
                AuthType::RegistrationToken => {
                    if again {
                        bail!("the server didn't accept the registration token{}", retry.map(|r| format!(": {r}")).unwrap_or_default());
                    }
                    let mut t = RegistrationToken::new(token.unwrap_or_default().to_owned());
                    t.session = session;
                    Some(AuthData::RegistrationToken(t))
                }
                AuthType::Dummy => {
                    if again {
                        bail!("the server didn't accept the sign-up{}", retry.map(|r| format!(": {r}")).unwrap_or_default());
                    }
                    let mut d = Dummy::new();
                    d.session = session;
                    Some(AuthData::Dummy(d))
                }
                AuthType::Terms => {
                    let Some(ask) = ask else { bail!("this server's sign-up needs accepting its terms") };
                    let documents = signup::terms(info.params.as_deref().map(|p| p.get()));
                    if again || documents.is_empty() {
                        // Not shown here after all: on the server's page.
                        let Some(session) = session else { bail!("the server's sign-up needs accepting its terms, but gave no session to do it in") };
                        let url = signup::fallback_url(client.homeserver().as_str(), next.as_str(), &session);
                        match ask(SignupStep::Fallback { stage: signup::describe(next), url, retry: None }).await {
                            SignupAnswer::Done => Some(AuthData::fallback_acknowledgement(session)),
                            SignupAnswer::Cancel => bail!("sign-up cancelled"),
                            _ => None,
                        }
                    } else {
                        match ask(SignupStep::Terms { documents }).await {
                            SignupAnswer::Done => {
                                let mut t = matrix_sdk::ruma::api::client::uiaa::Terms::new();
                                t.session = session;
                                Some(AuthData::Terms(t))
                            }
                            SignupAnswer::Cancel => bail!("sign-up cancelled"),
                            _ => None,
                        }
                    }
                }
                t if t.as_str() == CAPTCHA => {
                    let Some(ask) = ask else { bail!("this server's sign-up needs its captcha") };
                    let image = signup::captcha_image(info.params.as_deref().map(|p| p.get())).ok_or_else(|| anyhow!("the server's captcha picture couldn't be read"))?;
                    let retry = if again { Some(retry.unwrap_or_else(|| "That wasn't it. Try this one.".to_owned())) } else { None };
                    match ask(SignupStep::Captcha { image, retry }).await {
                        SignupAnswer::Text(a) => {
                            let mut data = serde_json::Map::new();
                            data.insert("response".into(), a.trim().into());
                            Some(AuthData::new(CAPTCHA, session, data)?)
                        }
                        // A fresh start: new session, new picture.
                        SignupAnswer::NewPicture | SignupAnswer::Done => None,
                        SignupAnswer::Cancel => bail!("sign-up cancelled"),
                    }
                }
                other => {
                    let Some(ask) = ask else { bail!("this server's sign-up needs {}", signup::describe(other)) };
                    let Some(session) = session else { bail!("the server's sign-up needs {}, but gave no session to do it in", signup::describe(other)) };
                    let url = signup::fallback_url(client.homeserver().as_str(), other.as_str(), &session);
                    let retry = again.then(|| retry.unwrap_or_else(|| "It isn't done yet: finish it on the page, then press Done.".to_owned()));
                    match ask(SignupStep::Fallback { stage: signup::describe(other), url, retry }).await {
                        SignupAnswer::Done => Some(AuthData::fallback_acknowledgement(session)),
                        SignupAnswer::Cancel => bail!("sign-up cancelled"),
                        _ => None,
                    }
                }
            };
        }
        bail!("the server kept asking for more sign-up steps")
    }

    /// Moves an account one place up (`-1`) or down (`1`) in the list.
    pub async fn move_account(&self, id: AccountId, delta: i32) -> Result<()> {
        let _held = self.order_lock.lock().await;
        let mut order: Vec<AccountId> = self.accounts().await.into_iter().map(|a| a.id).collect();
        let Some(i) = order.iter().position(|a| *a == id) else { bail!("no such account") };
        let j = (i as i64 + delta as i64).clamp(0, order.len() as i64 - 1) as usize;
        if i == j {
            return Ok(());
        }
        let moved = order.remove(i);
        order.insert(j, moved);
        self.renumber(&order).await?;
        let _ = self.events.send(ClientEvent::AccountsChanged);
        Ok(())
    }

    /// Puts the accounts in `shown` in that order, as the list shows them
    /// after a drag. Accounts the list doesn't show (another tag picked)
    /// keep their places, and `shown` fills the places its accounts had.
    /// Each vault's accounts stay together, in the order they have in
    /// `shown`.
    pub async fn set_account_order(&self, shown: &[AccountId]) -> Result<()> {
        let _held = self.order_lock.lock().await;
        let mut order: Vec<AccountId> = self.accounts().await.into_iter().map(|a| a.id).collect();
        let wanted: Vec<AccountId> = shown.iter().copied().filter(|a| order.contains(a)).collect();
        let slots: Vec<usize> = (0..order.len()).filter(|&i| wanted.contains(&order[i])).collect();
        if slots.len() != wanted.len() {
            bail!("the same account is listed twice");
        }
        for (slot, id) in slots.into_iter().zip(wanted) {
            order[slot] = id;
        }
        self.renumber(&order).await?;
        let _ = self.events.send(ClientEvent::AccountsChanged);
        Ok(())
    }

    /// Numbers accounts 0, 1, 2, … in `order`, counting each vault on its
    /// own, so no vault's numbers have gaps left by another's accounts.
    /// All at once: the list is never read with half of them renumbered
    /// (which showed accounts in a jumble, and a drag then started from it).
    async fn renumber(&self, order: &[AccountId]) -> Result<()> {
        let mut per_vault: HashMap<VaultId, Vec<(AccountId, u32)>> = HashMap::new();
        {
            let mut inner = self.inner.write().await;
            let mut next: HashMap<VaultId, u32> = HashMap::new();
            for acc in order {
                let Some(live) = inner.live.get_mut(acc) else { continue };
                let n = next.entry(live.vault.clone()).or_default();
                live.record.position = *n;
                per_vault.entry(live.vault.clone()).or_default().push((*acc, *n));
                *n += 1;
            }
        }
        for (vault, places) in per_vault {
            self.mutate_profile(&vault, |p| {
                for r in p.accounts.iter_mut() {
                    if let Some((_, pos)) = places.iter().find(|(a, _)| *a == r.id) {
                        r.position = *pos;
                    }
                }
            })
            .await?;
        }
        Ok(())
    }

    /// Logs the account out on the server, removes it from its vault and
    /// deletes its local store.
    /// Takes effect locally at once; the server is told in the background
    /// (it used to wait on the server, and a second click then found nothing
    /// to log out). Logging out an account that's already gone is a no-op.
    pub async fn logout(&self, id: AccountId) -> Result<()> {
        let (live, vault) = {
            let mut inner = self.inner.write().await;
            let live = inner.live.remove(&id);
            let vault = live.as_ref().map(|l| l.vault.clone()).or_else(|| {
                inner.vaults.iter().find(|(_, v)| v.profile.accounts.iter().any(|a| a.id == id)).map(|(k, _)| k.clone())
            });
            (live, vault)
        };
        if let Some(vault) = vault {
            self.mutate_profile(&vault, |p| {
                p.accounts.retain(|a| a.id != id);
                p.extras.remove(&format!("secure_keys:{id}"));
            })
            .await?;
            // Close the gap it leaves.
            let order: Vec<AccountId> = self.accounts().await.into_iter().filter(|a| a.vault == vault).map(|a| a.id).collect();
            self.renumber(&order).await?;
            let removed = match self.inner.write().await.vaults.get_mut(&vault) {
                Some(ov) => {
                    let gone = ov.attachments.remove(&store_key(id)).is_some();
                    ov.attachments.remove(&media_key(id));
                    if gone {
                        ov.version += 1;
                    }
                    gone
                }
                None => false,
            };
            if removed {
                self.save_vault(&vault).await?;
            }
        }
        let _ = self.events.send(ClientEvent::AccountsChanged);
        let (running, legacy) = (self.run_dir(id), self.legacy_store_dir(id));
        if let Some(name) = self.run_names.lock().unwrap().remove(&id) {
            stores::let_go(&name);
        }
        if let Some(live) = &live {
            crate::secure::forget(&live.client);
        }
        tokio::spawn(async move {
            if let Some(live) = live {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(20), live.client.logout()).await;
                drop(live);
            }
            let _ = tokio::task::spawn_blocking(move || stores::shred_dir(&running)).await;
            let _ = tokio::fs::remove_dir_all(legacy).await;
        });
        Ok(())
    }

    async fn mutate_profile(&self, vault: &str, f: impl FnOnce(&mut Profile)) -> Result<()> {
        {
            let mut inner = self.inner.write().await;
            let ov = inner.vaults.get_mut(vault).ok_or_else(|| anyhow!("vault is locked"))?;
            f(&mut ov.profile);
            ov.version += 1;
        }
        self.save_vault(vault).await
    }

    /// Writes `vault` to its file if it changed since the last write. The
    /// encrypting and writing (tens of megabytes with the stores in it) is
    /// done on a blocking thread from a copy, without holding the manager's
    /// lock: holding it there froze everything that asks the manager
    /// anything (opening settings, loading pictures) for as long as each
    /// save took, which with the 15-second key saving was most of the time.
    /// Saves go one at a time, and one that finds a newer version already
    /// written skips itself, so an older copy never overwrites a newer one.
    async fn save_vault(&self, vault: &str) -> Result<()> {
        let (v, profile, attachments, version, written) = {
            let inner = self.inner.read().await;
            let Some(ov) = inner.vaults.get(vault) else { return Ok(()) };
            if *ov.written.lock().unwrap() >= ov.version {
                return Ok(());
            }
            (ov.vault.clone(), ov.profile.clone(), ov.attachments.clone(), ov.version, ov.written.clone())
        };
        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut on_disk = written.lock().unwrap();
            if *on_disk >= version {
                return Ok(());
            }
            v.save_with(&profile, &attachments)?;
            *on_disk = version;
            Ok(())
        })
        .await?
    }

    async fn mutate_account(&self, id: AccountId, f: impl Fn(&mut AccountRecord)) -> Result<()> {
        self.mutate_account_quiet(id, f).await?;
        let _ = self.events.send(ClientEvent::AccountsChanged);
        Ok(())
    }

    async fn mutate_account_quiet(&self, id: AccountId, f: impl Fn(&mut AccountRecord)) -> Result<()> {
        let vault = {
            let mut inner = self.inner.write().await;
            let live = inner.live.get_mut(&id).ok_or_else(|| anyhow!("no such account"))?;
            f(&mut live.record);
            live.vault.clone()
        };
        self.mutate_profile(&vault, |p| {
            if let Some(r) = p.accounts.iter_mut().find(|r| r.id == id) {
                f(r);
            }
        })
        .await
    }

    pub async fn set_tags(&self, id: AccountId, tags: impl IntoIterator<Item = String>) -> Result<()> {
        let tags: BTreeSet<String> = tags.into_iter().filter_map(|t| normalize_tag(&t)).collect();
        self.mutate_account(id, |r| r.tags = tags.clone()).await
    }

    /// The order rooms were dragged into (see `AccountRecord::room_order`).
    pub async fn room_order(&self, id: AccountId) -> Vec<String> {
        self.inner.read().await.live.get(&id).map(|a| a.record.room_order.clone()).unwrap_or_default()
    }

    /// Saved in the vault only.
    pub async fn set_room_order(&self, id: AccountId, order: Vec<String>) -> Result<()> {
        self.mutate_account_quiet(id, |r| r.room_order = order.clone()).await
    }

    /// Whether `user` gets this account's read receipts (see `mark_read`).
    pub async fn sends_reads_to(&self, id: AccountId, user: &UserId) -> bool {
        self.inner.read().await.live.get(&id).is_some_and(|a| a.record.read_receipts_to.contains(user.as_str()))
    }

    /// Saved in the vault only.
    pub async fn set_sends_reads_to(&self, id: AccountId, user: &UserId, on: bool) -> Result<()> {
        self.mutate_account_quiet(id, |r| {
            if on {
                r.read_receipts_to.insert(user.to_string());
            } else {
                r.read_receipts_to.remove(user.as_str());
            }
        })
        .await
    }

    /// Takes effect the next time the vault is unlocked.
    pub async fn set_proxy(&self, id: AccountId, proxy: Option<String>) -> Result<()> {
        let proxy = proxy.map(|p| p.trim().to_owned()).filter(|p| !p.is_empty()).map(|p| proxy_url(&p));
        self.mutate_account(id, |r| r.proxy = proxy.clone()).await
    }

    /// The proxy a one-off fetch of `url` for account `id` goes through
    /// (a link preview, a video): its own Tor circuit, per site.
    pub async fn fetch_proxy(&self, id: AccountId, url: &str) -> Option<String> {
        let inner = self.inner.read().await;
        let r = &inner.live.get(&id)?.record;
        Some(crate::circuit::fetch(r.proxy.as_deref()?, &r.store_passphrase, url))
    }

    /// Label and proxy for the settings page.
    pub async fn details(&self, id: AccountId) -> Option<(Option<String>, Option<String>)> {
        let inner = self.inner.read().await;
        let r = &inner.live.get(&id)?.record;
        Some((r.label.clone(), r.proxy.clone()))
    }

    /// Re-encrypts `vault` under a new passphrase. The old one must be right.
    pub async fn change_passphrase(&self, vault: &str, old: &str, new: &str) -> Result<()> {
        if new.len() < 8 {
            bail!("use at least 8 characters");
        }
        if self.passphrase_in_use(new, Some(vault)).await? {
            bail!("that passphrase already opens another vault: pick one you don't use for any other");
        }
        let path = self.vaults_dir().join(format!("{vault}.vault"));
        let (old, new_) = (old.to_owned(), new.to_owned());
        // Prove the old passphrase before replacing anything.
        tokio::task::spawn_blocking(move || Vault::open::<Profile>(path, &old).map(|_| ()))
            .await?
            .map_err(|e| match e {
                VaultError::Decrypt => anyhow!("current passphrase is wrong"),
                e => e.into(),
            })?;
        let mut inner = self.inner.write().await;
        let ov = inner.vaults.get_mut(vault).ok_or_else(|| anyhow!("vault is locked"))?;
        let (profile, attachments, version, written) = (ov.profile.clone(), ov.attachments.clone(), ov.version, ov.written.clone());
        let vault_ref = &mut ov.vault;
        // Through the same lock as background saves, and counted as one: a
        // save that copied the old key earlier then sees it's out of date
        // and doesn't write the vault back under the old passphrase.
        tokio::task::block_in_place(|| {
            let mut on_disk = written.lock().unwrap();
            vault_ref.change_passphrase(&new_, &profile, &attachments)?;
            *on_disk = (*on_disk).max(version);
            anyhow::Ok(())
        })?;
        Ok(())
    }

    /// Makes an account an AI's (or a person's) again.
    pub async fn set_kind(&self, id: AccountId, kind: AccountKind) -> Result<()> {
        self.mutate_account(id, |r| r.kind = kind).await
    }

    pub async fn set_label(&self, id: AccountId, label: Option<String>) -> Result<()> {
        let label = label.filter(|l| !l.trim().is_empty());
        self.mutate_account(id, |r| r.label = label.clone()).await
    }

    pub async fn accounts(&self) -> Vec<AccountSummary> {
        let inner = self.inner.read().await;
        let mut v: Vec<_> = inner
            .live
            .values()
            .map(|a| AccountSummary {
                id: a.record.id,
                vault: a.vault.clone(),
                kind: a.record.kind,
                user_id: a.record.user_id.clone(),
                homeserver: a.record.homeserver.clone(),
                display_name: a
                    .record
                    .label
                    .clone()
                    .or_else(|| a.profile_name.clone())
                    .unwrap_or_else(|| a.record.user_id.clone()),
                avatar: a.avatar.clone(),
                profile_name: a.profile_name.clone(),
                position: a.record.position,
                tags: a.record.tags.clone(),
            })
            .collect();
        let opened = |v: &VaultId| inner.vaults.get(v).map_or(u64::MAX, |o| o.opened);
        v.sort_by(|a, b| {
            (opened(&a.vault), a.position)
                .cmp(&(opened(&b.vault), b.position))
                .then_with(|| a.display_name.cmp(&b.display_name))
                .then_with(|| a.id.cmp(&b.id))
        });
        v
    }

    /// Accounts carrying `tag` (all accounts when `tag` is `None`).
    pub async fn accounts_tagged(&self, tag: Option<&str>) -> Vec<AccountSummary> {
        let tag = tag.and_then(normalize_tag);
        self.accounts()
            .await
            .into_iter()
            .filter(|a| tag.as_ref().is_none_or(|t| a.tags.contains(t)))
            .collect()
    }

    /// Every tag in use across unlocked accounts.
    pub async fn all_tags(&self) -> BTreeSet<String> {
        self.inner.read().await.live.values().flat_map(|a| a.record.tags.iter().cloned()).collect()
    }

    /// The proxy account `id` connects through, if it has one.
    pub async fn proxy_of(&self, id: AccountId) -> Option<String> {
        self.inner.read().await.vaults.values().flat_map(|v| v.profile.accounts.iter()).find(|r| r.id == id).and_then(|r| r.proxy.clone())
    }

    pub async fn client(&self, id: AccountId) -> Option<Client> {
        self.inner.read().await.live.get(&id).map(|a| a.client.clone())
    }

    /// This device's keys for secure rooms (docs/SECURE_ROOMS.md), kept in
    /// the vault: loaded, and saved whenever they change (one save at a
    /// time, the newest winning).
    async fn load_secure_keys(&self, vault: &str, account: AccountId, client: &Client) {
        let key = format!("secure_keys:{account}");
        let saved: Option<String> = self.extra(vault, &key).await;
        let (save_tx, mut save_rx) = tokio::sync::watch::channel(None::<zeroize::Zeroizing<String>>);
        let mgr = self.clone();
        tokio::spawn(async move {
            while save_rx.changed().await.is_ok() {
                let Some(json) = save_rx.borrow_and_update().clone() else { continue };
                // The vault it's in now (an account can be moved to another).
                let vault = {
                    let inner = mgr.inner.read().await;
                    inner.vaults.iter().find(|(_, v)| v.profile.accounts.iter().any(|a| a.id == account)).map(|(k, _)| k.clone())
                };
                let Some(vault) = vault else { break };
                if let Err(e) = mgr.set_extra(&vault, &key, &*json).await {
                    tracing::warn!("couldn't save the secure rooms' keys: {e:#}");
                }
            }
        });
        let tx = self.events.clone();
        crate::secure::install(
            client,
            saved.as_deref(),
            move |json| {
                let _ = save_tx.send(Some(zeroize::Zeroizing::new(json.to_owned())));
            },
            move |room| {
                let _ = tx.send(ClientEvent::RoomKeys { account, rooms: vec![room.to_owned()] });
            },
        );
    }

    /// Reads typed data another crate keeps in a vault (see [`Profile::extras`]).
    pub async fn extra<T: serde::de::DeserializeOwned>(&self, vault: &str, key: &str) -> Option<T> {
        let inner = self.inner.read().await;
        let v = inner.vaults.get(vault)?.profile.extras.get(key)?.clone();
        serde_json::from_value(v).ok()
    }

    pub async fn set_extra<T: serde::Serialize>(&self, vault: &str, key: &str, value: &T) -> Result<()> {
        let v = serde_json::to_value(value)?;
        self.mutate_profile(vault, |p| {
            p.extras.insert(key.to_owned(), v);
        })
        .await
    }
}

struct Msg {
    body: String,
    is_text: bool,
    is_notice: bool,
    reply_to: Option<matrix_sdk::ruma::OwnedEventId>,
    media: Option<timeline::Media>,
    thread: Option<matrix_sdk::ruma::OwnedEventId>,
    pills: Vec<(String, String)>,
    shield: Option<timeline::Shield>,
    poll: Option<Box<crate::polls::Poll>>,
}

/// A message, as it comes in (or opened from a secure room's seal).
async fn on_message(tx: &broadcast::Sender<ClientEvent>, latest: &std::sync::Mutex<Latest>, account: AccountId, room: &Room, ev: OriginalSyncRoomMessageEvent, info: Option<&matrix_sdk::deserialized_responses::EncryptionInfo>) {
    if let matrix_sdk::ruma::events::room::message::MessageType::VerificationRequest(r) = &ev.content.msgtype {
        if room.own_user_id() == r.to && ev.sender != r.to {
            let _ = tx.send(ClientEvent::Verification {
                account,
                user: ev.sender.clone(),
                flow_id: ev.event_id.to_string(),
                state: crate::verify::VerifyState::Incoming { self_verification: false },
            });
        }
        return;
    }
    match timeline::parse(&ev.content) {
        timeline::Parsed::Edit { target, body } => {
            let _ = tx.send(ClientEvent::Edited { account, room_id: room.room_id().to_owned(), target, sender: ev.sender.clone(), body });
        }
        timeline::Parsed::New { body, is_text, reply_to, media, thread, pills } => {
            let is_notice = matches!(ev.content.msgtype, matrix_sdk::ruma::events::room::message::MessageType::Notice(_));
            let m = Msg { body, is_text, is_notice, reply_to, media, thread, pills, shield: timeline::shield(info), poll: None };
            publish(tx, latest, account, room, ev.event_id, &ev.sender, m, ev.origin_server_ts).await;
        }
    }
}

async fn on_sticker(tx: &broadcast::Sender<ClientEvent>, latest: &std::sync::Mutex<Latest>, account: AccountId, room: &Room, ev: matrix_sdk::ruma::events::sticker::OriginalSyncStickerEvent, info: Option<&matrix_sdk::deserialized_responses::EncryptionInfo>) {
    if let timeline::Parsed::New { body, is_text, reply_to, media, thread, pills } = timeline::parse_sticker(&ev.content) {
        let m = Msg { body, is_text, is_notice: false, reply_to, media, thread, pills, shield: timeline::shield(info), poll: None };
        publish(tx, latest, account, room, ev.event_id, &ev.sender, m, ev.origin_server_ts).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn publish(
    tx: &broadcast::Sender<ClientEvent>,
    latest: &std::sync::Mutex<Latest>,
    account: AccountId,
    room: &Room,
    event_id: matrix_sdk::ruma::OwnedEventId,
    sender: &UserId,
    msg: Msg,
    ts: matrix_sdk::ruma::MilliSecondsSinceUnixEpoch,
) {
    let Msg { body, is_text, is_notice, reply_to, media, thread, pills, shield, poll } = msg;
    let (sender_name, sender_avatar) = timeline::member_profile(room, sender).await;
    let item = HistoryItem {
        bot: is_notice,
        event_id: event_id.clone(),
        sender: sender.to_owned(),
        sender_name: sender_name.clone(),
        sender_avatar: sender_avatar.clone(),
        body: body.clone(),
        ts,
        reply_to: reply_to.clone(),
        media: media.clone(),
        edited: false,
        notice: false,
        member: None,
        thread: thread.clone(),
        pills: pills.clone(),
        shield,
        details: Vec::new(),
        dev_only: false,
        poll: poll.clone(),
    };
    {
        let mut l = latest.lock().unwrap();
        let key = (account, room.room_id().to_owned());
        if l.get(&key).is_none_or(|old| old.ts <= ts) {
            l.insert(key, item);
        }
    }
    let _ = tx.send(ClientEvent::Message {
        account,
        room_id: room.room_id().to_owned(),
        event_id,
        sender: sender.to_owned(),
        sender_name,
        sender_avatar,
        body,
        origin_server_ts: ts,
        is_text,
        is_notice,
        reply_to,
        media: media.map(Box::new),
        thread,
        pills,
        shield,
        poll,
    });
}

/// Rooms for `account`, newest activity first.
impl AccountManager {
    pub async fn rooms(&self, account: AccountId) -> Vec<timeline::RoomSummary> {
        let Some(c) = self.client(account).await else { return Vec::new() };
        let mut rooms = timeline::rooms(&c).await;
        let saved_order = self.room_order(account).await;
        let latest = self.latest.lock().unwrap();
        for r in &mut rooms {
            r.latest = latest.get(&(account, r.room_id.clone())).cloned();
        }
        drop(latest);
        // Dragged into an order: that order, with rooms it doesn't know yet
        // (just joined) on top.
        let order: HashMap<String, usize> = saved_order.into_iter().enumerate().map(|(i, id)| (id, i + 1)).collect();
        let place = |r: &timeline::RoomSummary| order.get(r.room_id.as_str()).copied().unwrap_or(0);
        // Each room's key worked out once (names lower-cased once each, not
        // twice per comparison).
        use std::cmp::Reverse;
        rooms.sort_by_cached_key(|r| (Reverse(r.invite), Reverse(r.pinned), place(r), Reverse(r.latest.as_ref().map(|l| l.ts)), r.name.to_lowercase()));
        rooms
    }

    /// Marks a room read up to its newest message. Uses a *private* read
    /// receipt: the unread count clears, but nobody else learns you read it.
    /// Except where everyone else in the room is someone you send read
    /// receipts to (a chat with one of them): they get a normal one.
    pub async fn mark_read(&self, account: AccountId, room_id: &OwnedRoomId) -> Result<()> {
        use matrix_sdk::ruma::api::client::receipt::create_receipt::v3::ReceiptType;
        use matrix_sdk::ruma::events::receipt::ReceiptThread;
        let c = self.client(account).await.ok_or_else(|| anyhow!("no such account"))?;
        let room = c.get_room(room_id).ok_or_else(|| anyhow!("no such room"))?;
        let latest = self.latest.lock().unwrap().get(&(account, room_id.clone())).map(|l| (l.event_id.clone(), u64::from(l.ts.get())));
        // Hidden events of the lock after the newest message are read too,
        // or the server keeps counting them as unread.
        let latest = match (latest, crate::secure::newest_hidden(&room)) {
            (Some(l), Some(h)) => Some(if h.1 > l.1 { h.0 } else { l.0 }),
            (l, h) => l.or(h).map(|x| x.0),
        };
        if let Some(ev) = latest {
            let to = self.inner.read().await.live.get(&account).map(|a| a.record.read_receipts_to.clone()).unwrap_or_default();
            let everyone = self.reads_to_everyone.load(std::sync::atomic::Ordering::Relaxed);
            let public = everyone || !to.is_empty() && {
                let me = c.user_id();
                let others: Vec<_> = room
                    .members_no_sync(matrix_sdk::RoomMemberships::ACTIVE)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|m| Some(m.user_id()) != me)
                    .collect();
                !others.is_empty() && others.iter().all(|m| to.contains(m.user_id().as_str()))
            };
            let kind = if public { ReceiptType::Read } else { ReceiptType::ReadPrivate };
            room.send_single_receipt(kind, ReceiptThread::Unthreaded, ev).await?;
        }
        if let Some(me) = c.user_id() {
            crate::unread::read(me, room_id);
        }
        if room.is_marked_unread() {
            room.set_unread_flag(false).await?;
        }
        Ok(())
    }

    /// Your people-accounts mark the AI accounts in the same vault verified,
    /// so the AI's messages don't show as unverified to you. Only that way
    /// round: a signature of someone else's identity stays private to the
    /// signer's own server, but an AI signing several people-accounts would
    /// put them all on the AI's server, showing they share an owner. Two
    /// people-accounts never do either: that would tie alts together. Nor do
    /// accounts in different vaults: a cross-signing signature is uploaded
    /// to the server (and the other account's id lands in this one's key
    /// store), so an AI in the main vault vouching for an account in a
    /// hidden vault would link the two and record the hidden one's address
    /// outside its vault.
    pub async fn vouch_own(&self) {
        let live: Vec<(AccountKind, VaultId, Client)> =
            self.inner.read().await.live.values().map(|l| (l.record.kind, l.vault.clone(), l.client.clone())).collect();
        let shape: Vec<(AccountKind, &str)> = live.iter().map(|(k, v, _)| (*k, v.as_str())).collect();
        for (i, j) in vouch_pairs(&shape) {
            let Some(other) = live[j].2.user_id() else { continue };
            if let Err(e) = crate::verify::vouch(&live[i].2, other).await {
                tracing::debug!("couldn't vouch for {other}: {e:#}");
            }
        }
    }

    /// Unlocks server-side key backup so older encrypted messages can be read.
    pub async fn recover(&self, account: AccountId, recovery_key: &str) -> Result<()> {
        let c = self.client(account).await.ok_or_else(|| anyhow!("no such account"))?;
        c.encryption().recovery().recover(recovery_key.trim()).await.map_err(|e| {
            // The SDK's word for a key that isn't this account's current one.
            if format!("{e:?}").contains("MacError") {
                anyhow!("that isn't this account's current recovery key (one kept from before a reset stops working). Make a new one on a session that's verified: Settings → the account → Recovery key → Make a new recovery key")
            } else {
                e.into()
            }
        })?;
        // The post-quantum identity is in secret storage too.
        if let Err(e) = crate::secure::adopt_identity(&c, recovery_key).await {
            tracing::warn!("couldn't take this account's post-quantum identity: {e:#}");
        }
        crate::verify::sign_own_session(&c).await
    }

    /// Fetches the newest messages of rooms with no preview yet (right after
    /// an unlock nothing has arrived live), a few rooms at a time.
    pub async fn fill_previews(&self, account: AccountId) {
        use futures_util::StreamExt;
        let Some(c) = self.client(account).await else { return };
        let missing: Vec<_> = {
            let latest = self.latest.lock().unwrap();
            c.joined_rooms().into_iter().filter(|r| !latest.contains_key(&(account, r.room_id().to_owned()))).collect()
        };
        futures_util::stream::iter(missing)
            .for_each_concurrent(4, |room| async move {
                if let Ok(page) = timeline::history(&room, None, 5).await {
                    self.note_history(account, &room.room_id().to_owned(), &page.items);
                }
            })
            .await;
    }

    /// Remembers the newest message from a history fetch, so previews work
    /// for rooms that were quiet since the last sync.
    pub fn note_history(&self, account: AccountId, room: &OwnedRoomId, items: &[HistoryItem]) {
        if let Some(last) = items.iter().rev().find(|i| !i.notice) {
            let mut l = self.latest.lock().unwrap();
            let key = (account, room.clone());
            if l.get(&key).is_none_or(|old| old.ts <= last.ts) {
                l.insert(key, last.clone());
            }
        }
    }
}

/// A random wait of up to `max_ms` milliseconds.
fn jitter(max_ms: u64) -> std::time::Duration {
    let n = u64::from_str_radix(&random_secret()[..8], 16).unwrap_or(0);
    std::time::Duration::from_millis(n % max_ms.max(1))
}

/// A proxy address as it's used: `socks5://` becomes `socks5h://`, so host
/// names (the homeserver's, every site's) are looked up by the proxy, not
/// by this computer's resolver, which would tell the network (and the DNS
/// server) every host an account behind Tor talks to.
pub fn proxy_url(p: &str) -> String {
    let p = p.trim();
    match p.get(..9) {
        Some(head) if head.eq_ignore_ascii_case("socks5://") => format!("socks5h://{}", &p[9..]),
        // Likewise socks4a: names resolved by the proxy, not locally.
        Some(head) if head.eq_ignore_ascii_case("socks4://") => format!("socks4a://{}", &p[9..]),
        _ => p.to_owned(),
    }
}

/// No answer at all (refused, timed out, no route, TLS failed), as opposed
/// to the server answering with an error.
fn unreachable(e: &matrix_sdk::Error) -> bool {
    matches!(e, matrix_sdk::Error::Http(h) if matches!(**h, matrix_sdk::HttpError::Reqwest(_)))
}

/// Where `record`'s server says its client API lives now (from
/// `/.well-known/matrix/client`), faster first, or `None` if it doesn't say
/// in time.
async fn discover(record: &AccountRecord) -> Option<Vec<String>> {
    let server = record.user_id.split_once(':')?.1;
    well_known_all(&format!("{}://{server}", crate::rooms::scheme_for(server)), record.circuit().as_deref()).await
}

/// The client API addresses `origin` names (see [`crate::well_known`]),
/// asked through `proxy` if given, within six seconds.
async fn well_known_all(origin: &str, proxy: Option<&str>) -> Option<Vec<String>> {
    let mut http = crate::tls::http_builder().timeout(std::time::Duration::from_secs(6));
    if let Some(p) = proxy {
        http = http.proxy(reqwest::Proxy::all(p).ok()?);
    }
    crate::well_known::addresses(&http.build().ok()?, origin).await
}

/// The client API address `origin` names for every app (`m.homeserver`).
async fn well_known(origin: &str, proxy: Option<&str>) -> Option<String> {
    well_known_all(origin, proxy).await?.pop()
}

/// The client API address for a server typed at sign-in: what its
/// `/.well-known/matrix/client` names, or else the server itself. Many
/// servers have no such file, or one that isn't quite right; the sign-in
/// that follows says so if the address turns out wrong.
async fn resolve_homeserver(typed: &str, proxy: Option<&str>) -> String {
    let typed = typed.trim().trim_end_matches('/');
    let origin = if typed.contains("://") { typed.to_owned() } else { format!("{}://{typed}", crate::rooms::scheme_for(typed)) };
    well_known(&origin, proxy).await.unwrap_or(origin)
}

/// What each account's media cache may hold unless set otherwise: 400 MB.
pub const DEFAULT_MEDIA_CACHE: u64 = 400 * 1024 * 1024;

/// Holds `client`'s media cache to `bytes` (files over a fifth of it, or
/// over 50 MB, aren't kept), dropping the oldest at once if it's over.
async fn apply_media_cache(client: &Client, bytes: u64) {
    use matrix_sdk_base::media::store::MediaRetentionPolicy;
    let policy = MediaRetentionPolicy::new().with_max_cache_size(Some(bytes)).with_max_file_size(Some((bytes / 5).min(50 * 1024 * 1024)));
    if let Err(e) = client.media().set_media_retention_policy(policy).await {
        tracing::warn!("couldn't set the media cache limit: {e}");
        return;
    }
    if let Err(e) = client.media().clean().await {
        tracing::debug!("couldn't trim the media cache: {e}");
    }
}

fn random_byte() -> u8 {
    let mut b = [0u8; 1];
    let _ = getrandom::fill(&mut b);
    b[0]
}

/// Aborts a task when dropped (so it ends with the task that owns it).
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Which accounts vouch for which (indexes into `accounts`: kind and vault):
/// a people-account for an AI in the same vault. Never an AI for anyone
/// (its server would hold signatures of all your accounts), never two
/// people-accounts, never across vaults.
fn vouch_pairs(accounts: &[(AccountKind, &str)]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for (i, (ka, va)) in accounts.iter().enumerate() {
        for (j, (kb, vb)) in accounts.iter().enumerate() {
            if i != j && va == vb && *ka == AccountKind::Human && *kb == AccountKind::Agent {
                out.push((i, j));
            }
        }
    }
    out
}

#[cfg(test)]
mod vouch_tests {
    use super::*;

    #[test]
    fn socks_proxies_look_names_up_through_the_proxy() {
        assert_eq!(proxy_url("socks5://127.0.0.1:9050"), "socks5h://127.0.0.1:9050");
        assert_eq!(proxy_url(" SOCKS5://h:1 "), "socks5h://h:1");
        assert_eq!(proxy_url("socks5h://h:1"), "socks5h://h:1");
        assert_eq!(proxy_url("socks4://h:1"), "socks4a://h:1");
        assert_eq!(proxy_url("http://h:8080"), "http://h:8080");
    }

    #[test]
    fn vouching_stays_inside_a_vault() {
        use AccountKind::{Agent, Human};
        // main: a person and an AI; hidden: an alt and its own AI.
        let accounts = [(Human, "main"), (Agent, "main"), (Human, "hidden"), (Agent, "hidden")];
        let pairs = vouch_pairs(&accounts);
        assert_eq!(pairs, vec![(0, 1), (2, 3)]);
        // An AI never signs anyone: with two people in its vault, its
        // server would see both.
        let pairs = vouch_pairs(&[(Agent, "main"), (Human, "main"), (Human, "main")]);
        assert_eq!(pairs, vec![(1, 0), (2, 0)]);
        // Two people never, even in one vault.
        assert!(vouch_pairs(&[(Human, "main"), (Human, "main")]).is_empty());
    }
}

/// A call event's sender, what it says, and when (see [`crate::calls`]).
fn call_event(raw: &matrix_sdk::ruma::serde::Raw<matrix_sdk::ruma::events::AnySyncTimelineEvent>) -> Option<(matrix_sdk::ruma::OwnedUserId, crate::calls::Said, matrix_sdk::ruma::MilliSecondsSinceUnixEpoch)> {
    let kind = raw.get_field::<String>("type").ok().flatten()?;
    if !crate::calls::is_call_event(&kind) {
        return None;
    }
    let sender = raw.get_field("sender").ok().flatten()?;
    let ts = raw.get_field("origin_server_ts").ok().flatten()?;
    let content = raw.get_field::<serde_json::Value>("content").ok().flatten()?;
    Some((sender, crate::calls::parse(&kind, &content)?, ts))
}
