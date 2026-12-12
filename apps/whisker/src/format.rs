//! Turns a message body (Markdown-ish, as Matrix clients send it) into
//! blocks the UI draws as plain, selectable text: paragraphs, quotes, code
//! blocks and headings, with the inline Markdown markers taken out.

/// Matches `kind` in the Slint `Block` struct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Text = 0,
    Quote = 1,
    Code = 2,
    Heading = 3,
    Blank = 4,
    /// A fold's title (`<summary>`): a tap opens or closes it.
    Summary = 5,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub kind: Kind,
    /// Markdown source for Text/Quote/Heading lines, raw text for Code.
    pub source: String,
}

/// Splits a body into lines and blocks (no Slint types, so it's testable).
pub fn split(body: &str) -> Vec<Line> {
    let mut out = Vec::new();
    // An open code block: its lines, and how many backticks opened it.
    let mut code: Option<(Vec<&str>, usize)> = None;
    for raw in body.lines() {
        let trimmed = raw.trim_start();
        let ticks = trimmed.len() - trimmed.trim_start_matches('`').len();
        match code.as_mut() {
            // Closed by a line of only backticks, at least as many.
            Some((_, n)) if ticks >= *n && trimmed.trim_end().len() == ticks => {
                let (lines, _) = code.take().unwrap_or_default();
                out.push(Line { kind: Kind::Code, source: lines.join("\n") });
                continue;
            }
            Some((lines, _)) => {
                lines.push(raw);
                continue;
            }
            // Opened by three or more, but not when a backtick follows on
            // the line: ```like this``` is code in the line, not a block.
            None if ticks >= 3 && !trimmed[ticks..].contains('`') => {
                code = Some((Vec::new(), ticks));
                continue;
            }
            None => {}
        }
        let line = if raw.trim().is_empty() {
            Line { kind: Kind::Blank, source: String::new() }
        } else if let Some(q) = trimmed.strip_prefix('>') {
            Line { kind: Kind::Quote, source: q.strip_prefix(' ').unwrap_or(q).to_owned() }
        } else if let Some(h) = trimmed.strip_prefix("# ").or_else(|| trimmed.strip_prefix("## ")).or_else(|| trimmed.strip_prefix("### ")) {
            Line { kind: Kind::Heading, source: h.to_owned() }
        } else {
            Line { kind: Kind::Text, source: raw.to_owned() }
        };
        out.push(line);
    }
    if let Some((lines, _)) = code {
        // Unclosed fence: still show it as code.
        out.push(Line { kind: Kind::Code, source: lines.join("\n") });
    }
    // Collapse runs of blank lines and trim them at the ends.
    out.dedup_by(|a, b| a.kind == Kind::Blank && b.kind == Kind::Blank);
    while out.first().is_some_and(|l| l.kind == Kind::Blank) {
        out.remove(0);
    }
    while out.last().is_some_and(|l| l.kind == Kind::Blank) {
        out.pop();
    }
    out
}

/// Lines merged into selectable blocks: consecutive text lines become one
/// block (so a drag can cover a whole paragraph or list), likewise quotes.
/// Their inline Markdown (bold, italic, code…) is kept, for [`styled`].
pub fn merged(body: &str) -> Vec<Line> {
    let mut out: Vec<Line> = Vec::new();
    for l in split(body) {
        let source = match l.kind {
            Kind::Code => l.source,
            _ => prepared(&l.source),
        };
        match out.last_mut() {
            Some(prev) if prev.kind == l.kind && matches!(l.kind, Kind::Text | Kind::Quote) => {
                prev.source.push('\n');
                prev.source.push_str(&source);
            }
            _ => out.push(Line { kind: l.kind, source }),
        }
    }
    out
}

/// Where a block sits among folds (`<details>`): shown when fold `fold`
/// and fold `outer` are open (0: not in one). A summary opens `opens`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Fold {
    pub fold: u32,
    pub outer: u32,
    pub opens: u32,
}

