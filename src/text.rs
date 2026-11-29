//! Entry HTML to readable text.
//!
//! Shared by the text export and anything that needs a plain-text body. Every
//! other render path hands the raw HTML to the browser, so nothing here may
//! assume the input is well formed.

/// Tags whose boundaries separate words once the markup is gone.
const BLOCK_TAGS: &[&str] = &[
    "address", "article", "aside", "blockquote", "br", "dd", "div", "dl", "dt", "figcaption",
    "figure", "footer", "h1", "h2", "h3", "h4", "h5", "h6", "header", "hr", "li", "main", "nav",
    "ol", "p", "pre", "section", "table", "tbody", "td", "tfoot", "th", "thead", "tr", "ul",
];

/// Entry HTML to readable text: script/style bodies dropped, every other tag
/// removed, block boundaries turned into spaces, entities decoded, whitespace
/// collapsed. Tables and pronunciation layout are intentionally flattened.
pub(crate) fn plain(html: &str) -> String {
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
            out.push(' ');
        }
    }
    collapse(&decode(&out))
}

/// Whitespace runs collapse to one space and never start the string.
fn collapse(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            pending = !out.is_empty();
        } else {
            if pending {
                out.push(' ');
                pending = false;
            }
            out.push(ch);
        }
    }
    out
}

/// Named and numeric character references. Unknown names stay literal.
fn decode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let hit = tail[1..]
            .find(';')
            .and_then(|end| entity(&tail[1..1 + end]).map(|ch| (ch, end)));
        match hit {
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
    use super::plain;

    #[test]
    fn drops_markup_and_keeps_words() {
        assert_eq!(plain("<b>a</b>b<div>c</div>"), "ab c");
        assert_eq!(plain("x<script>bad()</script>y"), "xy");
        assert_eq!(plain("a<!-- note -->b"), "ab");
    }

    #[test]
    fn decodes_entities() {
        assert_eq!(plain("a&amp;b"), "a&b");
        assert_eq!(plain("&amp;unknown"), "&unknown");
        assert_eq!(plain("&#65;&#x42;"), "AB");
    }

    #[test]
    fn collapses_whitespace() {
        assert_eq!(plain("  a \n\t b  "), "a b");
    }
}
