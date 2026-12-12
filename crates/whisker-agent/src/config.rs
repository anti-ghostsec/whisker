//! Per-agent settings. Stored inside the vault (they hold API keys).

use crate::api::{ApiConfig, ApiFormat};
use crate::permissions::Permissions;
use matrix_sdk::ruma::OwnedRoomId;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeSet;
use whisker_core::AccountId;

/// Key under which agents live in a vault's extras.
pub const VAULT_KEY: &str = "agents";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    /// The automated account this agent speaks as (an `AccountKind::Agent`).
    pub account: AccountId,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(alias = "provider", deserialize_with = "api_compat")]
    pub api: ApiConfig,
    /// Most tokens per reply.
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    /// Extra JSON fields merged into every request (temperature,
    /// reasoning_effort, top_p, …), for whatever the API supports.
    #[serde(default)]
    pub extra_params: serde_json::Map<String, serde_json::Value>,
    #[serde(default = "default_prompt")]
    pub system_prompt: String,
    /// An imported character card the agent plays (its picture is kept
    /// separately, see [`crate::card`]). The persona above stays as the base
    /// a card's system prompt can include with `{{original}}`.
    #[serde(default)]
    pub card: Option<crate::card::Card>,
    /// Post the card's first message when the agent joins a room.
    #[serde(default = "yes")]
    pub greet: bool,
    #[serde(default)]
    pub trigger: Trigger,
    /// Rooms the agent works in. Empty means every room it's joined.
    #[serde(default)]
    pub rooms: BTreeSet<OwnedRoomId>,
    #[serde(default)]
    pub permissions: Permissions,
    /// Messages per room kept word for word as context (saved in the vault).
    /// Older ones are folded into a running summary.
    #[serde(default = "default_history")]
    pub history: usize,
    /// Keep a running summary of what scrolled out of `history`.
    #[serde(default = "yes")]
    pub summarize: bool,
    /// Model for summaries (same API); empty uses the chat model. A cheap one is fine.
    #[serde(default)]
    pub summary_model: String,
    /// Rough prompt budget for summary plus transcript, in tokens.
    #[serde(default = "default_context")]
    pub context_tokens: usize,
    /// Ping-pong guard: replies that come within this many seconds of the
    /// agent's previous reply in a room count as a rapid exchange…
    #[serde(default = "default_yield")]
    pub yield_secs: u64,
    /// …and after this many in a row the agent waits for a pause.
    #[serde(default = "default_rapid")]
    pub max_rapid_replies: u32,
    /// Tool-use round trips allowed per message before giving up.
    #[serde(default = "default_steps")]
    pub max_steps: usize,
    /// Minimum seconds between replies in one room.
    #[serde(default = "default_cooldown")]
    pub cooldown_secs: u64,
    /// Show the model pictures posted in the room (recent ones, shrunk).
    /// Off by default: only some models can see pictures, and it sends them
    /// to the AI service.
    #[serde(default)]
    pub see_images: bool,
    /// Model (same API) that describes pictures for the chat model, for
    /// chat models that can't see. Empty: the chat model gets them itself.
    #[serde(default)]
    pub image_model: String,
    /// Longest reply posted, in characters (0: no limit). The model is
    /// told, and a longer reply is cut at the last sentence that fits.
    #[serde(default)]
    pub reply_chars: usize,
    /// Whisker's Humanizer (see [`crate::humanize`]): tell the model how not
    /// to sound like a chatbot, and optionally tidy its replies too.
    #[serde(default)]
    pub humanizer: crate::humanize::Humanizer,
    /// Hard rules the persona never bends on, one per line with its reason,
    /// added after the persona or card.
    #[serde(default)]
    pub never_bends: String,
    /// Things the persona wants and worries about, added to it.
    #[serde(default)]
    pub wants: String,
    /// Experimental: in DMs, now and then bring one of `wants` up unasked
    /// (the app decides when, see [`crate::standing`]). Off by default.
    #[serde(default)]
    pub initiative: bool,
    /// Venice only: also use Venice's own system prompt (off by default).
    #[serde(default)]
    pub venice_system_prompt: bool,
    /// Venice only: let the model search the web. Off by default: it sends
    /// chat messages on to a third-party search engine.
    #[serde(default)]
    pub venice_web_search: bool,
    /// Let the model read web pages and GitHub repositories (see
    /// [`crate::web`]). Off by default: it makes requests to other sites.
    #[serde(default)]
    pub web: bool,
    /// Sites the model may read anything from; other addresses only when
    /// they appear in the chat. Empty: GitHub. `*`: any public site.
    #[serde(default)]
    pub web_sites: Vec<String>,
    /// Most answers per person per hour (0: no limit), so no one member can
    /// run up the bill for the AI service.
    #[serde(default = "default_hourly")]
    pub hourly_replies: u32,
    /// Room where every moderation action is logged. Recommended.
    #[serde(default)]
    pub audit_room: Option<OwnedRoomId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    /// Reply when mentioned by name or MXID, and to every DM.
    #[default]
    Mention,
    /// Read and consider every message (needed for autonomous moderation).
    Every,
    /// Only in direct messages.
    DirectOnly,
}