/// [`merged`], with `<details>` / `<summary>` (as other apps send them,
/// typed into the text) made folds: the summary a line of its own, what's
/// inside hidden until it's tapped. Without them, every block is unfolded.
pub fn folded(body: &str) -> Vec<(Line, Fold)> {
    let lower = body.to_ascii_lowercase();
    if !lower.contains("<details") {
        return merged(body).into_iter().map(|l| (l, Fold::default())).collect();
    }
    let mut out = Vec::new();
    // Open folds, innermost last, and the last fold's number.
    let mut open: Vec<u32> = Vec::new();
    let mut next = 0;
    // A fold just opened whose title hasn't come yet.
    let mut untitled: Option<u32> = None;
    let place = |open: &[u32]| Fold { fold: open.last().copied().unwrap_or(0), outer: open.first().copied().unwrap_or(0), opens: 0 };
    let title = |out: &mut Vec<(Line, Fold)>, open: &[u32], id: u32, text: &str| {
        let text = styled(&prepared(text.trim())).0;
        let text = if text.trim().is_empty() { "Details".to_owned() } else { text };
        let parent = &open[..open.len().saturating_sub(1)];
        out.push((Line { kind: Kind::Summary, source: text }, Fold { opens: id, ..place(parent) }));
    };
    let mut at = 0;
    while at < body.len() {
        // The next tag of ours.
        let rest = &lower[at..];
        let found = ["<details", "</details>", "<summary"].iter().filter_map(|tag| rest.find(tag).map(|i| (i, *tag))).min();
        let (i, tag) = found.unwrap_or((rest.len(), ""));
        let text = &body[at..at + i];
        if !text.trim().is_empty() {
            if let Some(id) = untitled.take() {
                title(&mut out, &open, id, "");
            }
            let here = place(&open);
            out.extend(merged(text).into_iter().map(|l| (l, here)));
        }
        at += i;
        if tag.is_empty() {
            break;
        }
        let end = lower[at..].find('>').map_or(body.len(), |e| at + e + 1);
        match tag {
            "<details" => {
                if let Some(id) = untitled.take() {
                    title(&mut out, &open, id, "");
                }
                next += 1;
                open.push(next);
                untitled = Some(next);
                at = end;
            }
            "</details>" => {
                if let Some(id) = untitled.take() {
                    title(&mut out, &open, id, "");
                }
                open.pop();
                at = end;
            }
            _ => {
                let close = lower[end..].find("</summary>").map_or(body.len(), |c| end + c);
                let id = untitled.take().unwrap_or_else(|| {
                    // A summary outside a fold's start: a fold of its own.
                    next += 1;
                    open.push(next);
                    next
                });
                title(&mut out, &open, id, &body[end.min(close)..close]);
                at = (close + "</summary>".len()).min(body.len());
            }
        }
    }
    if let Some(id) = untitled {
        title(&mut out, &open, id, "");
    }
    out
}

/// Markdown inline syntax to plain text: `[t](url)` → `t (url)`, list
/// markers → bullets, and the markers of bold, italic, struck-out text and
/// code dropped.
#[cfg(test)]
pub fn plain_inline(s: &str) -> String {
    styled(&prepared(s)).0
}

