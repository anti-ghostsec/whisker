//! Fetches files for matrix-sdk, with time limits and fallbacks.
//!
//! In order, until one gives the file:
//! 1. the account's server, logged in (`/_matrix/client/v1/media/…`);
//! 2. the account's server, the older address (`/_matrix/media/v3/…`);
//! 3. only when turned on ([`set_ask_file_servers`]): the file's own server,
//!    the older address, without the login. Some servers don't answer other
//!    servers' newer media requests ("Remote media not found …
//!    M_UNRECOGNIZED"), so the account's server can't get the file, though
//!    the file's server still gives it out the old way. Off by default: that
//!    server then sees your IP address (unless the account uses a proxy) and
//!    which file you opened.
//! 4. only when turned on ([`set_ask_room_servers`]): a few other servers in
//!    the room the file was posted in, the older address, without the login,
//!    asking only for copies they already keep (`allow_remote=false`). When
//!    a server shuts down its files are gone from it, but a server whose
//!    users opened them keeps a copy, and some still give those out. Tried:
//!    the two with the most members in the room (likeliest to have opened
//!    it), then two others at random; never the account's server or the
//!    file's own. Off by default: each one asked sees your IP address
//!    (unless the account uses a proxy) and which file you wanted. The room
//!    comes from [`in_room`].
//!
//! The SDK's own fetcher retries a failing server for up to 15 minutes, with
//! no time limit on a stalled download, so a few slow previews held up all
//! the others. Here a request waits at most [`ANSWER`] for an answer and
//! [`STALL`] between pieces, and is retried once.

use matrix_sdk::media::{MediaFetcher, MediaFormat, MediaRequestParameters};
use matrix_sdk::ruma::events::room::MediaSource;
use matrix_sdk::ruma::{MxcUri, OwnedMxcUri, OwnedRoomId, OwnedServerName, ServerName};
use matrix_sdk::{BoxFuture, Client};
use std::collections::HashMap;
use std::io::Read;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Longest wait for a server to start answering.
const ANSWER: Duration = Duration::from_secs(30);
/// A download someone asked for and is watching (saving or playing a file,
/// see [`with_progress`]) waits as long as it takes: a server with a big
/// file from another server first fetches all of it, and only then starts
/// answering (minutes, for hundreds of MB). It can be cancelled instead.
const ANSWER_ASKED: Duration = Duration::from_secs(365 * 24 * 60 * 60);
/// Longest wait between two pieces of a file.
const STALL: Duration = Duration::from_secs(30);
/// Longest a whole download may take.
const WHOLE: Duration = Duration::from_secs(365 * 24 * 60 * 60);
/// Biggest file taken in memory.
const MAX_BYTES: usize = 2 * 1024 * 1024 * 1024;

static ASK_FILE_SERVERS: AtomicBool = AtomicBool::new(false);
static ASK_ROOM_SERVERS: AtomicBool = AtomicBool::new(false);

/// How many of the room's other servers are asked for a copy.
const ROOM_TRIES: usize = 4;
/// After the room's servers had no copy of a file, how long before they're
/// asked again (previews retry on their own).
const ROOM_AGAIN: Duration = Duration::from_secs(600);

tokio::task_local! {
    static ROOM: OwnedRoomId;
    static PROGRESS: std::sync::Arc<Progress>;
    /// Where a file being saved goes as it comes, instead of memory.
    static SPOOL: std::path::PathBuf;
}

/// Where a download's bytes go: memory, or a file on disk (a file being
/// saved, which may be bigger than memory allows).
enum Sink {
    Memory(Vec<u8>),
    Disk(tokio::fs::File, u64),
}

impl Sink {
    async fn new(whole: Option<u64>) -> Result<Sink, Failed> {
        match SPOOL.try_with(Clone::clone) {
            Ok(path) => {
                let f = tokio::fs::File::create(&path).await.map_err(|e| Failed::Refused(format!("can't write the file: {e}")))?;
                Ok(Sink::Disk(f, 0))
            }
            Err(_) => Ok(Sink::Memory(Vec::with_capacity(whole.unwrap_or(0).min(MAX_BYTES as u64) as usize))),
        }
    }

    fn len(&self) -> u64 {
        match self {
            Sink::Memory(v) => v.len() as u64,
            Sink::Disk(_, n) => *n,
        }
    }

    async fn push(&mut self, chunk: &[u8]) -> Result<(), Failed> {
        use tokio::io::AsyncWriteExt;
        match self {
            Sink::Memory(v) => {
                if v.len() + chunk.len() > MAX_BYTES {
                    return Err(Failed::Refused("the file is too big to open in memory; save it instead".into()));
                }
                v.extend_from_slice(chunk);
            }
            Sink::Disk(f, n) => {
                f.write_all(chunk).await.map_err(|e| Failed::Refused(format!("can't write the file: {e}")))?;
                *n += chunk.len() as u64;
            }
        }
        Ok(())
    }

    async fn clear(&mut self) -> Result<(), Failed> {
        use tokio::io::AsyncSeekExt;
        match self {
            Sink::Memory(v) => v.clear(),
            Sink::Disk(f, n) => {
                f.set_len(0).await.and(f.seek(std::io::SeekFrom::Start(0)).await.map(drop)).map_err(|e| Failed::Refused(format!("can't write the file: {e}")))?;
                *n = 0;
            }
        }
        Ok(())
    }

    /// What came: the bytes, or nothing for a file on disk (it's there).
    async fn finish(self) -> Result<Vec<u8>, Failed> {
        use tokio::io::AsyncWriteExt;
        match self {
            Sink::Memory(v) => Ok(v),
            Sink::Disk(mut f, _) => {
                f.flush().await.and(f.sync_all().await).map_err(|e| Failed::Refused(format!("can't write the file: {e}")))?;
                Ok(Vec::new())
            }
        }
    }
}

