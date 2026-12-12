//! Your sticker collection: pictures saved from chats under a short name,
//! sent by typing `:name:`. Kept in the vault (encrypted, like the rest of
//! your data) rather than in account data on the server, so the server
//! doesn't learn which pictures you keep. Saving one reuses the file
//! that's already on the server (no new upload), and an encrypted
//! picture stays encrypted: its key is kept with it.

use crate::timeline::Media;
use anyhow::{Result, bail};
use matrix_sdk::ruma::UInt;
use matrix_sdk::ruma::events::room::message::{ImageMessageEventContent, MessageType};
use matrix_sdk::ruma::events::room::{ImageInfo, MediaSource};
use serde::{Deserialize, Serialize};

/// Where the collection is kept in the vault.
pub const VAULT_KEY: &str = "stickers";

/// Where your custom emoji are kept (same shape as stickers). Unlike a
/// sticker, a custom emoji is always a plain (unencrypted) file: it's sent
/// as an inline picture in a message's text, or as a reaction, and apps
/// only read those as plain `mxc://` addresses.
pub const EMOJI_KEY: &str = "emoji";

/// Where the file of a saved sticker (`name`) or emoji (`emoji:name`) is
/// kept in the vault, so it never depends on the server keeping it: anoncat
/// deletes your file when you delete a message carrying it, and a sent
/// sticker (or a reaction with an emoji) carried the saved one itself.
pub fn file_key(shown_as: &str) -> String {
    format!("sticker-file:{shown_as}")
}

/// Biggest file kept in the vault (bigger ones stay only on the server).
pub const MAX_KEPT_FILE: usize = 4 * 1024 * 1024;

