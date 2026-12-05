//! Pure string helpers: entry HTML to plain text, entity decoding, snippets,
//! and the CJK test the search layers share.
//!
//! Nothing here knows about dictionaries, providers or JSON. That keeps the
//! tool layer, `reverse` and `plan` from importing each other's internals.

/// Characters kept on each side of a text match.
pub(crate) const SNIPPET_RADIUS: usize = 80;
/// Snippet length for search rows; shorter than a full entry read.
pub(crate) const SNIPPET_CHARS: usize = 600;

pub(crate) fn is_cjk(ch: char) -> bool {
    matches!(ch, '\u{4e00}'..='\u{9fff}')
}

/// A window around the first match, or the head of the text when it is absent.
pub(crate) fn snippet_at(text: &str, needle: &str) -> String {
    let lower = text.to_lowercase();
    let Some(pos) = lower.find(needle) else {
        return truncate(text, SNIPPET_RADIUS * 2).0;
    };
    let start = floor_boundary(text, pos.saturating_sub(SNIPPET_RADIUS));
    let end = ceil_boundary(text, (pos + needle.len() + SNIPPET_RADIUS).min(text.len()));
    format!("…{}…", text[start..end].trim())
}

fn floor_boundary(text: &str, mut at: usize) -> usize {
    while at > 0 && !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

fn ceil_boundary(text: &str, mut at: usize) -> usize {
    let len = text.len();
    at = at.min(len);
    while at < len && !text.is_char_boundary(at) {
        at += 1;
    }
    at
}

/// At most `max` characters, and whether the tail was cut.
pub(crate) fn truncate(text: &str, max: usize) -> (String, bool) {
    match text.char_indices().nth(max) {
        Some((at, _)) => (text[..at].to_string(), true),
        None => (text.to_string(), false),
    }
}

/// The first labelled definition block ("解释", "释义", "含义"), or None when the
/// entry has no such labels and the whole body is the definition.
pub(crate) fn definition_region(raw: &str) -> Option<&str> {
    for label in ["解释", "释义", "含义"] {
        let Some(at) = raw.find(label) else {
            continue;
        };
        let after = &raw[at + label.len()..];
        // End of the label element, then the opening tag of its content block.
        let Some(label_end) = after.find('>') else {
            continue;
        };
        let rest = &after[label_end + 1..];
        let Some(tag_end) = rest.find('>') else {
            continue;
        };
        let body = &rest[tag_end + 1..];
        let Some(close) = body.find("</div>") else {
            continue;
        };
        return Some(&body[..close]);
    }
    None
}

/// Tags whose boundaries separate words once the markup is gone.
const BLOCK_TAGS: &[&str] = &[
    "address", "article", "aside", "blockquote", "br", "dd", "div", "dl", "dt", "figcaption",
    "figure", "footer", "h1", "h2", "h3", "h4", "h5", "h6", "header", "hr", "li", "main", "nav",
    "ol", "p", "pre", "section", "table", "tbody", "td", "tfoot", "th", "thead", "tr", "ul",
];

/// Entry HTML to readable text: script/style bodies dropped, every other tag
/// removed, block boundaries turned into spaces, entities decoded, whitespace
/// collapsed. Tables and pronunciation layout are intentionally flattened.
pub(crate) fn strip_html(html: &str) -> String {
    strip_html_with(html, ' ')
}

/// Same conversion, but a block boundary becomes a newline. A printed entry
/// needs the labels on their own lines; the tool layer wants one flat line.
pub(crate) fn strip_html_lines(html: &str) -> String {
    let text = strip_html_with(html, '\n');
    let mut out = String::with_capacity(text.len());
    for line in text.split('\n') {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
    }
    out
}

fn strip_html_with(html: &str, block_sep: char) -> String {
    let mut out = String::with_capacity(html.len().min(8192));
    let mut i = 0;
    while i < html.len() {
        match html[i..].find('<') {
            None => {
                out.push_str(&html[i..]);
                break;
            }
            Some(at) => {
                out.push_str(&html[i..i + at]);
                i += at;
            }
        }
        if html[i..].starts_with("<!--") {
            match html[i + 4..].find("-->") {
                Some(end) => {
                    i += 4 + end + 3;
                    continue;
                }
                None => break,
            }
        }
        let Some(end) = html[i..].find('>') else {
            out.push_str(&html[i..]);
            break;
        };
        let tag = &html[i + 1..i + end];
        i += end + 1;
        let closing = tag.trim_start().starts_with('/');
        let name = tag
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if name.is_empty() {
            continue;
        }
        if !closing && (name == "script" || name == "style") {
            // `html[i..]` starts after the opening tag; skip its body and end.
            let close = format!("</{name}");
            match html[i..].to_ascii_lowercase().find(&close) {
                Some(at) => {
                    let after = i + at + close.len();
                    match html[after..].find('>') {
                        Some(end) => i = after + end + 1,
                        None => break,
                    }
                }
                None => break,
            }
            continue;
        }
        if BLOCK_TAGS.contains(&name.as_str()) {
            out.push(block_sep);
        }
    }
    let decoded = decode_entities(&out);
    if block_sep == '\n' {
        decoded
    } else {
        collapse_whitespace(&decoded)
    }
}

fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let decoded = tail[1..]
            .find(';')
            .and_then(|end| entity(&tail[1..1 + end]).map(|ch| (ch, end)));
        match decoded {
            Some((ch, end)) => {
                out.push_str(&ch);
                rest = &tail[end + 2..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// One named or numeric entity, without `&` and `;`.
fn entity(name: &str) -> Option<String> {
    if let Some(digits) = name.strip_prefix('#') {
        let code = match digits.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok(),
            None => digits.parse::<u32>().ok(),
        };
        return code.and_then(char::from_u32).map(String::from);
    }
    let ch = match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" | "ensp" | "emsp" => ' ',
        "mdash" => '—',
        "ndash" => '–',
        "hellip" => '…',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        "laquo" => '«',
        "raquo" => '»',
        "middot" => '·',
        "bull" => '•',
        "copy" => '©',
        "reg" => '®',
        "times" => '×',
        "divide" => '÷',
        "deg" => '°',
        _ => return None,
    };
    Some(ch.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_tags_and_entities() {
        assert_eq!(
            strip_html("<p>Dutch&nbsp;oven &amp; <b>wife</b></p>"),
            "Dutch oven & wife"
        );
        assert_eq!(strip_html("甲<br>乙"), "甲 乙");
        assert_eq!(strip_html("&#65;&#x4e2d;&unknown;"), "A中&unknown;");
        assert_eq!(strip_html("<div>a</div><div>b</div>"), "a b");
    }

    #[test]
    fn drops_script_and_style_bodies() {
        let html = "<style>p{color:red}</style><p>正文</p><script>alert('x &amp; y')</script>尾";
        assert_eq!(strip_html(html), "正文 尾");
        assert_eq!(strip_html("<SCRIPT>bad()</SCRIPT>ok"), "ok");
    }

    #[test]
    fn definition_region_stops_before_examples() {
        let raw = concat!(
            "<div class=\"chengyu\">穷而后工</div>",
            "<div class=\"biaoti\">解释</div>",
            "<div class=\"neirong\">工：精巧。文人越是穷困越写得好。</div>",
            "<div class=\"biaoti\">示例</div>",
            "<div class=\"neirong\">例子里出现了文。</div>"
        );
        let got = definition_region(raw).expect("labelled definition");
        assert!(got.contains("穷困"), "{got}");
        assert!(!got.contains("例子"), "{got}");
        assert_eq!(definition_region("<p>没有小标题的词条</p>"), None);
    }

    #[test]
    fn truncates_at_character_boundary() {
        let long = "字".repeat(1201);
        let (text, truncated) = truncate(&long, 1200);
        assert!(truncated);
        assert_eq!(text.chars().count(), 1200);
        let (text, truncated) = truncate("short", 1200);
        assert!(!truncated);
        assert_eq!(text, "short");
    }
}
