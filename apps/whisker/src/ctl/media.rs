//! Pictures, files and videos: saving, playing, uploading and viewing.

use crate::*;

impl Ctl {
    /// The emoji picker's grid for `q`, eight to a row.
    pub(crate) fn emoji_search(&self, q: String) {
        let found = emoji::search(&q);
        self.ui(move |u| u.set_emoji_rows(emoji_rows(&found)));
    }

    /// Saves a message's file; with `share` (phones) it then goes to the
    /// Share menu, to send to another app.
    /// The open profile card's picture: shown full size, saved or shared.
    pub(crate) async fn profile_picture(&self, action: String) {
        let Some((key, user)) = self.st.lock().unwrap().profile_user.clone() else { return };
        let Some(client) = self.mgr.client(key.0).await else { return };
        let Some(room) = client.get_room(&key.1) else { return };
        let mxc = match timeline::member_profile(&room, &user).await.1 {
            Some(m) => Some(m),
            None => client.account().fetch_user_profile_of(&user).await.ok().and_then(|p| p.get_static::<matrix_sdk::ruma::profile::AvatarUrl>().ok().flatten()),
        };
        let Some(mxc) = mxc else { return self.status("They have no picture.") };
        let name = format!("{}-{}", user.localpart(), user.server_name()).replace(['/', '\\', ':'], "_");
        if action == "view" {
            let mut media = timeline::linked_media(mxc);
            media.kind = MediaKind::Image;
            media.name = name;
            media.linked = false;
            let item = HistoryItem {
                bot: false,
                event_id: OwnedEventId::try_from(format!("$whisker-avatar-{}", &whisker_core::vault::random_secret()[..12])).unwrap_or_else(|_| OwnedEventId::try_from("$whisker-avatar").expect("valid")),
                sender: user,
                sender_name: None,
                sender_avatar: None,
                body: String::new(),
                ts: MilliSecondsSinceUnixEpoch::now(),
                reply_to: None,
                media: Some(media),
                edited: false,
                notice: true,
                member: None,
                thread: None,
                pills: Vec::new(),
                shield: None,
                details: Vec::new(),
                dev_only: false,
                poll: None,
            };
            return self.view_image(&key, item).await;
        }
        self.status("Downloading…");
        let bytes = match timeline::download_in(&client, &key.1, &MediaSource::Plain(mxc), None).await {
            Ok(b) => b,
            Err(e) => return self.status(format!("Couldn't get the picture: {e:#}")),
        };
        // Its own kind decides the name's ending (the server doesn't say).
        let format = image::guess_format(&bytes).ok();
        let ext = format.and_then(|f| f.extensions_str().first().copied()).unwrap_or("png");
        let mime = format.map_or("image/png", |f| f.to_mime_type()).to_owned();
        // Shared from memory to an app picked from Whisker's own list; a
        // save is asked first, with sending it to an app offered instead.
        #[cfg(target_os = "android")]
        if action == "share" || action == "save" {
            let allowed = self.settings.lock().unwrap().share_apps.clone();
            let how = if action == "share" { file_apps::How::Share } else { file_apps::How::Save };
            return file_apps::offer(self.ui.clone(), allowed, format!("{name}.{ext}"), mime, bytes, how);
        }
        let Some(path) = save_file_as("Save picture", format!("{name}.{ext}")).await else {
            #[cfg(target_os = "android")]
            self.status("Couldn't save: Whisker's own folder can't be written to.");
            return;
        };
        if let Err(e) = tokio::fs::write(&path, bytes).await {
            return self.status(format!("Couldn't save: {e}"));
        }
        self.status(match finish_save(&path, &mime).await {
            Ok(shown) => format!("Saved to {shown}"),
            Err(e) if e == "Not saved" => "Not saved.".to_owned(),
            Err(e) => format!("Couldn't save: {e}"),
        });
    }