/// A file as it's kept in the vault.
pub fn pack(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// A file kept with [`pack`].
pub fn unpack(s: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(s).ok()
}

/// Widest and tallest a sticker is shown, so other apps draw it small.
const SHOWN_PX: u64 = 256;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sticker {
    pub name: String,
    /// The file, as a message's `url` or `file` (with its key).
    pub source: serde_json::Value,
    pub mime: Option<String>,
    pub width: Option<u64>,
    pub height: Option<u64>,
    pub size: Option<u64>,
}

impl Sticker {
    /// A sticker from a picture in a chat.
    pub fn from_media(name: &str, m: &Media) -> Result<Self> {
        let Some(name) = clean_name(name) else { bail!("use letters, numbers, - or _ for the name") };
        Ok(Self { name, source: serde_json::to_value(&m.source)?, mime: m.mime.clone(), width: m.width, height: m.height, size: m.size })
    }

    /// Its plain file address, for a custom emoji (`None` if encrypted).
    pub fn mxc(&self) -> Option<matrix_sdk::ruma::OwnedMxcUri> {
        match self.source().ok()? {
            MediaSource::Plain(u) => Some(u),
            MediaSource::Encrypted(_) => None,
        }
    }

    /// The address of its file (plain or encrypted).
    pub fn file_mxc(&self) -> Option<String> {
        Some(match self.source().ok()? {
            MediaSource::Plain(u) => u.to_string(),
            MediaSource::Encrypted(f) => f.url.to_string(),
        })
    }

    pub fn source(&self) -> Result<MediaSource> {
        Ok(serde_json::from_value(self.source.clone())?)
    }

    /// The message that sends it: a picture, sized to show small.
    pub fn message(&self) -> Result<MessageType> {
        // Named as a file of its type ("hee_hee.png"): apps that go by the
        // name took a bare shortcode for a file that isn't a picture.
        let file_name = match self.mime.as_deref().and_then(|m| m.parse::<mime_guess::mime::Mime>().ok()) {
            Some(m) => crate::upload::with_extension(&self.name, &m),
            None => self.name.clone(),
        };
        let mut content = ImageMessageEventContent::new(file_name, self.source()?);
        let mut info = ImageInfo::new();
        info.mimetype = self.mime.clone();
        info.size = self.size.and_then(|s| UInt::try_from(s).ok());
        if let (Some(w), Some(h)) = (self.width, self.height)
            && w > 0
            && h > 0
        {
            let scale = (SHOWN_PX as f64 / w as f64).min(SHOWN_PX as f64 / h as f64).min(1.0);
            info.width = UInt::try_from(((w as f64 * scale).round() as u64).max(1)).ok();
            info.height = UInt::try_from(((h as f64 * scale).round() as u64).max(1)).ok();
        }
        content.info = Some(Box::new(info));
        Ok(MessageType::Image(content))
    }
}

/// `sticker` as it can be sent in `room`: a sticker saved from an encrypted
/// chat has an encrypted file, and in a room without encryption that's sent
/// as a plain copy (uploaded once per run), as apps expect there; some only
/// showed the encrypted one as a file. Not with `always_encrypt` (Settings →
/// Uploads: files are encrypted in such rooms too).
///
/// On anoncat, a message deleted in a room without encryption has its
/// sender's files deleted by the server, which can read it: sent as the
/// saved file, deleting one sent sticker deleted the sticker for good. There
/// each one sent is a copy of its own (a small upload), so the saved file is
/// never in a message.
///
/// With its file kept in the vault (`kept`), each one sent is a new upload
/// of that file (encrypted in an encrypted room), whatever became of the
/// saved file on the server.
static PLAIN: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, matrix_sdk::ruma::OwnedMxcUri>>> = std::sync::LazyLock::new(Default::default);

/// Plain copies made this run, forgotten (the last vault was locked).
pub fn forget_all() {
    PLAIN.lock().unwrap().clear();
}

pub async fn for_room(room: &matrix_sdk::Room, sticker: &Sticker, always_encrypt: bool, kept: Option<Vec<u8>>) -> Result<Sticker> {
    let source = sticker.source()?;
    let encrypted_room = room.latest_encryption_state().await.map(|s| s.is_encrypted()).unwrap_or(true);
    let client = room.client();
    let own_copy = kept.is_some() || (!encrypted_room && sticker.file_mxc().is_some_and(|m| !crate::anoncat::deletable(&client, vec![m]).is_empty()));
    if own_copy {
        let data = match kept {
            Some(d) => d,
            None => crate::timeline::download(&client, &source, None).await?,
        };
        let new = if always_encrypt || encrypted_room {
            MediaSource::Encrypted(Box::new(client.upload_encrypted_file(&mut std::io::Cursor::new(data)).await?))
        } else {
            let mime: mime_guess::mime::Mime = sticker.mime.as_deref().and_then(|m| m.parse().ok()).unwrap_or(mime_guess::mime::IMAGE_PNG);
            MediaSource::Plain(client.media().upload(&mime, data, None).await?.content_uri)
        };
        return Ok(Sticker { source: serde_json::to_value(new)?, ..sticker.clone() });
    }
    let MediaSource::Encrypted(file) = source else { return Ok(sticker.clone()) };
    if always_encrypt || encrypted_room {
        return Ok(sticker.clone());
    }
    let key = file.url.to_string();
    let known = PLAIN.lock().unwrap().get(&key).cloned();
    let mxc = match known {
        Some(m) => m,
        None => {
            let data = crate::timeline::download(&client, &MediaSource::Encrypted(file), None).await?;
            let mime: mime_guess::mime::Mime = sticker.mime.as_deref().and_then(|m| m.parse().ok()).unwrap_or(mime_guess::mime::IMAGE_PNG);
            let up = client.media().upload(&mime, data, None).await?;
            PLAIN.lock().unwrap().insert(key, up.content_uri.clone());
            up.content_uri
        }
    };
    Ok(Sticker { source: serde_json::to_value(MediaSource::Plain(mxc))?, ..sticker.clone() })
}

/// `bytes` (the file of `sticker`) uploaded as a new plain file.
pub async fn upload_plain(client: &matrix_sdk::Client, sticker: &Sticker, bytes: Vec<u8>) -> Result<matrix_sdk::ruma::OwnedMxcUri> {
    let mime: mime_guess::mime::Mime = sticker.mime.as_deref().and_then(|m| m.parse().ok()).unwrap_or(mime_guess::mime::IMAGE_PNG);
    Ok(client.media().upload(&mime, bytes, None).await?.content_uri)
}

/// A name usable as `:name:` — lowercase letters, digits, `-` and `_`,
/// up to 32 — or `None`.
pub fn clean_name(name: &str) -> Option<String> {
    let n: String = name.trim().trim_matches(':').to_lowercase().chars().map(|c| if c.is_whitespace() { '_' } else { c }).collect();
    (!n.is_empty() && n.len() <= 32 && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')).then_some(n)
}

/// The sticker a message is, when it's only `:name:`.
pub fn find<'a>(list: &'a [Sticker], text: &str) -> Option<&'a Sticker> {
    let name = text.trim().strip_prefix(':')?.strip_suffix(':')?;
    list.iter().find(|s| s.name == name)
}

/// Stickers whose names start with (then contain) `q`.
pub fn suggest<'a>(list: &'a [Sticker], q: &str) -> Vec<&'a Sticker> {
    let q = q.to_lowercase();
    let mut out: Vec<&Sticker> = list.iter().filter(|s| s.name.starts_with(&q)).collect();
    out.extend(list.iter().filter(|s| !s.name.starts_with(&q) && s.name.contains(&q)));
    out
}

