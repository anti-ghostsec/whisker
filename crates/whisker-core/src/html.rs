//! Reading bits of HTML (formatted messages, room topics, web pages)
//! without a full parser: one tag walker, one entity decoder and one
//! attribute reader, so every place turns the same HTML into the same text.

/// A piece of HTML: text between tags, or a tag.
#[derive(Debug, PartialEq)]
pub enum Piece<'a> {
    Text(&'a str),
    Tag {
        /// Lower-cased (`b`, `details`, `h1`).
        name: String,
        closing: bool,
        /// Everything between `<` and `>`, for [`attr`].
        raw: &'a str,
    },
}

/// The pieces of `html` in order. Comments are skipped; a `<` with no `>`
/// after it ends the walk.
pub fn pieces(html: &str) -> impl Iterator<Item = Piece<'_>> {
    let mut rest = html;
    std::iter::from_fn(move || {
        loop {
            if rest.is_empty() {
                return None;
            }
            let Some(lt) = rest.find('<') else {
                return Some(Piece::Text(std::mem::take(&mut rest)));
            };
            if lt > 0 {
                let text = &rest[..lt];
                rest = &rest[lt..];
                return Some(Piece::Text(text));
            }
            if rest.starts_with("<!--") {
                rest = rest.find("-->").map_or("", |e| &rest[e + 3..]);
                continue;
            }
            let Some(gt) = rest.find('>') else {
                rest = "";
                return None;
            };
            let raw = &rest[1..gt];
            rest = &rest[gt + 1..];
            let closing = raw.starts_with('/');
            let name = raw.trim_start_matches('/').chars().take_while(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_lowercase();
            return Some(Piece::Tag { name, closing, raw });
        }
    })
}

/// Text with its character references (`&amp;`, `&#x27;`, `&#39;`) as the
/// characters they stand for; anything unknown is left as written.
pub fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let end = rest[1..].find(|c: char| c == ';' || c == '&' || c.is_whitespace()).map(|e| e + 1);
        let Some(end) = end.filter(|&e| e <= 12 && rest[e..].starts_with(';')) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let ent = &rest[1..end];
        let ch = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            "mdash" => Some('—'),
            "ndash" => Some('–'),
            "hellip" => Some('…'),
            "copy" => Some('©'),
            _ => ent
                .strip_prefix("#x")
                .or_else(|| ent.strip_prefix("#X"))
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| ent.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The value of attribute `name` in a tag's text (as written: entities
/// not decoded).
pub fn attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find(name).map(|i| from + i) {
        from = i + name.len();
        // A whole attribute name, followed by `=`.
        if !lower[..i].ends_with(|c: char| c.is_whitespace()) {
            continue;
        }
        let rest = tag[from..].trim_start();
        let Some(rest) = rest.strip_prefix('=') else { continue };
        let rest = rest.trim_start();
        return Some(match rest.chars().next() {
            Some(q @ ('"' | '\'')) => rest[1..].split(q).next().unwrap_or_default().to_owned(),
            _ => rest.split(|c: char| c.is_whitespace() || c == '>' || c == '/').next().unwrap_or_default().to_owned(),
        });
    }
    None
}

/// HTML special characters escaped, for putting text into HTML.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entities_all_ways() {
        assert_eq!(decode_entities("it&#x27;s &#34;so&#34; &amp;lt; &apos;x&apos; &#39;y&#39; &bogus; & more"), "it's \"so\" &lt; 'x' 'y' &bogus; & more");
    }

    #[test]
    fn walks_tags_and_text() {
        let p: Vec<Piece> = pieces("a<b class=\"x\">b<!-- c --></B>d<").collect();
        assert_eq!(
            p,
            vec![
                Piece::Text("a"),
                Piece::Tag { name: "b".into(), closing: false, raw: "b class=\"x\"" },
                Piece::Text("b"),
                Piece::Tag { name: "b".into(), closing: true, raw: "/B" },
                Piece::Text("d"),
            ]
        );
        assert_eq!(attr("b class=\"x\"", "class").as_deref(), Some("x"));
        assert_eq!(attr("meta name=og:title content='Hi there'", "content").as_deref(), Some("Hi there"));
    }

    #[test]
    fn escapes() {
        assert_eq!(escape("<a href=\"x\">&'"), "&lt;a href=&quot;x&quot;&gt;&amp;&#39;");
    }
}