/// List markers → bullets and `[t](url)` → `t (url)`; bold, italic and
/// the like stay as written.
fn prepared(s: &str) -> String {
    let mut line = s.to_owned();
    let trimmed = line.trim_start();
    let indent = line.len() - trimmed.len();
    if let Some(rest) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")).or_else(|| trimmed.strip_prefix("+ ")) {
        line = format!("{}• {rest}", &line[..indent]);
    }
    // Links: [text](url)
    let mut out = String::with_capacity(line.len());
    let mut rest = line.as_str();
    while let Some(open) = rest.find('[') {
        let Some(close) = rest[open..].find("](").map(|i| open + i) else { break };
        let Some(end) = rest[close..].find(')').map(|i| close + i) else { break };
        let (text, url) = (&rest[open + 1..close], &rest[close + 2..end]);
        out.push_str(&rest[..open]);
        if text == url || text.is_empty() {
            out.push_str(url);
        } else {
            out.push_str(&format!("{text} ({url})"));
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

/// A paragraph's inline Markdown (as people type it and other apps show
/// it: **bold**, *italic*, ~~struck out~~, `code`), read the way Markdown
/// reads it: as plain text, and as Markdown for a Slint `StyledText` with
/// only those styles and web links, everything else shown as written.
/// The second is `None` when there's nothing to style or link.
pub fn styled(text: &str) -> (String, Option<String>) {
    styled_with(text, &[])
}

/// [`styled`], with people made links too: the names in `people` (shown
/// name, user id: a message's mentions) and any full user id written out
/// (`@someone:server`), each linking to `https://matrix.to/#/@…`.
pub fn styled_with(text: &str, people: &[(String, String)]) -> (String, Option<String>) {
    use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
    // Only inline Markdown: what would start a block (a heading, list,
    // quote, rule, code block) or be HTML, a Markdown link or an entity is
    // escaped first, and every line stays a line.
    let mut input = String::with_capacity(text.len() + 16);
    for (n, line) in text.split('\n').enumerate() {
        if n > 0 {
            input.push_str("\\\n");
        }
        let body = line.trim_start_matches([' ', '\t']);
        // Leading spaces kept as spaces, not as an indented code block.
        for _ in 0..line.len() - body.len() {
            input.push_str("&#32;");
        }
        let digits = body.len() - body.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let rule = body.chars().all(|c| matches!(c, '*' | '_' | '-' | '=' | ' '));
        for (i, c) in body.char_indices() {
            let first = i == 0;
            let escape = match c {
                '<' | '>' | '&' | '[' | ']' | '!' | '#' | '|' => true,
                '-' | '+' | '=' => first,
                '*' | '_' => first && (rule || body[1..].starts_with(' ')),
                '~' => first && body.starts_with("~~~"),
                '.' | ')' => digits > 0 && i == digits,
                _ => false,
            };
            if escape {
                input.push('\\');
            }
            input.push(c);
        }
    }
    let (mut plain, mut rich, mut any) = (String::new(), String::new(), false);
    // Text comes in pieces; links are looked for in all of it at once.
    let mut pending = String::new();
    let flush = |pending: &mut String, plain: &mut String, rich: &mut String, any: &mut bool| {
        plain.push_str(pending);
        *any |= push_linked(rich, pending, people);
        pending.clear();
    };
    for ev in Parser::new_ext(&input, Options::ENABLE_STRIKETHROUGH) {
        match ev {
            Event::Text(t) => {
                pending.push_str(&t);
                continue;
            }
            Event::SoftBreak | Event::HardBreak => {
                flush(&mut pending, &mut plain, &mut rich, &mut any);
                plain.push('\n');
                rich.push_str("\\\n");
                continue;
            }
            _ => flush(&mut pending, &mut plain, &mut rich, &mut any),
        }
        let marker = match ev {
            Event::Code(t) => {
                plain.push_str(&t);
                // Fenced by more backticks than it has in a row.
                let run = t.split(|c| c != '`').map(str::len).max().unwrap_or(0);
                let fence = "`".repeat(run + 1);
                let pad = if t.starts_with(['`', ' ']) || t.ends_with(['`', ' ']) { " " } else { "" };
                rich.push_str(&format!("{fence}{pad}{t}{pad}{fence}"));
                any = true;
                continue;
            }
            Event::Start(Tag::Strong) | Event::End(TagEnd::Strong) => "**",
            Event::Start(Tag::Emphasis) | Event::End(TagEnd::Emphasis) => "*",
            Event::Start(Tag::Strikethrough) | Event::End(TagEnd::Strikethrough) => "~~",
            _ => continue,
        };
        rich.push_str(marker);
        any = true;
    }
    flush(&mut pending, &mut plain, &mut rich, &mut any);
    (plain, any.then_some(rich))
}

/// Adds `text` to Slint Markdown `out`: its web addresses as links,
/// everything else escaped, so shown exactly as written. Whether it had a
/// link.
fn push_linked(out: &mut String, text: &str, people: &[(String, String)]) -> bool {
    fn plain(out: &mut String, t: &str) {
        for (n, line) in t.split('\n').enumerate() {
            if n > 0 {
                // A hard line break: lines stay lines.
                out.push_str("\\\n");
            }
            for c in line.chars() {
                // Spaces starting a line stay spaces, not a code block.
                if c == ' ' && (out.is_empty() || out.ends_with('\n') || out.ends_with("&#32;")) {
                    out.push_str("&#32;");
                    continue;
                }
                if c.is_ascii_punctuation() {
                    out.push('\\');
                }
                out.push(c);
            }
        }
    }
    let mut at = 0;
    let mut any = false;
    // Web addresses, then people where no address is.
    let mut ranges: Vec<(std::ops::Range<usize>, Option<String>)> = link_ranges(text).into_iter().map(|r| (r, None)).collect();
    for (r, user) in people_ranges(text, people) {
        if !ranges.iter().any(|(o, _)| o.start < r.end && r.start < o.end) {
            ranges.push((r, Some(user)));
        }
    }
    ranges.sort_by_key(|(r, _)| r.start);
    for (r, user) in ranges {
        // Shown exactly as it will open: the parsed address (look-alike
        // letters in the name as punycode, `xn--…`). The link target is
        // escaped too, so Markdown can't turn `&#64;` or the like into
        // something else when it's clicked. A person: shown as written.
        let (shown, url) = match user {
            Some(u) => (text[r.clone()].to_owned(), format!("https://matrix.to/#/{u}")),
            None => {
                let Some(url) = clean_link(&text[r.clone()]) else { continue };
                (url.clone(), url)
            }
        };
        plain(out, &text[at..r.start]);
        out.push('[');
        plain(out, &shown);
        out.push_str("](<");
        for c in url.chars() {
            if c.is_ascii_punctuation() {
                out.push('\\');
            }
            out.push(c);
        }
        out.push_str(">)");
        at = r.end;
        any = true;
    }
    plain(out, &text[at..]);
    any
}

/// Where people are named in `text`: each of `people`'s names (shown name,
/// user id) standing as a word of its own, and every full user id written
/// out (`@name:server`). Byte ranges with the user id, in no order.
fn people_ranges(text: &str, people: &[(String, String)]) -> Vec<(std::ops::Range<usize>, String)> {
    let mut out: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    let word_edge = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric() && c != '_');
    let add = |r: std::ops::Range<usize>, user: String, out: &mut Vec<(std::ops::Range<usize>, String)>| {
        if !out.iter().any(|(o, _)| o.start < r.end && r.start < o.end) {
            out.push((r, user));
        }
    };
    // Full user ids first: `@` after a space or the start, up to the end
    // of the server name.
    for (i, _) in text.match_indices('@') {
        if !text[..i].chars().next_back().is_none_or(|c| c.is_whitespace() || "(<\"'[".contains(c)) {
            continue;
        }
        let len = text[i..].find(|c: char| c.is_whitespace() || "<>\"'(),;!?".contains(c)).unwrap_or(text.len() - i);
        let raw = text[i..i + len].trim_end_matches(['.', ':', ']']);
        if raw.contains(':') && matrix_sdk::ruma::UserId::parse(raw).is_ok() {
            add(i..i + raw.len(), raw.to_owned(), &mut out);
        }
    }
    for (name, user) in people {
        if !user.starts_with('@') || name.trim().is_empty() {
            continue;
        }
        for (i, _) in text.match_indices(name.as_str()) {
            let end = i + name.len();
            if word_edge(text[..i].chars().next_back()) && word_edge(text[end..].chars().next()) {
                add(i..end, user.clone(), &mut out);
            }
        }
    }
    out
}

/// Where the web addresses in `text` are: byte ranges, in order.
fn link_ranges(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(off) = text[i..].find("http") {
        let start = i + off;
        let tail = &text[start..];
        let boundary = text[..start].chars().next_back().is_none_or(|c| c.is_whitespace() || "(<\"'[".contains(c));
        if boundary && (tail.starts_with("https://") || tail.starts_with("http://")) {
            let len = tail.find(|c: char| c.is_whitespace() || c == '<' || c == '>' || c == '"').unwrap_or(tail.len());
            let mut url = &tail[..len];
            // Sentence punctuation after it isn't part of it; nor is a
            // closing bracket it didn't open.
            loop {
                let trimmed = url.trim_end_matches(['.', ',', '!', '?', ';', ':', '\'', ']']);
                let trimmed = if trimmed.ends_with(')') && !trimmed.contains('(') { &trimmed[..trimmed.len() - 1] } else { trimmed };
                if trimmed.len() == url.len() {
                    break;
                }
                url = trimmed;
            }
            if url.len() > "https://".len() {
                out.push(start..start + url.len());
                i = start + url.len();
                continue;
            }
        }
        i = start + 4;
    }
    out
}

/// A web address as it really is: parsed and written back out (the host
/// in punycode when it has non-ASCII letters, which can look like others).
/// `None` for one that isn't a plain http(s) address.
pub fn clean_link(raw: &str) -> Option<String> {
    let u = url::Url::parse(raw).ok()?;
    matches!(u.scheme(), "http" | "https").then(|| u.as_str().to_owned()).filter(|_| u.host_str().is_some())
}

/// Web links in a message, for "Open link" in the right-click menu.
pub fn links(body: &str) -> Vec<String> {
    let mut found = Vec::new();
    for word in body.split(|c: char| c.is_whitespace() || c == '(' || c == ')' || c == '<' || c == '>') {
        if (word.starts_with("https://") || word.starts_with("http://")) && !found.iter().any(|f| f == word) {
            // As it will really open (punycode for look-alike letters).
            let raw = word.trim_end_matches(['.', ',', '!', '?', ';', ':', '"', '\'', ']']);
            if let Some(u) = clean_link(raw).filter(|u| !found.contains(u)) {
                found.push(u);
            }
        }
    }
    found.truncate(5);
    found
}

#[cfg(test)]
mod merged_tests {
    use super::*;

    #[test]
    fn details_become_folds() {
        let f = folded("Look:\n<details>\n<summary>Spoilers</summary>\n\nIt was **him**.\n</details>\nAfter");
        let got: Vec<(Kind, &str, Fold)> = f.iter().map(|(l, f)| (l.kind, l.source.as_str(), *f)).collect();
        assert_eq!(got[0], (Kind::Text, "Look:", Fold::default()));
        assert_eq!(got[1], (Kind::Summary, "Spoilers", Fold { fold: 0, outer: 0, opens: 1 }));
        assert_eq!(got[2], (Kind::Text, "It was **him**.", Fold { fold: 1, outer: 1, opens: 0 }));
        assert_eq!(got[3], (Kind::Text, "After", Fold::default()));
        // On one line, no summary, nested.
        let f = folded("<details><summary>A</summary>x<details>y</details></details>");
        let got: Vec<(Kind, &str, Fold)> = f.iter().map(|(l, f)| (l.kind, l.source.as_str(), *f)).collect();
        assert_eq!(
            got,
            [
                (Kind::Summary, "A", Fold { fold: 0, outer: 0, opens: 1 }),
                (Kind::Text, "x", Fold { fold: 1, outer: 1, opens: 0 }),
                (Kind::Summary, "Details", Fold { fold: 1, outer: 1, opens: 2 }),
                (Kind::Text, "y", Fold { fold: 2, outer: 1, opens: 0 }),
            ]
        );
        assert_eq!(folded("no folds").len(), 1);
    }

    fn rich(t: &str) -> Option<String> {
        styled(t).1
    }

    #[test]
    fn links_become_markdown_links() {
        assert_eq!(rich("no links here"), None);
        assert_eq!(rich("see https://a.org/x."), Some("see [https\\:\\/\\/a\\.org\\/x](<https\\:\\/\\/a\\.org\\/x>)\\.".to_owned()));
        // Everything else is shown as written: no HTML, no Markdown links.
        let md = rich("<b> [x](https://c.org) (https://b.org)").unwrap();
        assert!(md.starts_with("\\<b\\> \\[x\\]\\("), "{md}");
        assert!(md.ends_with("](<https\\:\\/\\/b\\.org\\/>)\\)"), "{md}");
        assert_eq!(link_ranges("x https://w.org/a_(b) y").len(), 1);
        assert_eq!(&"x https://w.org/a_(b) y"[link_ranges("x https://w.org/a_(b) y")[0].clone()], "https://w.org/a_(b)");
        assert!(link_ranges("nohttps://x.org").is_empty());
        // What's shown is what opens: no entity tricks, and look-alike
        // letters in punycode.
        let md = rich("https://bank.com&#64;evil.example").unwrap();
        assert!(!md.contains("&#64;evil"), "{md}");
        assert!(md.contains(r"[https\:\/\/bank\.com\&\/\#64\;evil\.example](<https\:\/\/bank\.com\&\/\#64\;evil\.example>)"), "{md}");
        let md = rich("https://аpple.com/").unwrap();
        assert!(md.contains("xn\\-\\-"), "{md}");
        assert!(!md.contains('а'), "{md}");
        // A link in the middle of underscores is still one link.
        let md = rich("see https://x.org/a_b_c now").unwrap();
        assert!(md.contains("a\\_b\\_c>)"), "{md}");
    }

    #[test]
    fn bold_italic_and_code_are_drawn() {
        let people = [("Ann Lee".to_owned(), "@ann:x.org".to_owned()), (":wave:".to_owned(), "mxc://x.org/w".to_owned())];
        let (plain, rich) = styled_with("Welcome Ann Lee! Say hi to @bob:x.org.", &people);
        assert_eq!(plain, "Welcome Ann Lee! Say hi to @bob:x.org.");
        let rich = rich.unwrap();
        assert!(rich.contains("[Ann Lee](<https\\:\\/\\/matrix\\.to\\/\\#\\/\\@ann\\:x\\.org>)"), "{rich}");
        assert!(rich.contains("\\@bob\\:x\\.org](<https\\:\\/\\/matrix\\.to\\/\\#\\/\\@bob\\:x\\.org>)\\."), "{rich}");
        // Not inside other words, not emoji, not an email address.
        assert_eq!(styled_with("Ann Leeds wrote to ann@x.org :wave:", &people).1, None);
        assert_eq!(styled("***both***"), ("both".to_owned(), Some("***both***".to_owned())));
        assert_eq!(styled("an *em* and **strong**").0, "an em and strong");
        assert_eq!(styled("~~gone~~ and `x * y`"), ("gone and x * y".to_owned(), Some("~~gone~~ and `x * y`".to_owned())));
        assert_eq!(styled("snake_case_name stays").1, None);
        assert_eq!(styled("2 * 3 * 4").1, None);
        // Nothing turns into a block: lists, numbers, rules, quotes.
        assert_eq!(styled("1. one\n* two\n---\n> no"), ("1. one\n* two\n---\n> no".to_owned(), None));
        assert_eq!(styled("  indented"), ("  indented".to_owned(), None));
        assert_eq!(styled("a\n**b**").1.as_deref(), Some("a\\\n**b**"));
        let md = styled("    **deep**").1.unwrap();
        assert!(md.starts_with("&#32;&#32;&#32;&#32;**"), "{md}");
        // A code span with backticks in it.
        assert_eq!(styled("`` a`b ``").1.as_deref(), Some("``a`b``"));
        assert!(slint::StyledText::from_markdown(&styled("***x*** `y` ~~z~~ https://a.org").1.unwrap()).is_ok());
    }

    #[test]
    fn splits_blocks() {
        let l = split("hi **there**\n\n\n> quoted\n> more\n```\nlet x = 1;\n\n```\n# Title\n- item");
        let kinds: Vec<_> = l.iter().map(|l| l.kind).collect();
        assert_eq!(
            kinds,
            [Kind::Text, Kind::Blank, Kind::Quote, Kind::Quote, Kind::Code, Kind::Heading, Kind::Text]
        );
        assert_eq!(l[2].source, "quoted");
        assert_eq!(l[4].source, "let x = 1;\n");
        assert_eq!(l[5].source, "Title");
        // ```x``` on one line is code in the line, not a code block.
        assert_eq!(split("```test```"), [Line { kind: Kind::Text, source: "```test```".into() }]);
        assert_eq!(styled("```test```"), ("test".to_owned(), Some("`test`".to_owned())));
        let l = split("````\n```\nstill code\n````\nafter");
        assert_eq!(l[0], Line { kind: Kind::Code, source: "```\nstill code".into() });
        assert_eq!(l[1].kind, Kind::Text);
    }

    #[test]
    fn merges_and_strips() {
        let m = merged("hi **bold** and `code`\n- one\n- two\n> q1\n> q2\n```\nx\n```");
        assert_eq!(m.len(), 3);
        assert_eq!(m[0].source, "hi **bold** and `code`\n• one\n• two");
        assert_eq!(plain_inline("hi **bold** and `code`"), "hi bold and code");
        assert_eq!(m[1].source, "q1\nq2");
        assert_eq!(m[2].kind, Kind::Code);
        assert_eq!(plain_inline("see [docs](https://x.org) now"), "see docs (https://x.org) now");
        assert_eq!(links("go to https://a.org/x. or (https://b.org)"), vec!["https://a.org/x", "https://b.org/"]);
    }
}