/// Saves the file `source` points to at `to`, decrypted, without holding
/// it in memory (a file of any size the server took): it comes to a
/// partial file next to `to` first, then is decrypted from there, checked
/// against the hash it was sent with. Nothing is left at `to` if it fails.
/// Not cached. Fetched as [`WithFallback`] would, for `room`.
pub async fn save_to(client: &Client, room: OwnedRoomId, source: &MediaSource, to: &std::path::Path) -> anyhow::Result<()> {
    use anyhow::Context;
    let part = {
        let mut name = to.file_name().map(|n| n.to_os_string()).unwrap_or_default();
        name.push(".part");
        to.with_file_name(name)
    };
    let uri = match source {
        MediaSource::Plain(u) => u.clone(),
        MediaSource::Encrypted(f) => f.url.clone(),
    };
    let fetcher = WithFallback::default();
    let got = ROOM.scope(room, SPOOL.scope(part.clone(), fetcher.fetch(client, &uri, &MediaFormat::File))).await;
    if let Err(e) = got {
        let _ = tokio::fs::remove_file(&part).await;
        anyhow::bail!("{e}");
    }
    match source {
        MediaSource::Plain(_) => tokio::fs::rename(&part, to).await.context("can't put the file in place")?,
        MediaSource::Encrypted(file) => {
            let info = file.as_ref().clone().into();
            let (from, out) = (part.clone(), to.to_owned());
            let r = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                let mut reader = std::io::BufReader::new(std::fs::File::open(&from)?);
                let mut dec = matrix_sdk_base::crypto::AttachmentDecryptor::new(&mut reader, info).map_err(|e| anyhow::anyhow!("{e}"))?;
                let mut w = std::io::BufWriter::new(std::fs::File::create(&out)?);
                std::io::copy(&mut dec, &mut w).context("the file didn't decrypt (it may have been changed on the server)")?;
                use std::io::Write;
                w.flush()?;
                w.get_ref().sync_all()?;
                Ok(())
            })
            .await
            .context("decrypting stopped")?;
            let _ = tokio::fs::remove_file(&part).await;
            if let Err(e) = r {
                let _ = tokio::fs::remove_file(to).await;
                return Err(e);
            }
        }
    }
    Ok(())
}

/// How far a download has come (see [`with_progress`]).
#[derive(Debug, Default)]
pub struct Progress {
    got: std::sync::atomic::AtomicU64,
    total: std::sync::atomic::AtomicU64,
}

impl Progress {
    /// Percent done, once the server has said how big the file is.
    pub fn percent(&self) -> Option<u8> {
        let total = self.total.load(Ordering::Relaxed);
        (total > 0).then(|| (self.got.load(Ordering::Relaxed).min(total) * 100 / total) as u8)
    }
}

/// Runs `f`, keeping `progress` up to date with the file it downloads.
pub async fn with_progress<F: std::future::Future>(progress: std::sync::Arc<Progress>, f: F) -> F::Output {
    PROGRESS.scope(progress, f).await
}

/// Runs `f` with `room` as the room whose files it fetches, so a file whose
/// server is gone can be asked of the room's other servers.
pub async fn in_room<F: std::future::Future>(room: OwnedRoomId, f: F) -> F::Output {
    ROOM.scope(room, f).await
}

/// Whether files nobody else can give are asked of other servers in their
/// room (see the module docs).
pub fn set_ask_room_servers(on: bool) {
    ASK_ROOM_SERVERS.store(on, Ordering::Relaxed);
}

/// Whether files the account's server can't get are asked of their own
/// server directly (see the module docs).
pub fn set_ask_file_servers(on: bool) {
    ASK_FILE_SERVERS.store(on, Ordering::Relaxed);
}

/// Whether other servers may be asked directly at all (the same setting:
/// a room directory your server can't list is asked of its server too).
pub fn asks_other_servers() -> bool {
    ASK_FILE_SERVERS.load(Ordering::Relaxed)
}

#[derive(Debug, Default)]
pub struct WithFallback {
    /// For tests: overrides [`set_ask_file_servers`].
    ask_file_servers: Option<bool>,
    /// For tests: overrides [`set_ask_room_servers`].
    ask_room_servers: Option<bool>,
    /// For tests: the room's other servers, instead of reading its members.
    room_servers: Option<Vec<OwnedServerName>>,
    /// Files the room's servers had no copy of, and when they were asked.
    no_copy: Mutex<HashMap<(OwnedMxcUri, bool), Instant>>,
    /// Where each file server answers client requests (from its
    /// `.well-known/matrix/client`); `None`: it can't be reached that way.
    origins: Mutex<HashMap<OwnedServerName, Option<reqwest::Url>>>,
}

impl MediaFetcher for WithFallback {
    fn fetch_media_content<'a>(&'a self, client: &'a Client, request: &'a MediaRequestParameters) -> BoxFuture<'a, Result<Vec<u8>, matrix_sdk::Error>> {
        Box::pin(async move {
            let uri = match &request.source {
                MediaSource::Plain(u) => u,
                MediaSource::Encrypted(f) => &f.url,
            };
            let data = self
                .fetch(client, uri, &request.format)
                .await
                .map_err(|e| {
                    let said = match e {
                        // Down, restarting or still fetching it: not tried
                        // again and again here, just said plainly.
                        Failed::Unreachable(s) | Failed::ServerError(s) => format!("this file isn't available right now ({s})"),
                        e => e.to_string(),
                    };
                    matrix_sdk::Error::UnknownError(said.into())
                })?;
            match &request.source {
                MediaSource::Plain(_) => Ok(data),
                MediaSource::Encrypted(file) => {
                    let mut cursor = std::io::Cursor::new(data);
                    let mut reader = matrix_sdk_base::crypto::AttachmentDecryptor::new(
                        &mut cursor,
                        file.as_ref().clone().into(),
                    )?;
                    let mut out = Vec::new();
                    reader.read_to_end(&mut out)?;
                    Ok(out)
                }
            }
        })
    }
}

