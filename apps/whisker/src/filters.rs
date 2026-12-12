//! Hiding pictures, videos and files from chosen servers or people: their
//! messages still show, the attachments are left out (with a line saying
//! so) and never downloaded. Set in Settings → General → Filters, kept in
//! the vault (each vault its own; the rules of every open vault apply).

use matrix_sdk::ruma::UserId;
use matrix_sdk::ruma::events::room::MediaSource;
use serde::{Deserialize, Serialize};
use std::sync::RwLock;
use whisker_core::timeline::{self, HistoryItem, Media, MediaKind};

/// One rule: whose attachments, and which kinds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaRule {
    /// A server (`x.org`, its subdomains too) or one person (`@name:x.org`).
    pub who: String,
    #[serde(default)]
    pub pictures: bool,
    #[serde(default)]
    pub videos: bool,
    /// Files and sounds (voice messages too).
    #[serde(default)]
    pub files: bool,
}

/// Where a vault keeps its rules.
pub const VAULT_KEY: &str = "media-rules";

/// Every open vault's rules as one list: a person or server in more than
/// one is hidden in every way any of them hides it.
pub fn merged<'a>(lists: impl IntoIterator<Item = &'a Vec<MediaRule>>) -> Vec<MediaRule> {
    let mut out: Vec<MediaRule> = Vec::new();
    for r in lists.into_iter().flatten() {
        match out.iter_mut().find(|o| o.who == r.who) {
            Some(o) => {
                o.pictures |= r.pictures;
                o.videos |= r.videos;
                o.files |= r.files;
            }
            None => out.push(r.clone()),
        }
    }
    out.sort_by(|a, b| a.who.cmp(&b.who));
    out
}

/// The rules in force (every open vault's, read while drawing).
pub static RULES: RwLock<Vec<MediaRule>> = RwLock::new(Vec::new());

pub fn set_rules(rules: &[MediaRule]) {
    *RULES.write().unwrap() = rules.to_vec();
}

/// What a typed server or person becomes in a rule: trimmed, lower case
/// for servers, `None` when it can't be either.
pub fn tidy(who: &str) -> Option<String> {
    let who = who.trim();
    if who.starts_with('@') {
        return UserId::parse(who).ok().map(|u| u.to_string());
    }
    let who = who.trim_start_matches("*.").trim_end_matches('/').to_lowercase();
    let who = who.strip_prefix("https://").or_else(|| who.strip_prefix("http://")).unwrap_or(&who).to_owned();
    (!who.is_empty() && !who.contains(char::is_whitespace) && !who.contains('/')).then_some(who)
}

/// The server a file is kept on.
fn file_server(media: &Media) -> Option<String> {
    let mxc = match &media.source {
        MediaSource::Plain(u) => u,
        MediaSource::Encrypted(f) => &f.url,
    };
    mxc.server_name().ok().map(|s| s.as_str().to_lowercase())
}

fn on_server(server: &str, rule: &str) -> bool {
    let server = server.to_lowercase();
    server == rule || server.strip_suffix(rule).is_some_and(|head| head.ends_with('.'))
}

/// Whether `rule` covers this sender or the server the file is kept on.
fn covers(rule: &MediaRule, sender: &UserId, media: &Media) -> bool {
    if rule.who.starts_with('@') {
        return sender.as_str() == rule.who;
    }
    on_server(sender.server_name().as_str(), &rule.who) || file_server(media).is_some_and(|s| on_server(&s, &rule.who))
}

/// What kind of attachment it is, for the hidden line; `None` when no rule
/// hides it. A file sent as a bare link isn't known until its server is
/// asked, which a rule for its sender rules out: any hidden kind hides it.
pub fn hidden(sender: &UserId, media: &Media) -> Option<&'static str> {
    let rules = RULES.read().unwrap();
    let unknown = media.linked && media.mime.is_none();
    rules.iter().filter(|r| covers(r, sender, media)).find_map(|r| match media.kind {
        _ if unknown => (r.pictures || r.videos || r.files).then_some("Attachment"),
        MediaKind::Image => r.pictures.then_some("Picture"),
        MediaKind::Video => r.videos.then_some("Video"),
        MediaKind::Audio => r.files.then_some("Sound"),
        MediaKind::File => r.files.then_some("File"),
    })
}

pub fn hides(sender: &UserId, media: &Media) -> bool {
    hidden(sender, media).is_some()
}

/// Takes a hidden attachment off a message (a copy, for showing): its
/// caption stays, under a line saying what was left out.
pub fn screen(item: &mut HistoryItem) {
    let Some(what) = item.media.as_ref().and_then(|m| hidden(&item.sender, m)) else { return };
    let line = format!("{what} hidden (from {})", item.sender.server_name());
    let linked = item.media.as_ref().is_some_and(|m| m.linked);
    item.body = if !linked && timeline::is_caption(&item.body) { format!("{line}\n{}", item.body) } else { line };
    item.media = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vaults_rules_merge() {
        let r = |who: &str, p: bool, v: bool| MediaRule { who: who.into(), pictures: p, videos: v, files: false };
        let a = vec![r("spam.org", true, false), r("@x:y.org", true, false)];
        let b = vec![r("spam.org", false, true)];
        assert_eq!(merged([&a, &b]), vec![r("@x:y.org", true, false), r("spam.org", true, true)]);
    }

    fn media(kind: MediaKind, mxc: &str) -> Media {
        Media {
            kind,
            source: MediaSource::Plain(mxc.into()),
            thumbnail: None,
            name: "x".into(),
            mime: Some("image/png".into()),
            size: None,
            width: None,
            height: None,
            linked: false,
            duration: None,
        }
    }

    #[test]
    fn rules_match_servers_people_and_kinds() {
        let rule = |who: &str, p, v, f| MediaRule { who: tidy(who).unwrap(), pictures: p, videos: v, files: f };
        set_rules(&[rule("Spam.org", true, false, false), rule("@bob:ok.net", false, true, true)]);
        let (spam, sub, bob, ok) = (
            UserId::parse("@a:spam.org").unwrap(),
            UserId::parse("@a:media.spam.org").unwrap(),
            UserId::parse("@bob:ok.net").unwrap(),
            UserId::parse("@carol:ok.net").unwrap(),
        );
        let img = media(MediaKind::Image, "mxc://ok.net/a");
        assert_eq!(hidden(&spam, &img), Some("Picture"));
        assert_eq!(hidden(&sub, &img), Some("Picture"));
        assert_eq!(hidden(&ok, &img), None);
        // Kept on the server, whoever sent it.
        assert_eq!(hidden(&ok, &media(MediaKind::Image, "mxc://spam.org/a")), Some("Picture"));
        assert_eq!(hidden(&spam, &media(MediaKind::Video, "mxc://spam.org/a")), None);
        assert_eq!(hidden(&bob, &media(MediaKind::Video, "mxc://ok.net/a")), Some("Video"));
        assert_eq!(hidden(&bob, &img), None);
        assert!(UserId::parse("@a:notspam.org").is_ok_and(|u| hidden(&u, &img).is_none()));
        assert_eq!(tidy("https://x.org/"), Some("x.org".into()));
        assert_eq!(tidy("two words"), None);
        set_rules(&[]);
    }
}
