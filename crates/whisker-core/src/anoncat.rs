//! Server extensions: features a homeserver adds through hot-loaded WASM
//! plugins (anoncat), discovered at runtime instead of compiled in.
//!
//! See `docs/PLUGIN_PROTOCOL.md` for the wire format a server implements.
//! Servers without the extension API (Synapse, Conduit, ...) just report no
//! plugins, and every feature that needs one stays hidden.

use anyhow::{Result, bail};
use matrix_sdk::Client;
use serde::{Deserialize, Serialize};

const BASE: &str = "_anoncat/client/v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginInfo {
    /// Reverse-DNS id, e.g. `org.anoncat.ephemeral`.
    pub id: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    /// Feature flags the client keys UI off, e.g. `ephemeral_rooms`.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Methods callable through [`ServerExtensions::call`].
    #[serde(default)]
    pub methods: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServerExtensions {
    #[serde(default)]
    pub plugins: Vec<PluginInfo>,
    /// Bumped by the server whenever a plugin is loaded, reloaded or removed.
    #[serde(default)]
    pub generation: u64,
}

impl ServerExtensions {
    /// Asks the homeserver which plugins it's running. A server without
    /// the extension API yields an empty set, not an error.
    pub async fn discover(client: &Client) -> Result<Self> {
        let url = format!("{}{BASE}/plugins", base(client));
        let mut req = client.http_client().raw().get(url);
        if let Some(t) = client.access_token() {
            req = req.bearer_auth(t);
        }
        let resp = req.send().await?;
        if matches!(resp.status().as_u16(), 400 | 404 | 405 | 501) {
            return Ok(Self::default());
        }
        Ok(resp.error_for_status()?.json().await?)
    }

    pub fn has(&self, capability: &str) -> bool {
        self.plugins.iter().any(|p| p.capabilities.iter().any(|c| c == capability))
    }

    pub fn plugin(&self, id: &str) -> Option<&PluginInfo> {
        self.plugins.iter().find(|p| p.id == id)
    }

    /// Calls `method` on plugin `id` with a JSON body.
    pub async fn call(
        &self,
        client: &Client,
        id: &str,
        method: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        let Some(p) = self.plugin(id) else { bail!("server has no plugin {id}") };
        if !p.methods.iter().any(|m| m == method) {
            bail!("plugin {id} has no method {method}");
        }
        let url = format!("{}{BASE}/plugins/{}/call/{}", base(client), enc(id), enc(method));
        let mut req = client.http_client().raw().post(url).json(body);
        if let Some(t) = client.access_token() {
            req = req.bearer_auth(t);
        }
        Ok(req.send().await?.error_for_status()?.json().await?)
    }
}