/// Why a try didn't give the file.
#[derive(Debug)]
enum Failed {
    /// The server answered no (it's up, it just won't give this file there).
    Refused(String),
    /// No usable answer (offline, too slow, broken connection).
    Unreachable(String),
    /// The server answered, but with an error of its own (5xx); a server
    /// says this when it couldn't reach the file's server, too.
    ServerError(String),
    /// Rate limited: try again after this long. Never leaves [`get`].
    Busy(String, Duration),
}

/// The server said the file is too large for this ("M_TOO_LARGE", 413).
fn too_large(e: &Failed) -> bool {
    // Synapse says it with a 502 when another server's file is bigger than
    // it takes.
    matches!(e, Failed::Refused(s) | Failed::ServerError(s) if s.contains("M_TOO_LARGE") || s.starts_with("[413 "))
}

/// Whether a download failed because the server won't handle a file that
/// big this way (a preview of a huge picture, say): there's no preview to
/// have, and asking again won't give one.
pub fn is_too_large(e: &dyn std::fmt::Display) -> bool {
    let s = e.to_string();
    s.contains("M_TOO_LARGE") || s.contains("[413 ")
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failed::Refused(s) | Failed::Unreachable(s) | Failed::ServerError(s) | Failed::Busy(s, _) => f.write_str(s),
        }
    }
}

impl WithFallback {
    /// For tests: where `server`'s files can be fetched from.
    #[cfg(test)]
    fn set_origin(&self, server: &str, base: reqwest::Url) {
        self.origins
            .lock()
            .unwrap()
            .insert(server.try_into().unwrap(), Some(base));
    }

    fn asks_room_servers(&self) -> bool {
        self.ask_room_servers
            .unwrap_or_else(|| ASK_ROOM_SERVERS.load(Ordering::Relaxed))
    }

    fn asks_file_servers(&self) -> bool {
        self.ask_file_servers
            .unwrap_or_else(|| ASK_FILE_SERVERS.load(Ordering::Relaxed))
    }

    async fn fetch(
        &self,
        client: &Client,
        uri: &MxcUri,
        format: &MediaFormat,
    ) -> Result<Vec<u8>, Failed> {
        let (Ok(server), Ok(id)) = (uri.server_name(), uri.media_id()) else {
            return Err(Failed::Refused(format!("{uri} isn't a file address")));
        };
        let tail = match format {
            MediaFormat::File => format!("download/{server}/{id}"),
            MediaFormat::Thumbnail(s) => format!(
                "thumbnail/{server}/{id}?width={}&height={}&method={}&animated={}",
                s.width,
                s.height,
                s.method.as_str(),
                s.animated
            ),
        };
        let home = client.homeserver();
        let token = client.access_token();
        let mut first = None;
        let at = |base: &reqwest::Url, path: String| {
            base.join(&path).map_err(|e| Failed::Refused(e.to_string()))
        };
        if let Some(t) = token.as_deref() {
            match get(
                client,
                at(&home, format!("_matrix/client/v1/media/{tail}"))?,
                Some(t),
            )
            .await
            {
                Ok(d) => return Ok(d),
                Err(e @ Failed::Unreachable(_)) => return Err(e),
                // Too big for the server to make a preview of: asking
                // elsewhere won't change that.
                Err(e) if too_large(&e) && !matches!(format, MediaFormat::File) => return Err(e),
                // A whole file too big for it: servers (Synapse) won't pass
                // on another server's files bigger than they'd take as an
                // upload, so no app gets it through them. Its own server
                // may still give it out.
                Err(e) if too_large(&e) => return self.too_large_file(client, uri, server, &home, &tail, e).await,
                Err(e) => first = Some(e),
            }
        }
        match get(client, at(&home, format!("_matrix/media/v3/{tail}"))?, None).await {
            Ok(d) => return Ok(d),
            Err(e @ Failed::Unreachable(_)) => return Err(first.unwrap_or(e)),
            Err(e) => {
                first.get_or_insert(e);
            }
        }
        let first = first.expect("set above");
        let sep = if tail.contains('?') { '&' } else { '?' };
        let cached = format!("_matrix/media/v3/{tail}{sep}allow_remote=false");
        // The file's own server, if allowed and not the one we just asked.
        if self.asks_file_servers() && home.host_str() != Some(server.as_str())
            && let Some(base) = self.origin(client, server).await
            && base.origin() != home.origin()
        {
            match get(client, at(&base, cached.clone())?, None).await {
                Ok(d) => {
                    tracing::debug!("{}: fetched from its own server, as the account's server couldn't ({first})", crate::short(&uri));
                    return Ok(d);
                }
                Err(again) => tracing::debug!("{}: its own server didn't give it either: {again}", crate::short(&uri)),
            }
        }
        if !self.asks_room_servers() {
            return Err(first);
        }
        let key = (uri.to_owned(), matches!(format, MediaFormat::File));
        if self.no_copy.lock().unwrap().get(&key).is_some_and(|t| t.elapsed() < ROOM_AGAIN) {
            return Err(first);
        }
        for other in self.room_servers(client, server).await {
            let Some(base) = self.origin(client, &other).await else { continue };
            if base.origin() == home.origin() {
                continue;
            }
            // One try each: a server without a copy says so at once, and a
            // dead one shouldn't hold up the rest.
            match get_once(client, &at(&base, cached.clone())?, None).await {
                Ok(d) => {
                    tracing::debug!("{}: fetched a copy from {other}, as the account's server couldn't ({first})", crate::short(&uri));
                    return Ok(d);
                }
                Err(e) => tracing::debug!("{}: {other} had no copy: {e}", crate::short(&uri)),
            }
        }
        let mut no_copy = self.no_copy.lock().unwrap();
        if no_copy.len() > 2000 {
            no_copy.retain(|_, t| t.elapsed() < ROOM_AGAIN);
        }
        no_copy.insert(key, Instant::now());
        Err(first)
    }