    /// Saves every ticked picture, video, sound and file: into a folder
    /// picked once (phones: the Download folder), under their own names
    /// (" (2)" added where one's taken). Ticked messages without a file are
    /// left out.
    pub(crate) async fn save_checked(&self, key: &RoomKey) {
        let ids: Vec<OwnedEventId> = self.st.lock().unwrap().checked.iter().cloned().collect();
        let mut items: Vec<HistoryItem> = ids.iter().filter_map(|id| self.find(key, id.as_str())).filter(|m| m.media.is_some()).collect();
        items.sort_by_key(|m| m.ts);
        if items.is_empty() {
            return self.status("None of the checked messages has a file to save.");
        }
        #[cfg(not(target_os = "android"))]
        let Some(folder) = tokio::task::spawn_blocking(|| rfd::FileDialog::new().set_title("Save checked files to").pick_folder()).await.ok().flatten() else { return };
        // Android's own screen asks for a folder: never one of Whisker's.
        #[cfg(target_os = "android")]
        let Some(folder) = tokio::task::spawn_blocking(droid::ask_folder).await.ok().flatten() else { return self.status("Not saved.") };
        #[cfg(target_os = "android")]
        let _release = {
            struct Release(String);
            impl Drop for Release {
                fn drop(&mut self) {
                    droid::release_place(&self.0);
                }
            }
            Release(folder.clone())
        };
        let Some(client) = self.mgr.client(key.0).await else { return };
        let total = items.len();
        let (mut saved, mut failed) = (0, None);
        for (i, m) in items.into_iter().enumerate() {
            let Some(media) = m.media else { continue };
            self.status(format!("Saving {} of {total}…", i + 1));
            let name = timeline::plain_name(&media.name).replace(['/', '\\'], "_");
            let name = if name.trim().is_empty() { "file".to_owned() } else { name };
            #[cfg(not(target_os = "android"))]
            let path = {
                let (stem, ext) = match name.rsplit_once('.') {
                    Some((a, b)) if !a.is_empty() => (a.to_owned(), format!(".{b}")),
                    _ => (name.clone(), String::new()),
                };
                let mut path = folder.join(&name);
                let mut n = 2;
                while path.exists() {
                    path = folder.join(format!("{stem} ({n}){ext}"));
                    n += 1;
                }
                path
            };
            // Written to Whisker's own folder first, then into the one picked.
            #[cfg(target_os = "android")]
            let Some(path) = save_file_as("Save file", name).await else { continue };
            let r = self.cancellable(whisker_core::media_fetch::save_to(&client, key.1.clone(), &media.source, &path)).await;
            if let Err(e) = r {
                let mut part = path.clone().into_os_string();
                part.push(".part");
                let _ = tokio::fs::remove_file(&part).await;
                if e.to_string() == "cancelled" {
                    return self.status(format!("Saved {saved} of {total}; the rest was cancelled."));
                }
                failed = Some(format!("{e:#}"));
                continue;
            }
            let mime = media.mime.clone().filter(|m| m.contains('/')).unwrap_or_else(|| "application/octet-stream".to_owned());
            #[cfg(not(target_os = "android"))]
            let done = finish_save(&path, &mime).await;
            #[cfg(target_os = "android")]
            let done = {
                let (folder, path2) = (folder.clone(), path.clone());
                let r = tokio::task::spawn_blocking(move || droid::publish_into(&folder, &path2, &mime)).await.unwrap_or_else(|e| Err(e.to_string()));
                if let Some(dir) = path.parent() {
                    let _ = std::fs::remove_dir(dir);
                }
                r
            };
            match done {
                Ok(_) => saved += 1,
                Err(e) => failed = Some(e),
            }
        }
        #[cfg(not(target_os = "android"))]
        let place = folder.display().to_string();
        #[cfg(target_os = "android")]
        let place = {
            let f = folder.clone();
            tokio::task::spawn_blocking(move || droid::place_name(&f)).await.ok().flatten().unwrap_or_else(|| "the folder you picked".to_owned())
        };
        match failed {
            Some(e) => self.status(format!("Saved {saved} of {total} to {place}; some couldn't be ({e})")),
            None => self.status(format!("Saved {saved} files to {place}")),
        }
    }