fn yes() -> bool {
    true
}
fn default_history() -> usize {
    40
}
fn default_context() -> usize {
    6000
}
fn default_yield() -> u64 {
    8
}
fn default_rapid() -> u32 {
    4
}
fn default_steps() -> usize {
    6
}
fn default_cooldown() -> u64 {
    2
}
fn default_hourly() -> u32 {
    30
}
fn default_max_tokens() -> u32 {
    1024
}
pub fn default_prompt() -> String {
    "You are a helpful assistant in a Matrix chat room. Keep replies short and conversational.".into()
}

impl AgentConfig {
    pub fn venice(&self) -> crate::llm::Venice {
        crate::llm::Venice { system_prompt: self.venice_system_prompt, web_search: self.venice_web_search }
    }

    /// The sites the model may read freely.
    pub fn web_sites(&self) -> Vec<String> {
        let listed: Vec<String> = self.web_sites.iter().map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()).collect();
        if listed.is_empty() { crate::web::DEFAULT_SITES.iter().map(|s| (*s).to_owned()).collect() } else { listed }
    }

    pub fn new(account: AccountId, api: ApiConfig) -> Self {
        let mut c: Self = serde_json::from_value(serde_json::json!({ "account": account, "api": {"url": ""} }))
            .expect("defaults are valid");
        c.api = api;
        c
    }
}

/// Reads both the current `api` shape and the first version's `provider` enum.
fn api_compat<'de, D: Deserializer<'de>>(d: D) -> Result<ApiConfig, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Compat {
        Tagged(Legacy),
        Current(ApiConfig),
    }
    #[derive(Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum Legacy {
        Anthropic { api_key: String, model: String, #[serde(default)] base_url: Option<String> },
        OpenAiCompatible { base_url: String, api_key: Option<String>, model: String },
    }
    Ok(match Compat::deserialize(d)? {
        Compat::Current(c) => c,
        Compat::Tagged(Legacy::Anthropic { api_key, model, base_url }) => {
            let base = base_url.unwrap_or_else(|| "https://api.anthropic.com".into());
            ApiConfig {
                endpoint: format!("{}/v1/messages", base.trim_end_matches('/')),
                url: base,
                api_key: Some(api_key),
                model,
                format: ApiFormat::AnthropicMessages,
                service: "Anthropic".into(),
            }
        }
        Compat::Tagged(Legacy::OpenAiCompatible { base_url, api_key, model }) => ApiConfig {
            url: base_url,
            api_key,
            model,
            ..Default::default()
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_legacy_provider() {
        let id = AccountId::new();
        let j = serde_json::json!({
            "account": id,
            "provider": { "kind": "open_ai_compatible", "base_url": "http://127.0.0.1:8080", "model": "llama" }
        });
        let c: AgentConfig = serde_json::from_value(j).unwrap();
        assert_eq!(c.api.url, "http://127.0.0.1:8080");
        assert_eq!(c.api.format, ApiFormat::Unknown);
        assert_eq!(c.max_tokens, 1024);
    }
}