    /// The account's server won't give a file this big: its own server is
    /// asked, if allowed; otherwise the error says what would get it.
    async fn too_large_file(&self, client: &Client, uri: &MxcUri, server: &ServerName, home: &reqwest::Url, tail: &str, e: Failed) -> Result<Vec<u8>, Failed> {
        if home.host_str() == Some(server.as_str()) {
            return Err(e);
        }
        if !self.asks_file_servers() {
            return Err(Failed::Refused(format!(
                "{e} (your server won't pass on files this big from {server}; turning on \"Ask a file's own server\" in Settings lets Whisker fetch it from {server} itself)"
            )));
        }
        let Some(base) = self.origin(client, server).await.filter(|b| b.origin() != home.origin()) else {
            return Err(Failed::Refused(format!("{e} (your server won't pass on files this big, and {server} couldn't be found)")));
        };
        let url = base.join(&format!("_matrix/media/v3/{tail}?allow_remote=false")).map_err(|x| Failed::Refused(x.to_string()))?;
        match get(client, url, None).await {
            Ok(d) => {
                tracing::debug!("{}: fetched from its own server, as the account's server won't pass on files this big", crate::short(&uri));
                Ok(d)
            }
            Err(again) => Err(Failed::Refused(format!("{e} (your server won't pass on files this big, and {server} didn't give it either: {again})"))),
        }
    }

    /// Other servers in the room the file is being fetched for (see
    /// [`in_room`]), to ask for a copy: the two with the most members there,
    /// then others at random. Never the account's server or `file_server`.
    async fn room_servers(&self, client: &Client, file_server: &ServerName) -> Vec<OwnedServerName> {
        if let Some(s) = &self.room_servers {
            return s.clone();
        }
        let Some(room) = ROOM.try_with(Clone::clone).ok().and_then(|r| client.get_room(&r)) else {
            return Vec::new();
        };
        let Ok(members) = room.members_no_sync(matrix_sdk::RoomMemberships::JOIN).await else {
            return Vec::new();
        };
        let own = client.user_id().map(|u| u.server_name().to_owned());
        let mut counts: HashMap<OwnedServerName, usize> = HashMap::new();
        for m in &members {
            let s = m.user_id().server_name();
            if s != file_server && own.as_deref() != Some(s) {
                *counts.entry(s.to_owned()).or_default() += 1;
            }
        }
        pick_servers(counts.into_iter().collect())
    }

    /// Where `server` answers client requests, asked once.
    async fn origin(
        &self,
        client: &Client,
        server: &matrix_sdk::ruma::ServerName,
    ) -> Option<reqwest::Url> {
        if let Some(known) = self.origins.lock().unwrap().get(server) {
            return known.clone();
        }
        let fallback = reqwest::Url::parse(&format!("https://{server}/")).ok();
        let found = async {
            let url = format!("https://{server}/.well-known/matrix/client");
            let res = tokio::time::timeout(
                Duration::from_secs(10),
                client.http_client().get(url).send(),
            )
            .await
            .ok()?
            .ok()?;
            if !res.status().is_success() {
                return None;
            }
            let body: serde_json::Value = tokio::time::timeout(Duration::from_secs(10), res.json())
                .await
                .ok()?
                .ok()?;
            let base = body.get("m.homeserver")?.get("base_url")?.as_str()?;
            let mut url = reqwest::Url::parse(base.trim())
                .ok()
                .filter(|u| u.scheme() == "https" && u.host_str().is_some())?;
            if !url.path().ends_with('/') {
                url.set_path(&format!("{}/", url.path()));
            }
            Some(url)
        }
        .await
        .or(fallback);
        self.origins
            .lock()
            .unwrap()
            .insert(server.to_owned(), found.clone());
        found
    }
}

/// From servers and how many room members each has: the two biggest, then
/// [`ROOM_TRIES`] in all, the rest picked at random.
fn pick_servers(mut counts: Vec<(OwnedServerName, usize)>) -> Vec<OwnedServerName> {
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut rest = counts.split_off(counts.len().min(2));
    let mut out: Vec<_> = counts.into_iter().map(|(s, _)| s).collect();
    while out.len() < ROOM_TRIES && !rest.is_empty() {
        let mut b = [0u8; 4];
        let i = if getrandom::fill(&mut b).is_ok() { u32::from_le_bytes(b) as usize % rest.len() } else { 0 };
        out.push(rest.swap_remove(i).0);
    }
    out
}

/// How long a watched download waits before its one more try.
const AGAIN_ASKED: Duration = Duration::from_secs(30);
/// Longest wait a rate-limited request does before trying again.
const MAX_WAIT: Duration = Duration::from_secs(20);