    /// Shares the files in the checked messages with an app, all at once
    /// (from memory: nothing is written to the phone on the way). Only
    /// phones share; elsewhere this saves them.
    pub(crate) async fn share_checked(&self, key: &RoomKey) {
        #[cfg(not(target_os = "android"))]
        return self.save_checked(key).await;
        #[cfg(target_os = "android")]
        {
            let ids: Vec<OwnedEventId> = self.st.lock().unwrap().checked.iter().cloned().collect();
            let mut items: Vec<HistoryItem> = ids.iter().filter_map(|id| self.find(key, id.as_str())).filter(|m| m.media.is_some()).collect();
            items.sort_by_key(|m| m.ts);
            if items.is_empty() {
                return self.status("None of the checked messages has a file to share.");
            }
            let Some(client) = self.mgr.client(key.0).await else { return };
            let total = items.len();
            let mut files = Vec::new();
            for (i, m) in items.into_iter().enumerate() {
                let Some(media) = m.media else { continue };
                self.status(format!("Getting {} of {total}…", i + 1));
                let name = timeline::plain_name(&media.name).replace(['/', '\\'], "_");
                let name = if name.trim().is_empty() { "file".to_owned() } else { name };
                let mime = media.mime.clone().filter(|m| m.contains('/')).unwrap_or_else(|| "application/octet-stream".to_owned());
                match self.cancellable(timeline::download_in(&client, &key.1, &media.source, None)).await {
                    Ok(bytes) => files.push((name, mime, bytes)),
                    Err(e) if e.to_string() == "cancelled" => return self.status("Cancelled."),
                    Err(e) => return self.status(format!("Couldn't get {name}: {e:#}")),
                }
            }
            let allowed = self.settings.lock().unwrap().share_apps.clone();
            file_apps::offer_many(self.ui.clone(), allowed, files);
        }
    }

    pub(crate) async fn save_media(&self, key: &RoomKey, m: HistoryItem, share: bool) {
        // Shared from memory to an app picked from Whisker's own list. A save
        // is asked first: the copy isn't encrypted, so sending it to an app
        // is offered instead.
        #[cfg(target_os = "android")]
        return self.offer_file(key, m, if share { file_apps::How::Share } else { file_apps::How::Save }).await;
        #[cfg(not(target_os = "android"))]
        {
            let Some(media) = m.media else { return };
            let name = timeline::plain_name(&media.name).replace(['/', '\\'], "_");
            let mime = media.mime.clone().filter(|m| m.contains('/')).unwrap_or_else(|| "application/octet-stream".to_owned());
            let Some(path) = save_file_as("Save file", name).await else { return };
            let Some(client) = self.mgr.client(key.0).await else { return };
            let progress = Arc::new(whisker_core::media_fetch::Progress::default());
            let watching = self.watch_progress(progress.clone(), |c, pct| c.status(format!("Downloading… {pct}%")));
            self.status("Downloading…");
            let r = self
                .cancellable(async {
                    // Straight to disk, a piece at a time: a file as big as the
                    // server takes, never all of it in memory.
                    whisker_core::media_fetch::with_progress(progress, whisker_core::media_fetch::save_to(&client, key.1.clone(), &media.source, &path)).await
                })
                .await;
            watching.abort();
            if let Err(e) = r {
                // Cancelled partway: what came is removed.
                let mut part = path.clone().into_os_string();
                part.push(".part");
                let _ = tokio::fs::remove_file(&part).await;
                return self.status(if e.to_string() == "cancelled" { "Download cancelled.".to_owned() } else { format!("Couldn't save: {e:#}") });
            }
            let _ = share;
            self.status(match finish_save(&path, &mime).await {
                Ok(shown) => format!("Saved to {shown}"),
                Err(e) if e == "Not saved" => "Not saved.".to_owned(),
                Err(e) => format!("Couldn't save: {e}"),
            });
        }
    }

    /// Downloads a file into memory and offers the apps it can go to (see
    /// `file_apps`): to open it (Whisker can't show it), as a share, or
    /// to confirm a save. Nothing is written to the phone's storage unless
    /// Save is chosen there.
    #[cfg(target_os = "android")]
    pub(crate) async fn offer_file(&self, key: &RoomKey, m: HistoryItem, how: file_apps::How) {
        let Some(media) = m.media else { return };
        let name = timeline::plain_name(&media.name).replace(['/', '\\'], "_");
        let name = if name.trim().is_empty() { "file".to_owned() } else { name };
        let mime = media.mime.clone().filter(|m| m.contains('/')).unwrap_or_else(|| "application/octet-stream".to_owned());
        let Some(client) = self.mgr.client(key.0).await else { return };
        let progress = Arc::new(whisker_core::media_fetch::Progress::default());
        let watching = self.watch_progress(progress.clone(), |c, pct| c.status(format!("Downloading… {pct}%")));
        self.status("Downloading…");
        let r = self.cancellable(whisker_core::media_fetch::with_progress(progress, timeline::download_in(&client, &key.1, &media.source, None))).await;
        watching.abort();
        match r {
            Ok(bytes) => {
                let allowed = self.settings.lock().unwrap().share_apps.clone();
                file_apps::offer(self.ui.clone(), allowed, name, mime, bytes, how);
            }
            Err(e) => self.status(if e.to_string() == "cancelled" { "Download cancelled.".to_owned() } else { format!("Couldn't get it: {e:#}") }),
        }
    }