/// `html` (a message's formatted text) with each `:name:` of one of
/// `emoji` (name, plain mxc address) as an inline emoji picture, the way
/// Matrix apps show custom emoji. Names inside tags (a link's address, say)
/// are left alone. `None` when there's none in it.
pub fn inline_emoji(html: &str, emoji: &[(String, String)]) -> Option<String> {
    if emoji.is_empty() || !html.contains(':') {
        return None;
    }
    let mut out = String::with_capacity(html.len());
    let mut any = false;
    let mut in_tag = false;
    let mut i = 0;
    let b = html.as_bytes();
    while i < html.len() {
        let c = b[i];
        if c == b'<' {
            in_tag = true;
        } else if c == b'>' {
            in_tag = false;
        } else if c == b':' && !in_tag
            && let Some(end) = html[i + 1..].find(':').map(|e| i + 1 + e)
        {
            let name = &html[i + 1..end];
            if let Some((_, mxc)) = emoji.iter().find(|(n, _)| n == name) {
                out.push_str(&format!(r#"<img data-mx-emoticon height="32" src="{mxc}" alt=":{name}:" title=":{name}:">"#));
                any = true;
                i = end + 1;
                continue;
            }
        }
        let ch = html[i..].chars().next().unwrap_or_default();
        out.push(ch);
        i += ch.len_utf8();
    }
    any.then_some(out)
}

/// Plain text as HTML (for a message with no formatting of its own).
pub fn plain_html(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\n', "<br>")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timeline::MediaKind;

    fn media(source: MediaSource) -> Media {
        Media { kind: MediaKind::Image, source, thumbnail: None, name: "x.png".into(), mime: Some("image/png".into()), size: Some(1000), width: Some(1024), height: Some(512), linked: false, duration: None }
    }

    #[test]
    fn keeps_the_file_and_sends_it_small() {
        let s = Sticker::from_media("Big Cat", &media(MediaSource::Plain("mxc://x.org/cat".into()))).unwrap();
        assert_eq!(s.name, "big_cat");
        let back: Sticker = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back, s);
        let MessageType::Image(c) = s.message().unwrap() else { panic!() };
        assert_eq!(c.body, "big_cat.png");
        assert!(matches!(c.source, MediaSource::Plain(ref u) if u.as_str() == "mxc://x.org/cat"));
        let info = c.info.unwrap();
        assert_eq!((info.width.map(u64::from), info.height.map(u64::from)), (Some(256), Some(128)));
    }

    #[test]
    fn keeps_an_encrypted_files_key() {
        let file: matrix_sdk::ruma::events::room::EncryptedFile = serde_json::from_value(serde_json::json!({
            "url": "mxc://x.org/secret", "v": "v2",
            "key": {"kty": "oct", "key_ops": ["encrypt", "decrypt"], "alg": "A256CTR", "k": "qcHVMSgYg-71CauWBezXI5qkaRb0LuIy-Wx5kIaHMIA", "ext": true},
            "iv": "X85+XgHN+HEAAAAAAAAAAA", "hashes": {"sha256": "5qG4fFnbbVdlAB1Q72JDKwCagV6Dbkx9uds4rSak37c"}
        }))
        .unwrap();
        let s = Sticker::from_media("secret", &media(MediaSource::Encrypted(Box::new(file)))).unwrap();
        let back: Sticker = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert!(matches!(back.source().unwrap(), MediaSource::Encrypted(f) if f.url.as_str() == "mxc://x.org/secret"));
    }

    #[test]
    fn inline_emoji_in_text() {
        let e = vec![("blob".to_owned(), "mxc://x.org/b".to_owned())];
        assert_eq!(
            inline_emoji("hi :blob: :nope: 10:30", &e).unwrap(),
            r#"hi <img data-mx-emoticon height="32" src="mxc://x.org/b" alt=":blob:" title=":blob:"> :nope: 10:30"#
        );
        // Not inside a tag, and nothing when there's none.
        assert_eq!(inline_emoji(r#"<a href="https://x.org/:blob:/">:blob:</a>"#, &e).unwrap().matches("<img").count(), 1);
        assert!(inline_emoji("plain", &e).is_none());
        assert_eq!(plain_html("a<b>\nc"), "a&lt;b&gt;<br>c");
        let s = Sticker::from_media("x", &media(MediaSource::Plain("mxc://x.org/a".into()))).unwrap();
        assert_eq!(s.mxc().unwrap().as_str(), "mxc://x.org/a");
    }

    #[test]
    fn names_and_lookups() {
        assert_eq!(clean_name(":LOL:").as_deref(), Some("lol"));
        assert_eq!(clean_name("no/slash"), None);
        assert_eq!(clean_name(""), None);
        let list: Vec<Sticker> = ["lol", "lolcat", "catlol"]
            .iter()
            .map(|n| Sticker::from_media(n, &media(MediaSource::Plain("mxc://x.org/a".into()))).unwrap())
            .collect();
        assert_eq!(find(&list, " :lolcat: ").map(|s| s.name.as_str()), Some("lolcat"));
        assert!(find(&list, ":lolcat: hi").is_none());
        let names: Vec<&str> = suggest(&list, "lol").iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["lol", "lolcat", "catlol"]);
    }
}