/// One GET of a whole file, retried when the server is busy or the
/// connection breaks: once, or (rate limited) up to three times, waiting as
/// long as the server asks.
async fn get(client: &Client, url: reqwest::Url, token: Option<&str>) -> Result<Vec<u8>, Failed> {
    let mut tries = 0;
    loop {
        tries += 1;
        match get_once(client, &url, token).await {
            Err(Failed::Unreachable(e) | Failed::ServerError(e)) if tries < 2 => {
                // A file someone is waiting on (a big one, often) gives a
                // struggling server half a minute first; a preview, a moment.
                let wait = if PROGRESS.try_with(|_| ()).is_ok() { AGAIN_ASKED } else { Duration::from_secs(2) };
                tracing::debug!("{}: {e}; trying again in {wait:?}", crate::short(url.path()));
                tokio::time::sleep(wait).await;
            }
            Err(Failed::Busy(e, wait)) if tries < 4 => {
                tracing::debug!("{}: {e}; trying again in {wait:?}", crate::short(url.path()));
                tokio::time::sleep(wait.min(MAX_WAIT)).await;
            }
            Err(Failed::Busy(e, _)) => return Err(Failed::Unreachable(e)),
            other => return other,
        }
    }
}

async fn get_once(
    client: &Client,
    url: &reqwest::Url,
    token: Option<&str>,
) -> Result<Vec<u8>, Failed> {
    // The SDK's connection gives every request 30 seconds in all, which cut
    // off any file that took longer (videos: "error decoding response
    // body"). The waits below already catch a dead or stalled server.
    let mut req = client.http_client().get(url.clone()).timeout(WHOLE);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let answer = if PROGRESS.try_with(|_| ()).is_ok() { ANSWER_ASKED } else { ANSWER };
    let mut res = match tokio::time::timeout(answer, req.send()).await {
        Err(_) => {
            return Err(Failed::Unreachable(
                "the server took too long to answer".into(),
            ));
        }
        Ok(Err(e)) => {
            return Err(Failed::Unreachable(format!(
                "the server didn't answer: {e}"
            )));
        }
        Ok(Ok(r)) => r,
    };
    let status = res.status();
    if !status.is_success() {
        let header_wait = res
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()?.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        let body = tokio::time::timeout(Duration::from_secs(10), res.text())
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        let said = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .map(|v| {
                format!(
                    "{} {}",
                    v["errcode"].as_str().unwrap_or(""),
                    v["error"].as_str().unwrap_or("")
                )
                .trim()
                .to_owned()
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| status.canonical_reason().unwrap_or("").to_owned());
        let what = format!("[{} / {said}]", status.as_u16());
        if status.as_u16() == 429 {
            let asked = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v["retry_after_ms"].as_u64())
                .map(Duration::from_millis);
            return Err(Failed::Busy(
                what,
                asked.or(header_wait).unwrap_or(Duration::from_secs(3)),
            ));
        }
        // Busy: worth one more try. Anything else is a no.
        return Err(
            if status.is_server_error() && !body.contains("M_UNRECOGNIZED") {
                Failed::ServerError(what)
            } else {
                Failed::Refused(what)
            },
        );
    }
    let whole = res.content_length();
    let mut out = Sink::new(whole).await?;
    let progress = PROGRESS.try_with(Clone::clone).ok();
    if let Some(p) = &progress {
        p.got.store(0, Ordering::Relaxed);
        p.total.store(whole.unwrap_or(0), Ordering::Relaxed);
    }
    let mut resumed = 0;
    // Where the last carry-on started: one that brought more counts as a
    // fresh start (a server may send a big file a part at a time, each
    // part answering a carry-on), not as another try.
    let mut resumed_at = 0;
    loop {
        let broke = match tokio::time::timeout(STALL, res.chunk()).await {
            Err(_) => "the download stalled".to_owned(),
            Ok(Err(e)) => format!("the download broke off: {}", with_causes(&e)),
            // Ended early without saying why (a proxy in between cut it).
            Ok(Ok(None)) if whole.is_some_and(|w| out.len() < w) => "the download ended early".to_owned(),
            Ok(Ok(None)) => return out.finish().await,
            Ok(Ok(Some(chunk))) => {
                out.push(&chunk).await?;
                if let Some(p) = &progress {
                    p.got.store(out.len(), Ordering::Relaxed);
                }
                continue;
            }
        };
        // A long download (a video) that breaks partway carries on from
        // where it got to, or from the start if the server can't do that,
        // rather than failing.
        if out.len() > resumed_at {
            resumed = 0;
        }
        if out.len() == 0 || resumed >= RESUMES {
            return Err(Failed::Unreachable(broke));
        }
        resumed += 1;
        resumed_at = out.len();
        tracing::debug!("{}: {broke} after {} bytes; carrying on", crate::short(url.path()), out.len());
        let mut again = client.http_client().get(url.clone()).timeout(WHOLE).header(reqwest::header::RANGE, format!("bytes={}-", out.len()));
        if let Some(t) = token {
            again = again.bearer_auth(t);
        }
        let rest = match tokio::time::timeout(answer, again.send()).await {
            Ok(Ok(r)) => r,
            _ => return Err(Failed::Unreachable(broke)),
        };
        let from_here = format!("bytes {}-", out.len());
        let continues = rest.status().as_u16() == 206
            && rest.headers().get(reqwest::header::CONTENT_RANGE).and_then(|v| v.to_str().ok()).is_some_and(|v| v.starts_with(&from_here));
        if continues {
            res = rest;
        } else if rest.status().as_u16() == 200 {
            // No resuming on this server: it sent the whole file again.
            out.clear().await?;
            res = rest;
        } else {
            return Err(Failed::Unreachable(broke));
        }
    }
}

