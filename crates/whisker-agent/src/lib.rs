//! AI agents for Whisker: an automated Matrix account answered by a model,
//! with permission-gated moderation tools.
#![recursion_limit = "256"]

pub mod api;
pub mod card;
pub mod humanize;
pub mod config;
pub mod llm;
pub mod memory;
pub mod permissions;
pub mod reply;
pub mod runner;
pub mod standing;
pub mod tools;
pub mod web;

pub use api::{ApiConfig, ApiFormat, Detected, detect_via};
pub use config::{AgentConfig, Trigger};
pub use llm::Llm;
pub use permissions::{Permission, Permissions};
pub use runner::{AgentRunner, agents_in, save_agents, spawn, start_all, start_vault};

/// How the app writes an account's messages (its writing style, from the
/// account's Writing style tab): (account, text, words to keep as they are)
/// to the text sent.
pub type Styler = std::sync::Arc<dyn Fn(whisker_core::AccountId, &str, &[String]) -> String + Send + Sync>;

static STYLER: std::sync::RwLock<Option<Styler>> = std::sync::RwLock::new(None);

/// Sets how AI replies are styled (the app calls this before starting agents).
pub fn set_styler(f: Styler) {
    *STYLER.write().unwrap() = Some(f);
}

/// `text` in the account's writing style, or as it is when none is set.
pub(crate) fn styled(account: whisker_core::AccountId, text: &str, keep: &[String]) -> String {
    let f = STYLER.read().unwrap().clone();
    match f {
        Some(f) => f(account, text, keep),
        None => text.to_owned(),
    }
}