    /// Plays a video or audio file: in the window where Whisker can (videos
    /// on Linux, and videos and sound on Android), else in the system's
    /// player. The file goes to the RAM folder (wiped when you lock), not
    /// the disk.
    pub(crate) async fn play_media(&self, key: &RoomKey, m: HistoryItem) {
        let Some(media) = m.media else { return };
        // Already loaded (a sound playing, say): pause or carry on.
        #[cfg(any(target_os = "linux", target_os = "android", windows))]
        if player::is_loaded(m.event_id.as_str()) {
            return player::toggle(&self.ui);
        }
        self.play_media_here(key, m.event_id.clone(), media).await;
    }

    pub(crate) async fn play_media_here(&self, key: &RoomKey, event_id: OwnedEventId, media: timeline::Media) {
        let Some(client) = self.mgr.client(key.0).await else { return };
        // Played in the window: videos, and sound (voice messages) too.
        let in_window = matches!(media.kind, MediaKind::Video | MediaKind::Audio);
        *LENGTH_HINT.lock().unwrap() = media.duration.map(|d| (event_id.to_string(), d.as_secs_f64()));
        #[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
        let _ = in_window;
        #[cfg(any(target_os = "linux", target_os = "android", windows))]
        if in_window && player::available() {
            player::stop(&self.ui);
            let id = event_id.to_string();
            self.ui(move |u| {
                let p = u.global::<Player>();
                p.set_id(s(id));
                p.set_loading(true);
                // From the files: big while it loads too.
                p.set_large(PLAY_BIG.load(std::sync::atomic::Ordering::Relaxed));
            });
            // Played while it streams when the server sends parts of
            // files, so it starts at once; else downloaded first, below.
            // A big file from another server: this account's server fetches
            // all of it before it answers, which can take minutes.
            let waiting = {
                let c = self.clone();
                self.rt.spawn(async move {
                    tokio::time::sleep(Duration::from_secs(8)).await;
                    c.status("Waiting for your server: it may be fetching the file from another server first (✕ to stop)…");
                })
            };
            // On disk, not in the RAM folder: a server that only sends whole
            // files has all of a video kept here while it plays (never
            // readable: see `RemoteFile::open_to_play`).
            let keep_in = self.mgr.data_dir().join("playing");
            let opened = self.cancellable(files::RemoteFile::open_to_play(&client, &media.source, Some(keep_in.as_path()))).await;
            waiting.abort();
            // What the server says the size is, else what the message says.
            let size = opened.as_ref().ok().and_then(|f| f.size()).or(media.size);
            match opened {
                Ok(file) if file.seekable() => {
                    if timeline::sniff_media(file.head()).is_none() {
                        self.ui(|u| u.global::<Player>().set_loading(false));
                        self.status("Couldn't open it: it isn't a video or audio file Whisker knows (use Save to keep it)");
                        return;
                    }
                    if file.downloading().is_some() {
                        self.show_downloading(file.clone(), event_id.to_string());
                    }
                    if self.play_streaming(file, event_id.to_string()).await {
                        if media.kind == MediaKind::Audio {
                            self.status("Playing, muted: tap the speaker to turn the sound on.");
                        }
                        return;
                    }
                }
                Err(e) if e.to_string() == "cancelled" => {
                    self.ui(|u| u.global::<Player>().set_loading(false));
                    self.status("Download cancelled.");
                    return;
                }
                Err(e) => tracing::info!("can't stream it, downloading it first: {e:#}"),
                Ok(_) => tracing::info!("the server sends only whole files; downloading it first"),
            }
            // Downloading it first means all of it in memory: fine for a
            // clip, not for gigabytes (a phone runs out and closes other
            // apps, a VPN among them).
            if let Some(s) = size.filter(|s| *s > WHOLE_MAX) {
                self.ui(|u| u.global::<Player>().set_loading(false));
                self.status(format!("Can't play it here: it's {} and couldn't be played a part at a time. Use Save to keep it.", ui::human_size(s)));
                return;
            }
        }
        let progress = Arc::new(whisker_core::media_fetch::Progress::default());
        let watching = self.watch_progress(progress.clone(), |c, pct| {
            c.ui(move |u| u.global::<Player>().set_progress(pct));
        });
        let r = self.cancellable(async {
            let bytes = whisker_core::media_fetch::with_progress(progress, timeline::download_in(&client, &key.1, &media.source, None)).await?;
            // The name is the sender's (`holiday.exe`): the file is named
            // after what its bytes really are, and only audio and video play.
            let Some(ext) = timeline::sniff_media(&bytes) else {
                anyhow::bail!("it isn't a video or audio file Whisker knows (use Save to keep it)");
            };
            anyhow::Ok((bytes, ext))
        })
        .await;
        watching.abort();
        self.ui(|u| u.global::<Player>().set_progress(0));
        match r {
            Ok((bytes, ext)) => self.play_downloaded(event_id.to_string(), bytes, ext, in_window, media.kind).await,
            Err(e) => {
                #[cfg(any(target_os = "linux", target_os = "android", windows))]
                self.ui(|u| u.global::<Player>().set_loading(false));
                self.status(if e.to_string() == "cancelled" { "Download cancelled.".to_owned() } else { format!("Couldn't open it: {e:#}") });
            }
        }
    }