/// How many times a download that broke partway is carried on.
const RESUMES: u32 = 4;

/// An error and what caused it ("error decoding response body: connection
/// reset"): reqwest's own message leaves the reason out.
fn with_causes(e: &dyn std::error::Error) -> String {
    let mut text = e.to_string();
    let mut cause = e.source();
    while let Some(c) = cause {
        let c_text = c.to_string();
        if !text.contains(&c_text) {
            text = format!("{text}: {c_text}");
        }
        cause = c.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use matrix_sdk::ruma::OwnedMxcUri;
    use wiremock::matchers::{path, path_regex};
    use wiremock::{Mock, ResponseTemplate};

    fn unrecognized() -> ResponseTemplate {
        ResponseTemplate::new(404).set_body_json(
            serde_json::json!({"errcode": "M_UNRECOGNIZED", "error": "Unrecognized request"}),
        )
    }

    fn file(name: &str) -> MediaRequestParameters {
        MediaRequestParameters {
            source: MediaSource::Plain(OwnedMxcUri::from(format!("mxc://other.org/{name}"))),
            format: MediaFormat::File,
        }
    }

    /// A saved file goes to disk as it comes, plain or encrypted (checked
    /// against its hash); one changed on the server isn't saved at all, and
    /// no partial file is left.
    #[tokio::test]
    async fn saves_straight_to_disk() {
        use std::io::Read as _;
        let mock = matrix_sdk::test_utils::mocks::MatrixMockServer::new().await;
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        let mut src = std::io::Cursor::new(data.clone());
        let mut enc = matrix_sdk_base::crypto::AttachmentEncryptor::new(&mut src);
        let mut sealed = Vec::new();
        enc.read_to_end(&mut sealed).unwrap();
        let keys = enc.finish();
        let mut changed = sealed.clone();
        changed[1000] ^= 1;
        for (name, body) in [("plain", data.clone()), ("sealed", sealed), ("changed", changed)] {
            Mock::given(path(format!("/_matrix/client/v1/media/download/other.org/{name}")))
                .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/octet-stream"))
                .mount(mock.server())
                .await;
        }
        let client = mock.client_builder().build().await;
        let dir = std::env::temp_dir().join(format!("whisker-save-{}", crate::vault::random_secret()));
        std::fs::create_dir_all(&dir).unwrap();
        let room: OwnedRoomId = "!r:x.org".try_into().unwrap();
        let encrypted = |name: &str| {
            MediaSource::Encrypted(Box::new(matrix_sdk::ruma::events::room::EncryptedFile::new(
                OwnedMxcUri::from(format!("mxc://other.org/{name}")),
                keys.encryption_info.clone(),
                keys.hashes.clone(),
            )))
        };
        let to = dir.join("plain.bin");
        save_to(&client, room.clone(), &file("plain").source, &to).await.unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), data);
        let to = dir.join("sealed.bin");
        save_to(&client, room.clone(), &encrypted("sealed"), &to).await.unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), data);
        let to = dir.join("changed.bin");
        assert!(save_to(&client, room, &encrypted("changed"), &to).await.is_err());
        assert!(!to.exists(), "a file that didn't check out was kept");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "a partial file was left");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A server that answers "Unrecognized" on the new address still gives
    /// the file on the old one.
    #[tokio::test]
    async fn falls_back_to_the_old_address() {
        let mock = matrix_sdk::test_utils::mocks::MatrixMockServer::new().await;
        Mock::given(path_regex("^/_matrix/client/v1/media/"))
            .respond_with(unrecognized())
            .mount(mock.server())
            .await;
        Mock::given(path("/_matrix/media/v3/download/other.org/cat"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(b"meow".to_vec(), "image/png"))
            .mount(mock.server())
            .await;
        let client = mock.client_builder().build().await;
        client
            .set_media_fetcher(std::sync::Arc::new(WithFallback::default()))
            .await;
        assert_eq!(
            client
                .media()
                .get_media_content(&file("cat"), false)
                .await
                .unwrap(),
            b"meow"
        );
    }

    /// When the account's server can't get another server's file at all,
    /// it comes from the file's own server, without the login.
    #[tokio::test]
    async fn asks_the_files_own_server() {
        let mock = matrix_sdk::test_utils::mocks::MatrixMockServer::new().await;
        let not_found = ResponseTemplate::new(404).set_body_json(
            serde_json::json!({"errcode": "M_NOT_FOUND", "error": "Remote media not found"}),
        );
        Mock::given(path_regex("^/_matrix/"))
            .respond_with(not_found)
            .mount(mock.server())
            .await;
        let origin = wiremock::MockServer::start().await;
        Mock::given(path("/_matrix/media/v3/download/other.org/dog"))
            .and(wiremock::matchers::query_param("allow_remote", "false"))
            .and(|r: &wiremock::Request| !r.headers.contains_key("authorization"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(b"woof".to_vec(), "image/png"))
            .mount(&origin)
            .await;
        let client = mock.client_builder().build().await;
        let fetcher = WithFallback {
            ask_file_servers: Some(true),
            ..Default::default()
        };
        fetcher.set_origin(
            "other.org",
            reqwest::Url::parse(&format!("{}/", origin.uri())).unwrap(),
        );
        client.set_media_fetcher(std::sync::Arc::new(fetcher)).await;
        assert_eq!(
            client
                .media()
                .get_media_content(&file("dog"), false)
                .await
                .unwrap(),
            b"woof"
        );
    }

    /// A file bigger than the account's server passes on (Synapse's upload
    /// limit applies to other servers' files too) comes from its own server
    /// when that's allowed, and says how to get it when it isn't.
    #[tokio::test]
    async fn too_large_file_comes_from_its_own_server() {
        let mock = matrix_sdk::test_utils::mocks::MatrixMockServer::new().await;
        Mock::given(path_regex("^/_matrix/"))
            .respond_with(ResponseTemplate::new(502).set_body_json(serde_json::json!({"errcode": "M_TOO_LARGE", "error": "File too large"})))
            .mount(mock.server())
            .await;
        let origin = wiremock::MockServer::start().await;
        Mock::given(path("/_matrix/media/v3/download/other.org/movie"))
            .and(wiremock::matchers::query_param("allow_remote", "false"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(b"film".to_vec(), "video/mp4"))
            .mount(&origin)
            .await;
        for on in [true, false] {
            let client = mock.client_builder().build().await;
            let fetcher = WithFallback { ask_file_servers: Some(on), ..Default::default() };
            fetcher.set_origin("other.org", reqwest::Url::parse(&format!("{}/", origin.uri())).unwrap());
            client.set_media_fetcher(std::sync::Arc::new(fetcher)).await;
            let got = client.media().get_media_content(&file("movie"), false).await;
            if on {
                assert_eq!(got.unwrap(), b"film");
            } else {
                let e = format!("{:#}", got.unwrap_err());
                assert!(e.contains("Ask a file's own server"), "{e}");
            }
        }
    }

    /// With the setting off, the file's own server is never contacted.
    #[tokio::test]
    async fn leaves_the_files_own_server_alone_when_off() {
        let mock = matrix_sdk::test_utils::mocks::MatrixMockServer::new().await;
        let not_found = ResponseTemplate::new(404).set_body_json(
            serde_json::json!({"errcode": "M_NOT_FOUND", "error": "Remote media not found"}),
        );
        Mock::given(path_regex("^/_matrix/"))
            .respond_with(not_found)
            .mount(mock.server())
            .await;
        let origin = wiremock::MockServer::start().await;
        Mock::given(path_regex("^/"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(b"woof".to_vec(), "image/png"))
            .expect(0)
            .mount(&origin)
            .await;
        let client = mock.client_builder().build().await;
        let fetcher = WithFallback {
            ask_file_servers: Some(false),
            ..Default::default()
        };
        fetcher.set_origin(
            "other.org",
            reqwest::Url::parse(&format!("{}/", origin.uri())).unwrap(),
        );
        client.set_media_fetcher(std::sync::Arc::new(fetcher)).await;
        assert!(
            client
                .media()
                .get_media_content(&file("dog"), false)
                .await
                .is_err()
        );
        origin.verify().await;
    }

    /// When the file's server is gone, a copy comes from another server in
    /// the room: one without a copy is skipped, and none get the login.
    #[tokio::test]
    async fn asks_the_rooms_other_servers() {
        let mock = matrix_sdk::test_utils::mocks::MatrixMockServer::new().await;
        Mock::given(path_regex("^/_matrix/"))
            .respond_with(ResponseTemplate::new(502).set_body_json(serde_json::json!({"errcode": "M_UNKNOWN", "error": "Failed to fetch remote media"})))
            .mount(mock.server())
            .await;
        let empty = wiremock::MockServer::start().await;
        Mock::given(path_regex("^/"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({"errcode": "M_NOT_FOUND", "error": "Not found"})))
            .expect(1)
            .mount(&empty)
            .await;
        let keeper = wiremock::MockServer::start().await;
        Mock::given(path("/_matrix/media/v3/download/other.org/owl"))
            .and(wiremock::matchers::query_param("allow_remote", "false"))
            .and(|r: &wiremock::Request| !r.headers.contains_key("authorization"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(b"hoot".to_vec(), "image/png"))
            .mount(&keeper)
            .await;
        let client = mock.client_builder().build().await;
        let fetcher = WithFallback {
            ask_room_servers: Some(true),
            room_servers: Some(vec!["empty.org".try_into().unwrap(), "keeper.org".try_into().unwrap()]),
            ..Default::default()
        };
        fetcher.set_origin("empty.org", reqwest::Url::parse(&format!("{}/", empty.uri())).unwrap());
        fetcher.set_origin("keeper.org", reqwest::Url::parse(&format!("{}/", keeper.uri())).unwrap());
        client.set_media_fetcher(std::sync::Arc::new(fetcher)).await;
        assert_eq!(client.media().get_media_content(&file("owl"), false).await.unwrap(), b"hoot");
        empty.verify().await;
    }

    /// With the setting off, the room's other servers are never contacted.
    #[tokio::test]
    async fn leaves_the_rooms_servers_alone_when_off() {
        let mock = matrix_sdk::test_utils::mocks::MatrixMockServer::new().await;
        Mock::given(path_regex("^/_matrix/"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({"errcode": "M_NOT_FOUND", "error": "Remote media not found"})))
            .mount(mock.server())
            .await;
        let keeper = wiremock::MockServer::start().await;
        Mock::given(path_regex("^/"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(b"hoot".to_vec(), "image/png"))
            .expect(0)
            .mount(&keeper)
            .await;
        let client = mock.client_builder().build().await;
        let fetcher = WithFallback {
            ask_room_servers: Some(false),
            room_servers: Some(vec!["keeper.org".try_into().unwrap()]),
            ..Default::default()
        };
        fetcher.set_origin("keeper.org", reqwest::Url::parse(&format!("{}/", keeper.uri())).unwrap());
        client.set_media_fetcher(std::sync::Arc::new(fetcher)).await;
        assert!(client.media().get_media_content(&file("owl"), false).await.is_err());
        keeper.verify().await;
    }

    /// The two biggest servers first, then others up to the limit, each once.
    #[test]
    fn picks_the_biggest_then_random() {
        let counts: Vec<(OwnedServerName, usize)> = [("a.org", 1), ("big.org", 50), ("b.org", 2), ("mid.org", 9), ("c.org", 1), ("d.org", 3)]
            .iter()
            .map(|(s, n)| ((*s).try_into().unwrap(), *n))
            .collect();
        let picked = pick_servers(counts);
        assert_eq!(picked.len(), ROOM_TRIES);
        assert_eq!(picked[0].as_str(), "big.org");
        assert_eq!(picked[1].as_str(), "mid.org");
        let mut unique = picked.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), picked.len());
        assert_eq!(pick_servers(vec![("only.org".try_into().unwrap(), 1)]).len(), 1);
        assert!(pick_servers(Vec::new()).is_empty());
    }

    /// A server that keeps failing gives up quickly instead of being retried
    /// for minutes (which held up every other preview).
    #[tokio::test]
    async fn gives_up_on_a_failing_server() {
        let mock = matrix_sdk::test_utils::mocks::MatrixMockServer::new().await;
        Mock::given(path_regex("^/_matrix/client/v1/media/"))
            .respond_with(ResponseTemplate::new(502))
            .mount(mock.server())
            .await;
        let client = mock.client_builder().build().await;
        client
            .set_media_fetcher(std::sync::Arc::new(WithFallback::default()))
            .await;
        let started = std::time::Instant::now();
        assert!(
            client
                .media()
                .get_media_content(&file("slow"), false)
                .await
                .is_err()
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "took {:?}",
            started.elapsed()
        );
    }

    /// A file too big for the server to preview is "no preview" at once:
    /// not asked for again at the old address or anywhere else.
    #[tokio::test]
    async fn too_large_isnt_asked_again() {
        let mock = matrix_sdk::test_utils::mocks::MatrixMockServer::new().await;
        Mock::given(path_regex("^/_matrix/client/v1/media/thumbnail/other.org/huge"))
            .respond_with(ResponseTemplate::new(413).set_body_json(serde_json::json!({"errcode": "M_TOO_LARGE", "error": "too large"})))
            .expect(1)
            .mount(mock.server())
            .await;
        Mock::given(path_regex("^/_matrix/media/v3/"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(b"no".to_vec(), "image/png"))
            .expect(0)
            .mount(mock.server())
            .await;
        let client = mock.client_builder().build().await;
        client
            .set_media_fetcher(std::sync::Arc::new(WithFallback { ask_file_servers: Some(true), ask_room_servers: Some(true), ..Default::default() }))
            .await;
        let req = MediaRequestParameters {
            source: MediaSource::Plain(OwnedMxcUri::from("mxc://other.org/huge")),
            format: MediaFormat::Thumbnail(matrix_sdk::media::MediaThumbnailSettings::new(320u32.into(), 320u32.into())),
        };
        let e = client.media().get_media_content(&req, false).await.unwrap_err();
        assert!(is_too_large(&e), "{e}");
    }

    /// A preview the server can't make (as with some servers and another
    /// server's pictures), or one that isn't a picture, is made from the
    /// picture itself.
    #[tokio::test]
    async fn a_failed_preview_uses_the_picture() {
        let mock = matrix_sdk::test_utils::mocks::MatrixMockServer::new().await;
        let png = {
            let mut out = std::io::Cursor::new(Vec::new());
            image::RgbaImage::new(2, 2).write_to(&mut out, image::ImageFormat::Png).unwrap();
            out.into_inner()
        };
        Mock::given(path_regex("^/_matrix/client/v1/media/thumbnail/matrix.org/gone"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({"errcode": "M_NOT_FOUND", "error": "Not found"})))
            .mount(mock.server())
            .await;
        Mock::given(path_regex("^/_matrix/client/v1/media/thumbnail/matrix.org/junk"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(b"{}".to_vec(), "application/json"))
            .mount(mock.server())
            .await;
        Mock::given(path_regex("^/_matrix/client/v1/media/download/matrix.org/"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(png.clone(), "image/png"))
            .mount(mock.server())
            .await;
        let client = mock.client_builder().build().await;
        client.set_media_fetcher(std::sync::Arc::new(WithFallback::default())).await;
        for id in ["gone", "junk"] {
            let got = crate::timeline::download(&client, &MediaSource::Plain(OwnedMxcUri::from(format!("mxc://matrix.org/{id}"))), Some(320)).await.unwrap();
            assert_eq!(got, png, "{id}");
        }
    }

    /// A rate-limited request waits as long as the server asks, then gets
    /// the file, instead of failing the preview.
    #[tokio::test]
    async fn waits_out_a_rate_limit() {
        let mock = matrix_sdk::test_utils::mocks::MatrixMockServer::new().await;
        let limited = ResponseTemplate::new(429).set_body_json(serde_json::json!({"errcode": "M_LIMIT_EXCEEDED", "error": "Too many requests", "retry_after_ms": 300}));
        Mock::given(path_regex(
            "^/_matrix/client/v1/media/download/other.org/fox",
        ))
        .respond_with(limited)
        .up_to_n_times(2)
        .mount(mock.server())
        .await;
        Mock::given(path_regex(
            "^/_matrix/client/v1/media/download/other.org/fox",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_raw(b"yip".to_vec(), "image/png"))
        .mount(mock.server())
        .await;
        let client = mock.client_builder().build().await;
        client
            .set_media_fetcher(std::sync::Arc::new(WithFallback::default()))
            .await;
        assert_eq!(
            client
                .media()
                .get_media_content(&file("fox"), false)
                .await
                .unwrap(),
            b"yip"
        );
    }
}