fn base(client: &Client) -> String {
    let mut s = client.homeserver().to_string();
    if !s.ends_with('/') {
        s.push('/');
    }
    s
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'-' | b'_' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Files deleted with the message. Matrix only hides a deleted message: the
// file in it stays on the server, and forwards (which reuse its mxc) keep
// showing it. anoncat deletes a file its uploader asks it to, everywhere it
// was shared. In a clear room the server does this by itself when the
// message is deleted; in an encrypted one it can't see the file's address,
// so the app asks, after deleting its own message.

/// Every `mxc://` address in an event's content (decrypted, or opened from
/// its post-quantum seal): the file, its thumbnail, a sticker, anything.
pub fn mxcs_in(content: &serde_json::Value) -> Vec<String> {
    fn walk(v: &serde_json::Value, out: &mut Vec<String>) {
        match v {
            serde_json::Value::String(s) if s.starts_with("mxc://") && !s.contains(char::is_whitespace) => {
                if !out.contains(s) {
                    out.push(s.clone());
                }
            }
            serde_json::Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            serde_json::Value::Object(o) => o.values().for_each(|x| walk(x, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(content, &mut out);
    out
}

/// Of `mxcs`, the ones the server can delete for this account: only on an
/// anoncat server, and only files on the account's own server.
pub fn deletable(client: &Client, mxcs: Vec<String>) -> Vec<String> {
    let Some(server) = anoncat_server(client) else { return Vec::new() };
    mxcs.into_iter()
        .filter(|m| m.strip_prefix("mxc://").and_then(|r| r.split('/').next()).is_some_and(|h| h.eq_ignore_ascii_case(&server)))
        .collect()
}

/// The account's server name, when it's an anoncat server.
fn anoncat_server(client: &Client) -> Option<String> {
    let server = client.user_id()?.server_name().as_str().to_ascii_lowercase();
    crate::addresses::KNOWN_SERVERS.contains(&server.as_str()).then_some(server)
}

/// Whether deleting our own messages deletes their files from the server.
pub fn deletes_files(client: &Client) -> bool {
    anoncat_server(client).is_some()
}

/// The files in our own message `id` that the server can delete once the
/// message is: read before it's deleted (deleting empties its content).
/// Someone else's message, deleted as a moderator, has none.
pub async fn own_files(room: &matrix_sdk::Room, id: &matrix_sdk::ruma::EventId) -> Vec<String> {
    let client = room.client();
    if anoncat_server(&client).is_none() {
        return Vec::new();
    }
    let Ok(ev) = room.load_or_fetch_event(id, None).await else { return Vec::new() };
    files_of(room, &ev).await
}

/// [`own_files`] for an event already at hand.
pub async fn files_of(room: &matrix_sdk::Room, ev: &matrix_sdk::deserialized_responses::TimelineEvent) -> Vec<String> {
    let client = room.client();
    let me = client.user_id().map(|u| u.as_str().to_owned());
    if me.is_none() || ev.raw().get_field::<String>("sender").ok().flatten() != me {
        return Vec::new();
    }
    let Ok(raw) = crate::secure::opened(room, ev).await else { return Vec::new() };
    let content = raw.get_field::<serde_json::Value>("content").ok().flatten().unwrap_or_default();
    deletable(&client, mxcs_in(&content))
}

/// Files never asked to be deleted: saved stickers and custom emoji. A sent
/// sticker is its saved file, so deleting the message deleted the sticker
/// for good (and every other message that sent it).
/// Kept files forgotten (the last vault was locked).
pub fn forget_all() {
    KEPT.lock().unwrap().clear();
}

static KEPT: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> = std::sync::LazyLock::new(Default::default);

/// Sets the files [`delete_files`] leaves alone (saved stickers and emoji).
pub fn keep_files(mxcs: impl IntoIterator<Item = String>) {
    *KEPT.lock().unwrap() = mxcs.into_iter().collect();
}

/// Whether `mxc` is a saved sticker's or emoji's file.
pub fn is_kept(mxc: &str) -> bool {
    KEPT.lock().unwrap().contains(mxc)
}

/// Asks the server to delete our files `mxcs`, everywhere they were shared.
/// Best effort: a server without this yet (404), or one that says no, is
/// left as it is; the message is deleted either way. Saved stickers' and
/// emoji's files ([`keep_files`]) are never asked for.
pub async fn delete_files(client: &Client, mxcs: &[String]) {
    let url = format!("{}{BASE}/media/delete", base(client));
    for mxc in mxcs {
        if is_kept(mxc) {
            tracing::debug!("kept {mxc}: it's a saved sticker or emoji");
            continue;
        }
        let mut req = client.http_client().raw().post(&url).json(&serde_json::json!({ "mxc": mxc }));
        if let Some(t) = client.access_token() {
            req = req.bearer_auth(t);
        }
        match req.send().await {
            Ok(r) if r.status().is_success() => tracing::debug!("deleted the file {mxc} from the server"),
            // Not on this server yet: nothing more to ask.
            Ok(r) if r.status().as_u16() == 404 => return,
            Ok(r) => tracing::debug!("the server didn't delete {mxc}: {}", r.status()),
            Err(e) => tracing::debug!("couldn't ask the server to delete {mxc}: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_every_file_in_a_message() {
        let c = serde_json::json!({
            "msgtype": "m.image", "body": "see mxc://x/y", "url_in_text": "mxc://anoncat.cc/abc please",
            "file": {"url": "mxc://anoncat.cc/abc", "key": {}},
            "info": {"thumbnail_file": {"url": "mxc://anoncat.cc/thumb"}, "thumbnail_url": "mxc://anoncat.cc/abc"},
        });
        let mut got = mxcs_in(&c);
        got.sort();
        assert_eq!(got, ["mxc://anoncat.cc/abc", "mxc://anoncat.cc/thumb"]);
    }

    #[test]
    fn saved_stickers_are_never_deleted() {
        keep_files(["mxc://anoncat.cc/sticker".to_owned()]);
        assert!(is_kept("mxc://anoncat.cc/sticker"));
        assert!(!is_kept("mxc://anoncat.cc/photo"));
        keep_files([]);
        assert!(!is_kept("mxc://anoncat.cc/sticker"));
    }

    #[test]
    fn parses_listing() {
        let j = r#"{"generation":3,"plugins":[{"id":"org.anoncat.ephemeral","version":"0.1.0",
            "capabilities":["ephemeral_rooms"],"methods":["create"]}]}"#;
        let ext: ServerExtensions = serde_json::from_str(j).unwrap();
        assert!(ext.has("ephemeral_rooms"));
        assert!(!ext.has("nope"));
        assert_eq!(ext.generation, 3);
        assert_eq!(enc("a/b c"), "a%2Fb%20c");
    }
}