    /// Plays a video or sound downloaded whole: in the message itself where
    /// Whisker can show it, else in another player. On Linux and Android
    /// it's kept in Whisker's private folder (in RAM, on Linux) to play. On
    /// Windows, where that folder is on the disk, it's never written out:
    /// ffmpeg reads it from memory, over a private address on this computer.
    pub(crate) async fn play_downloaded(&self, id: String, bytes: Vec<u8>, ext: &'static str, here: bool, kind: MediaKind) {
        #[cfg(windows)]
        {
            let _ = ext;
            if here && player::available()
                && let Ok(relay) = files::Relay::serve(files::RemoteFile::in_memory(bytes)).await
            {
                let ui = self.ui.clone();
                if tokio::task::spawn_blocking(move || player::play_stream(ui, id, relay)).await.unwrap_or(false) {
                    if kind == MediaKind::Audio {
                        self.status("Playing, muted: tap the speaker to turn the sound on.");
                    }
                    return;
                }
            }
            self.ui(|u| u.global::<Player>().set_loading(false));
            self.status("Whisker can't play that file's format. Hold it and choose Save to open it in another app.");
        }
        #[cfg(not(windows))]
        {
            let dir = media_dir(self.mgr.data_dir());
            let mut path = dir.join(&whisker_core::vault::random_secret()[..16]);
            path.set_extension(ext);
            let kept = async {
                whisker_core::stores::make_private_dir(&dir)?;
                tokio::fs::write(&path, bytes).await?;
                whisker_core::vault::owner_only(&path, false);
                anyhow::Ok(())
            }
            .await;
            if let Err(e) = kept {
                #[cfg(any(target_os = "linux", target_os = "android"))]
                self.ui(|u| u.global::<Player>().set_loading(false));
                return self.status(format!("Couldn't open it: {e:#}"));
            }
            #[cfg(any(target_os = "linux", target_os = "android"))]
            if here && player::available() {
                let (ui, p) = (self.ui.clone(), path.clone());
                if tokio::task::spawn_blocking(move || player::play(ui, id, p)).await.unwrap_or(false) {
                    if kind == MediaKind::Audio {
                        self.status("Playing, muted: tap the speaker to turn the sound on.");
                    }
                    return;
                }
                self.ui(|u| u.global::<Player>().set_loading(false));
            }
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            let _ = (here, id);
            #[cfg(not(target_os = "android"))]
            play_file(&path, kind == MediaKind::Video);
            // The phone's own decoders can't play it: another app may (it
            // reads it from memory; the copy kept to play is removed).
            #[cfg(target_os = "android")]
            {
                let bytes = tokio::fs::read(&path).await.unwrap_or_default();
                let _ = std::fs::remove_file(&path);
                if bytes.is_empty() {
                    return self.status("This phone can't play that file's format.");
                }
                let video = kind == MediaKind::Video;
                let mime = match ext {
                    "mp4" | "m4v" => "video/mp4",
                    "webm" => "video/webm",
                    "mkv" => "video/x-matroska",
                    "mov" => "video/quicktime",
                    "mp3" => "audio/mpeg",
                    "ogg" | "oga" | "opus" => "audio/ogg",
                    "m4a" => "audio/mp4",
                    "flac" => "audio/flac",
                    "wav" => "audio/wav",
                    _ if video => "video/*",
                    _ => "audio/*",
                };
                let name = format!("{}.{ext}", if video { "video" } else { "audio" });
                let allowed = self.settings.lock().unwrap().share_apps.clone();
                file_apps::offer(self.ui.clone(), allowed, name, mime.to_owned(), bytes, file_apps::How::View);
            }
        }
    }

