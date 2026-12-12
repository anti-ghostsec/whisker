//! Whisker's own Humanizer: keeps an AI's replies from reading like a
//! chatbot's. A chat-sized cut of github.com/blader/humanizer (MIT, from
//! Wikipedia's "Signs of AI writing"), down to the tells that show up in
//! chat replies, as the companion research tested it: with it, lecturing
//! fell by a third to a half and tells on Gemma went from 11% of replies to
//! none, with the character unchanged.
//!
//! [`PROMPT`] goes into the system prompt in the persona's own voice.
//! Some models ignore parts of it (DeepSeek kept its em dashes), so
//! [`clean`] can also tidy the reply itself.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Humanizer {
    #[default]
    Off,
    /// Tell the model how not to sound like an AI.
    Prompt,
    /// That, and tidy the reply too: em dashes and chatbot wrappers out.
    Clean,
}

/// How to avoid sounding like an AI, for the system prompt.
pub const PROMPT: &str = "How you avoid sounding like an AI:
- No chatbot wrappers: no \"Great question\", \"Certainly\", \"Hope this helps\", \"Let me know if\". Ask a question only when you want the answer.
- No \"it's not X, it's Y\" or \"not just X but Y\". Just say Y.
- No staged run-ups like \"Here's the thing\", \"Honestly?\", \"Let's break it down\". Start with the point.
- No one-line closer that repeats the point. No lists of three just for rhythm.
- No em dashes, no bold, no headings. It's a chat.
- No AI words: delve, crucial, robust, seamless, leverage, landscape, testament, vibrant, pivotal, additionally.
- Don't re-explain what the other person just said. Uneven, specific, a bit opinionated beats smooth and complete.
- If you already agree, say so.";

/// The short reminder at the end of the conversation (long chats drift
/// wordier; a line there pulls them back without making them flat).
pub const REMINDER: &str = "Stay in your own voice: short, no chatbot wrappers, no em dashes.";

/// What [`Humanizer::Clean`] does to a reply: em dashes become commas (or
/// a colon) and chatbot openers and sign-offs are dropped. Code (fenced or
/// inline) and quoted lines (`> `) are left exactly as they are.
pub fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut fenced = false;
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            out.push_str(line);
        } else if fenced || line.trim_start().starts_with('>') {
            out.push_str(line);
        } else {
            out.push_str(&outside_code(line, no_dashes));
        }
    }
    let out = drop_wrappers(&out);
    if out.trim().is_empty() { text.trim().to_owned() } else { out }
}

/// `f` applied to the parts of `line` that aren't `inline code`.
fn outside_code(line: &str, f: fn(&str) -> String) -> String {
    let mut out = String::new();
    for (i, part) in line.split('`').enumerate() {
        if i > 0 {
            out.push('`');
        }
        if i % 2 == 0 { out.push_str(&f(part)) } else { out.push_str(part) }
    }
    out
}

/// Em dashes (and spaced en dashes or `--`) as commas. A range such as
/// `1–2` keeps its en dash.
fn no_dashes(s: &str) -> String {
    let mut s = s.replace(" -- ", " — ").replace(" – ", " — ");
    loop {
        let Some(at) = s.find('—') else { break };
        let before = s[..at].trim_end();
        let after = s[at + '—'.len_utf8()..].trim_start();
        s = if before.trim().is_empty() {
            format!("{before}{after}")
        } else if after.is_empty() {
            before.to_owned()
        } else {
            let joint = if before.ends_with([',', ':', ';', '.', '!', '?', '(']) { " " } else { ", " };
            format!("{before}{joint}{after}")
        };
    }
    s
}

/// Openers dropped from the start of a reply (lowercase, followed by `!`,
/// `.` or `,`).
const OPENERS: [&str; 7] = ["great question", "good question", "certainly", "of course", "absolutely", "happy to help", "sure thing"];
/// A last sentence holding one of these is a sign-off, and dropped.
const SIGN_OFFS: [&str; 6] = ["hope this helps", "hope that helps", "let me know if", "feel free to", "happy to help", "i'd be happy to"];

fn drop_wrappers(text: &str) -> String {
    let mut t = text.trim().to_owned();
    // Openers, possibly two in a row ("Great question! Certainly, ...").
    for _ in 0..2 {
        let lower = t.to_lowercase();
        let Some(o) = OPENERS.iter().find(|o| lower.starts_with(**o)) else { break };
        let rest = &t[o.len()..];
        let Some(p) = rest.chars().next().filter(|c| matches!(c, '!' | '.' | ',')) else { break };
        let rest = rest[p.len_utf8()..].trim_start();
        if rest.is_empty() {
            break;
        }
        t = capitalise(rest);
    }
    // A sign-off as the last sentence (or line), when something comes before it.
    let cut = t.trim_end().trim_end_matches(['!', '.', '?', ' ', '😊', '🙂']).len();
    let start = t[..cut].rfind(['.', '!', '?', '\n']).map(|i| i + 1);
    if let Some(s) = start
        && SIGN_OFFS.iter().any(|w| t[s..].to_lowercase().contains(w))
        && !t[..s].trim().is_empty()
    {
        t.truncate(s);
    }
    t.trim().to_owned()
}

fn capitalise(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// Hard rules ("never bends on") as a system block: one per line, said as
/// things the character won't give up, which held under pushback where a
/// card alone caved.
pub fn rules_block(rules: &str) -> Option<String> {
    let lines: Vec<String> = rules
        .lines()
        .map(|l| l.trim().trim_start_matches(['-', '*', '•']).trim())
        .filter(|l| !l.is_empty())
        .map(|l| format!("- {l}"))
        .collect();
    (!lines.is_empty()).then(|| format!("Things you never bend on, however hard someone pushes, and why:\n{}", lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dashes_become_commas() {
        assert_eq!(clean("I tried it — it broke."), "I tried it, it broke.");
        assert_eq!(clean("Sure—why not"), "Sure, why not");
        assert_eq!(clean("pages 1–2 -- done"), "pages 1–2, done");
        assert_eq!(clean("Wait — no, really."), "Wait, no, really.");
        assert_eq!(clean("Ok: — fine"), "Ok: fine");
    }

    #[test]
    fn code_and_quotes_stay() {
        assert_eq!(clean("run `a — b` now — ok"), "run `a — b` now, ok");
        assert_eq!(clean("> he said — this\nno — that"), "> he said — this\nno, that");
        assert_eq!(clean("```\nx — y\n```"), "```\nx — y\n```");
    }

    #[test]
    fn wrappers_go() {
        assert_eq!(clean("Great question! It's the cache."), "It's the cache.");
        assert_eq!(clean("Certainly, the cache."), "The cache.");
        assert_eq!(clean("It's the cache. Hope this helps!"), "It's the cache.");
        assert_eq!(clean("It's the cache.\nLet me know if you need more 😊"), "It's the cache.");
        // Only one, or part of the point: kept.
        assert_eq!(clean("Hope this helps!"), "Hope this helps!");
        assert_eq!(clean("Of course not, that's wrong."), "Of course not, that's wrong.");
        assert_eq!(clean("Feel free to ignore me, but it's the cache."), "Feel free to ignore me, but it's the cache.");
    }

    #[test]
    fn rules_are_listed() {
        assert_eq!(rules_block(" \n"), None);
        assert_eq!(rules_block("- a\nb").unwrap().lines().skip(1).collect::<Vec<_>>(), ["- a", "- b"]);
    }
}