    /// Says how far the download of `file` (message `id`) has got while it
    /// plays, until it's all here or something else is played.
    #[cfg(any(target_os = "linux", target_os = "android", windows))]
    pub(crate) fn show_downloading(&self, file: Arc<files::RemoteFile>, id: String) {
        let c = self.clone();
        self.rt.spawn(async move {
            let size = file.size().unwrap_or(0).max(1);
            let mut started = false;
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                // Stopped, or another one is playing now. (It takes a
                // moment to count as loaded, and longer when the player
                // needs the end of the file first.)
                let loaded = player::is_loaded(&id);
                started |= loaded;
                // (Only this is still holding it: the player let it go.)
                if (started && !loaded) || Arc::strong_count(&file) == 1 {
                    return;
                }
                match file.downloading() {
                    Some((_, true)) => {}
                    Some((at, false)) if at < size => return c.status("The download stopped: the rest of it can't be played."),
                    _ => return,
                }
            }
        });
    }

    /// Starts playing `file` (message `id`) in the window while it streams.
    /// False when the player can't read it that way.
    #[cfg(any(target_os = "linux", target_os = "android", windows))]
    pub(crate) async fn play_streaming(&self, file: Arc<files::RemoteFile>, id: String) -> bool {
        let (ui, shown) = (self.ui.clone(), id.clone());
        #[cfg(target_os = "android")]
        let start = {
            let rt = tokio::runtime::Handle::current();
            move || player::play_remote(ui, id, file, rt)
        };
        #[cfg(not(target_os = "android"))]
        let start = {
            let Ok(relay) = files::Relay::serve(file).await else { return false };
            move || player::play_stream(ui, id, relay)
        };
        let played = tokio::task::spawn_blocking(start).await.unwrap_or(false);
        if !played {
            // Trying cleared the player: it shows the download instead.
            self.ui(move |u| {
                let p = u.global::<Player>();
                p.set_id(s(shown));
                p.set_loading(true);
                // From the files: big while it loads too.
                p.set_large(PLAY_BIG.load(std::sync::atomic::Ordering::Relaxed));
            });
        }
        played
    }

    /// Starts a batch of uploads the ✕ next to the status line can stop:
    /// returns its ticket for [`Ctl::upload_stopped`] and [`Ctl::stoppable`].
    pub(crate) fn uploads_start(&self) -> u64 {
        use std::sync::atomic::Ordering;
        self.uploading.fetch_add(1, Ordering::SeqCst);
        self.ui(|u| u.set_uploading(true));
        self.upload_stop.load(Ordering::SeqCst)
    }

    pub(crate) fn uploads_end(&self) {
        use std::sync::atomic::Ordering;
        if self.uploading.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.ui(|u| u.set_uploading(false));
        }
    }

    /// Whether the ✕ was pressed since the batch with `ticket` started.
    pub(crate) fn upload_stopped(&self, ticket: u64) -> bool {
        self.upload_stop.load(std::sync::atomic::Ordering::SeqCst) != ticket
    }

    /// Runs one upload, unless the ✕ stops it ("cancelled").
    pub(crate) async fn stoppable<T>(&self, ticket: u64, fut: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
        let cancel = self.upload_cancel.clone();
        let stop = cancel.notified();
        tokio::pin!(stop);
        stop.as_mut().enable();
        if self.upload_stopped(ticket) {
            return Err(anyhow::anyhow!("cancelled"));
        }
        tokio::select! {
            r = fut => r,
            _ = stop => Err(anyhow::anyhow!("cancelled")),
        }
    }

    pub(crate) fn cancel_uploads(&self) {
        self.upload_stop.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.upload_cancel.notify_waiters();
        self.status("Stopping the uploads…");
    }

    /// Runs a download someone asked for, which the ✕ next to the status
    /// line can stop ("cancelled").
    pub(crate) async fn cancellable<T>(&self, fut: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
        use std::sync::atomic::Ordering;
        let cancel = self.cancel.clone();
        let stop = cancel.notified();
        self.downloading.fetch_add(1, Ordering::SeqCst);
        self.ui(|u| u.set_downloading(true));
        let r = tokio::select! {
            r = fut => r,
            _ = stop => Err(anyhow::anyhow!("cancelled")),
        };
        if self.downloading.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.ui(|u| u.set_downloading(false));
        }
        r
    }

    /// Calls `show` with a download's percentage as it changes, until the
    /// returned task is stopped.
    pub(crate) fn watch_progress(&self, progress: Arc<whisker_core::media_fetch::Progress>, show: impl Fn(&Ctl, i32) + Send + 'static) -> tokio::task::JoinHandle<()> {
        let c = self.clone();
        self.rt.spawn(async move {
            let mut last = None;
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                let now = progress.percent();
                if now.is_some() && now != last {
                    last = now;
                    show(&c, i32::from(now.unwrap_or(0)));
                }
            }
        })
    }

    /// Ctrl+V (or Paste) in the message box: files copied in a file manager
    /// (any number) or a copied picture (a screenshot, an image copied from
    /// a page) are queued to send, like "+". False when the clipboard holds
    /// neither, for the box to paste its text as usual. A picture goes into
    /// the RAM folder (wiped on lock) as a PNG.
    #[cfg(not(target_os = "android"))]
    pub(crate) fn paste_files(&self) -> bool {
        if self.st.lock().unwrap().room.is_none() {
            return false;
        }
        let Ok(mut clip) = arboard::Clipboard::new() else { return false };
        let files: Vec<PathBuf> = clip.get().file_list().unwrap_or_default().into_iter().filter(|p| p.is_file()).collect();
        if !files.is_empty() {
            for path in files {
                self.dropped(path);
            }
            return true;
        }
        let Ok(img) = clip.get_image() else { return false };
        let (w, h) = (img.width as u32, img.height as u32);
        let rgba = img.bytes.into_owned();
        let dir = media_dir(self.mgr.data_dir());
        let me = self.clone();
        self.spawn(async move {
            let made = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
                let pic = image::RgbaImage::from_raw(w, h, rgba).ok_or_else(|| anyhow::anyhow!("the copied picture is damaged"))?;
                let mut b = [0u8; 8];
                getrandom::fill(&mut b).map_err(|e| anyhow::anyhow!("{e}"))?;
                let folder = dir.join(format!("pasted-{}", whisker_core::hex(&b)));
                std::fs::create_dir_all(&folder)?;
                let path = folder.join("image.png");
                pic.save_with_format(&path, image::ImageFormat::Png)?;
                Ok(path)
            })
            .await;
            match made {
                Ok(Ok(path)) => me.dropped(path),
                Ok(Err(e)) => me.status(format!("Couldn't paste the picture: {e:#}")),
                Err(e) => me.status(format!("Couldn't paste the picture: {e}")),
            }
        });
        true
    }

    /// Files pasted into Android's message box (already in memory): queued
    /// for the open room, like "+".
    pub(crate) fn files_pasted(&self, paths: Vec<PathBuf>) {
        {
            let mut st = self.st.lock().unwrap();
            if st.room.is_none() {
                drop(st);
                release_pending(paths);
                return self.status("Open a room first, then paste files into it.");
            }
            st.pending_files.extend(paths);
        }
        self.show_pending_files();
    }

    /// A file dragged onto the window: queued for the open room, like "+".
    #[cfg(not(target_os = "android"))]
    pub(crate) fn dropped(&self, path: PathBuf) {
        if !path.is_file() {
            return;
        }
        {
            let mut st = self.st.lock().unwrap();
            if st.room.is_none() {
                drop(st);
                return self.status("Open a room first, then drop files into it.");
            }
            if !st.pending_files.contains(&path) {
                st.pending_files.push(path);
            }
        }
        self.show_pending_files();
        // Not on a phone: the keyboard would cover the files just added.
        self.ui(|u| {
            if !u.global::<Prefs>().get_touch() {
                u.set_focus_request(u.get_focus_request() + 1);
            }
        });
    }

    pub(crate) async fn view_image(&self, key: &RoomKey, m: HistoryItem) {
        let Some(media) = m.media else { return };
        let id = m.event_id.to_string();
        self.ui(move |u| {
            u.set_viewer_id(s(id));
            u.set_viewer_image(Image::default());
            u.set_viewer_frames(ModelRc::default());
            u.set_viewer_open(true);
        });
        let Some(client) = self.mgr.client(key.0).await else { return };
        let progress = Arc::new(whisker_core::media_fetch::Progress::default());
        let watching = self.watch_progress(progress.clone(), |c, pct| c.ui(move |u| u.set_viewer_percent(pct)));
        let got = whisker_core::media_fetch::with_progress(progress, timeline::download_in(&client, &key.1, &media.source, None)).await;
        watching.abort();
        self.ui(|u| u.set_viewer_percent(0));
        let kind = media.mime.clone().unwrap_or_else(|| media.name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default());
        // Why the file itself couldn't be shown, when it couldn't.
        let mut problem: Option<String> = None;
        let mut decoded = match got {
            Ok(b) => {
                // A GIF whose message shows it still (it couldn't be fetched
                // before): the message plays it too from now on.
                let small = !self.st.lock().unwrap().animations.contains_key(&m.event_id);
                let r = tokio::task::spawn_blocking(move || {
                    let big = ui::decode_frames(&b, 1600, 1200);
                    let small = if small && big.is_some() { ui::decode_frames(&b, 720, 600) } else { None };
                    // A big photo or a panorama: again with room for it.
                    let still = decode_within(&b, 2560, 2560, false, false).or_else(|_| decode_within(&b, 2560, 2560, false, true));
                    (still, big, small)
                })
                .await
                .unwrap_or_else(|_| (Err("it couldn't be read".to_owned()), None, None));
                if let Some(f) = r.2 {
                    self.st.lock().unwrap().animations.insert(m.event_id.clone(), f);
                    self.update_message(key, &m.event_id);
                }
                match r.0 {
                    Ok(px) => (Some(px), r.1),
                    Err(why) => {
                        tracing::warn!("couldn't show the image {} ({kind}, {} bytes): {why}", m.event_id, media.size.unwrap_or_default());
                        problem = Some(why);
                        (None, None)
                    }
                }
            }
            Err(e) => {
                tracing::warn!("couldn't download the image {} ({}): {e:#}", m.event_id, media_address(&media.source));
                problem = Some(format!("it couldn't be downloaded: {e:#}"));
                (None, None)
            }
        };
        // The file couldn't be shown: a smaller copy can (the sender's
        // thumbnail, or one the server makes), as other apps would show.
        let mut smaller = false;
        if decoded.0.is_none() {
            let mut ways: Vec<(MediaSource, Option<u32>)> = Vec::new();
            if let Some(t) = &media.thumbnail {
                ways.push((t.clone(), None));
            }
            if matches!(media.source, MediaSource::Plain(_)) {
                ways.push((media.source.clone(), Some(1600)));
            }
            for (src, thumb) in ways {
                if self.current().as_ref() != Some(key) {
                    break;
                }
                if let Ok(b) = timeline::download_in(&client, &key.1, &src, thumb).await
                    && let Some(px) = tokio::task::spawn_blocking(move || decode(&b, 2560, 2560, false)).await.ok().flatten()
                {
                    decoded.0 = Some(px);
                    smaller = true;
                    break;
                }
            }
        }
        let save_hint = if cfg!(target_os = "android") { "hold it and pick Save or Share" } else { "right-click it and pick Save image…" };
        if let Some(why) = &problem {
            let kind = if kind.is_empty() { String::new() } else { format!(" ({kind})") };
            let m = if smaller {
                format!("Showing a smaller copy: the image itself{kind} can't be shown, as {why}. To see it whole, {save_hint} to open it in another app.")
            } else {
                format!("Couldn't open that image{kind}: {why}. To open it in another app, {save_hint}.")
            };
            self.status(m);
        }
        match decoded.0 {
            Some(px) => self.ui(move |u| {
                u.set_viewer_image(Image::from_rgba8(px));
                // GIFs and animated WebP play (and loop) in the viewer too.
                let (frames, ms) = decoded.1.map(|f| (f.0.iter().map(|p| Image::from_rgba8(p.clone())).collect::<Vec<_>>(), f.1)).unwrap_or_default();
                u.set_viewer_frames(ModelRc::new(VecModel::from(frames)));
                u.set_viewer_frame_ms(ms as i32);
            }),
            None => self.ui(|u| u.set_viewer_open(false)),
        }
    }
}
