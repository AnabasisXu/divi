//! Entry HTML to terminal text, driven by the dictionary's own CSS.
//!
//! This is not a browser and not a CSS engine. It reads only what a terminal
//! can honour: colours, bold/italic/underline/strike, `display:none`,
//! `display:block`, `::before`/`::after` text, and class names that mark the
//! entry's structure (headword, part of speech, sense, example, translation).
//!
//! Selectors match by their last compound (`div.sense span.zh` matches
//! `span.zh`); descendant combinators are flattened, not evaluated. Layout
//! properties (margin, padding, width, font-size) are dropped.

use std::collections::HashMap;

use crate::text::decode_entities;

/// One terminal-representable colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rgb(pub u8, pub u8, pub u8);

/// The style subset the renderer understands. Flags are additive (there is no
/// reset model); colours are last-writer-wins.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct TermStyle {
    pub fg: Option<Rgb>,
    pub bg: Option<Rgb>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub hidden: bool,
    pub block: bool,
}

impl TermStyle {
    fn merge(&mut self, other: &TermStyle) {
        if other.fg.is_some() {
            self.fg = other.fg;
        }
        if other.bg.is_some() {
            self.bg = other.bg;
        }
        self.bold |= other.bold;
        self.italic |= other.italic;
        self.underline |= other.underline;
        self.strike |= other.strike;
        self.hidden |= other.hidden;
        self.block |= other.block;
    }
}

#[derive(Clone, Debug, Default)]
struct Rule {
    style: TermStyle,
    before: Option<String>,
    after: Option<String>,
}

/// CSS rules indexed by `(tag, class)`; an empty string means "any".
#[derive(Clone, Debug, Default)]
pub(crate) struct StyleTable {
    rules: HashMap<(String, String), Rule>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pseudo {
    None,
    Before,
    After,
    Drop,
}

impl StyleTable {
    pub(crate) fn parse(css: &str) -> StyleTable {
        // Some dictionaries ship the file with the HTML `<style>` wrapper still
        // around it (成语 does).
        let css = strip_style_wrappers(css);
        let css = strip_comments(&css);
        let mut table = StyleTable::default();
        let mut pos = 0;
        while pos < css.len() {
            let Some(open_rel) = css[pos..].find('{') else {
                break;
            };
            let open = pos + open_rel;
            let prefix = &css[pos..open];
            let selector = prefix.trim();
            let Some(close) = matching_brace(&css, open) else {
                break;
            };
            // A statement at-rule (`@charset`, `@import`) has no block; drop
            // just the statement and keep reading.
            if selector.starts_with('@') {
                if let Some(semi) = prefix.rfind(';') {
                    pos += semi + 1;
                } else {
                    // Block at-rule (@media, @font-face, @keyframes): the whole
                    // block is skipped, including anything nested inside it.
                    pos = close + 1;
                }
                continue;
            }
            let body = &css[open + 1..close];
            pos = close + 1;
            let (style, content) = parse_body(body);
            for selector in selector.split(',') {
                let Some((tag, class, pseudo)) = parse_selector(selector) else {
                    continue;
                };
                let entry = table.rules.entry((tag, class)).or_default();
                match pseudo {
                    Pseudo::None => entry.style.merge(&style),
                    Pseudo::Before => {
                        if content.is_some() {
                            entry.before = content.clone();
                        }
                    }
                    Pseudo::After => {
                        if content.is_some() {
                            entry.after = content.clone();
                        }
                    }
                    Pseudo::Drop => {}
                }
            }
        }
        table
    }

    /// Layer a later sheet over this one. A rule's text content is a single
    /// value, so the later sheet replaces it; style flags merge additively,
    /// matching how one entry's declarations stack.
    fn extend(&mut self, other: StyleTable) {
        for (key, rule) in other.rules {
            let entry = self.rules.entry(key).or_default();
            entry.style.merge(&rule.style);
            if rule.before.is_some() {
                entry.before = rule.before;
            }
            if rule.after.is_some() {
                entry.after = rule.after;
            }
        }
    }

    fn resolve(&self, tag: &str, classes: &[&str]) -> (TermStyle, Option<String>, Option<String>) {
        let mut out = TermStyle::default();
        let mut before = None;
        let mut after = None;
        let mut apply = |rule: &Rule| {
            out.merge(&rule.style);
            if rule.before.is_some() {
                before = rule.before.clone();
            }
            if rule.after.is_some() {
                after = rule.after.clone();
            }
        };
        if let Some(rule) = self.rules.get(&(tag.to_string(), String::new())) {
            apply(rule);
        }
        for class in classes {
            for key in [
                (String::new(), class.to_string()),
                (tag.to_string(), class.to_string()),
            ] {
                if let Some(rule) = self.rules.get(&key) {
                    apply(rule);
                }
            }
        }
        (out, before, after)
    }
}

fn strip_style_wrappers(css: &str) -> String {
    let mut out = css.to_string();
    loop {
        let lower = out.to_ascii_lowercase();
        let Some(start) = lower.find("<style") else {
            break;
        };
        let Some(open_end) = lower[start..].find('>') else {
            break;
        };
        let body_start = start + open_end + 1;
        let Some(close) = lower[body_start..].find("</style") else {
            break;
        };
        let body = out[body_start..body_start + close].to_string();
        out.replace_range(start..body_start + close, &body);
        // Drop the stray closing tag as well.
        if let Some(pos) = out.to_ascii_lowercase().find("</style") {
            if let Some(end) = out[pos..].find('>') {
                out.replace_range(pos..pos + end + 1, "");
            }
        }
    }
    out
}

/// Index of the `}` that closes the `{` at `open`, tracking nesting and
/// quoted strings (a `content: "}"` must not end the block).
fn matching_brace(css: &str, open: usize) -> Option<usize> {
    let bytes = css.as_bytes();
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    let mut i = open;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'{' => depth += 1,
                b'}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            },
        }
        i += 1;
    }
    None
}

fn strip_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(start) = rest.find("/*") {
        out.push_str(&rest[..start]);
        match rest[start + 2..].find("*/") {
            Some(end) => rest = &rest[start + 2 + end + 2..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// Parse one selector into `(tag, class, pseudo)`. Only the last compound of a
/// descendant selector is kept; ids, attributes and other pseudo-classes are
/// rejected because the terminal cannot express them.
fn parse_selector(selector: &str) -> Option<(String, String, Pseudo)> {
    let last = selector.split_whitespace().last()?.trim();
    let (last, pseudo) = if let Some(s) = last.strip_suffix("::before").or_else(|| last.strip_suffix(":before")) {
        (s, Pseudo::Before)
    } else if let Some(s) = last.strip_suffix("::after").or_else(|| last.strip_suffix(":after")) {
        (s, Pseudo::After)
    } else if last.contains(':') {
        (last, Pseudo::Drop)
    } else {
        (last, Pseudo::None)
    };
    if last.is_empty() || last.contains(['#', '*', '[', ']', '(', ')', '>', '+', '~', '@', ':', ' ']) {
        return None;
    }
    let (tag, class) = match last.find('.') {
        Some(0) => ("", last[1..].split('.').next().unwrap_or("")),
        Some(i) => (&last[..i], last[i + 1..].split('.').next().unwrap_or("")),
        None => (last, ""),
    };
    if tag.is_empty() && class.is_empty() {
        return None;
    }
    Some((tag.to_ascii_lowercase(), class.to_ascii_lowercase(), pseudo))
}

fn parse_body(body: &str) -> (TermStyle, Option<String>) {
    let mut style = TermStyle::default();
    let mut content = None;
    for declaration in body.split(';') {
        let Some((prop, value)) = declaration.split_once(':') else {
            continue;
        };
        let prop = prop.trim().to_ascii_lowercase();
        let value = strip_important(value);
        match prop.as_str() {
            "color" => style.fg = parse_color(value),
            "background" | "background-color" => {
                if let Some(rgb) = parse_color_raw(value) {
                    // CSS is written for a light page. Keep only backgrounds
                    // dark enough to carry light text on a terminal.
                    if luma(rgb) < 190 {
                        style.bg = Some(rgb);
                    }
                }
            }
            "font-weight" => {
                let bold = value.eq_ignore_ascii_case("bold")
                    || value.eq_ignore_ascii_case("bolder")
                    || value.parse::<u16>().map(|n| n >= 600).unwrap_or(false);
                style.bold |= bold;
            }
            "font-style" => style.italic |= value.eq_ignore_ascii_case("italic"),
            "text-decoration" | "text-decoration-line" => {
                style.underline |= value.contains("underline");
                style.strike |= value.contains("line-through");
            }
            "display" => match value.to_ascii_lowercase().as_str() {
                "none" => style.hidden = true,
                "block" => style.block = true,
                _ => {}
            },
            "content" => content = parse_content(value),
            _ => {}
        }
    }
    (style, content)
}

/// CSS lets any declaration carry `!important`; the renderer has one cascade,
/// so the marker carries no extra meaning and must not block a match.
fn strip_important(value: &str) -> &str {
    let value = value.trim();
    let tag = "!important";
    match value.len().checked_sub(tag.len()) {
        Some(at) if value.is_char_boundary(at) && value[at..].eq_ignore_ascii_case(tag) => {
            value[..at].trim_end()
        }
        _ => value,
    }
}

fn parse_content(value: &str) -> Option<String> {
    let v = value.trim().trim_matches(['"', '\'']);
    if v.is_empty() {
        return None;
    }
    let mut out = String::new();
    let mut chars = v.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let mut hex = String::new();
        while let Some(&h) = chars.peek() {
            if h.is_ascii_hexdigit() && hex.len() < 6 {
                hex.push(h);
                chars.next();
            } else {
                if h == ' ' {
                    chars.next();
                }
                break;
            }
        }
        if let Some(ch) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
            out.push(ch);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Colour value to RGB without the dark-terminal lift.
fn parse_color_raw(value: &str) -> Option<Rgb> {
    let v = value.trim();
    let rgb = if v.starts_with('#') {
        parse_hex(v)?
    } else if v.starts_with("rgb") {
        parse_rgb(v)?
    } else if let Some(rgb) = named_color(&v.to_ascii_lowercase()) {
        rgb
    } else {
        // Gradients and shorthand: take the first colour literal.
        let i = v.find('#')?;
        parse_hex(&v[i..])?
    };
    if rgb == (0, 0, 0) {
        None
    } else {
        Some(Rgb(rgb.0, rgb.1, rgb.2))
    }
}

/// The named colours dictionaries actually use. Unknown names fall through to
/// the gradient/hex scan.
fn named_color(name: &str) -> Option<(u8, u8, u8)> {
    Some(match name {
        "white" => (255, 255, 255),
        "red" => (220, 40, 40),
        "brown" => (165, 42, 42),
        "grey" | "gray" => (128, 128, 128),
        "dimgray" | "dimgrey" => (105, 105, 105),
        "darkgray" | "darkgrey" => (169, 169, 169),
        "lightgray" | "lightgrey" => (211, 211, 211),
        "blue" => (0, 90, 200),
        "green" => (0, 128, 0),
        "orange" => (211, 84, 0),
        "pink" => (255, 192, 203),
        "purple" => (128, 0, 128),
        "yellow" => (200, 180, 0),
        "cyan" | "aqua" => (0, 160, 160),
        "magenta" | "fuchsia" => (200, 0, 200),
        "silver" => (192, 192, 192),
        "maroon" => (128, 0, 0),
        "navy" => (0, 0, 128),
        "teal" => (0, 128, 128),
        "olive" => (128, 128, 0),
        "lime" => (0, 200, 0),
        "darksalmon" => (233, 150, 122),
        "salmon" => (250, 128, 114),
        "lightsalmon" => (255, 160, 122),
        "tomato" => (255, 99, 71),
        "crimson" => (220, 20, 60),
        "firebrick" => (178, 34, 34),
        "darkred" => (139, 0, 0),
        "orangered" => (255, 69, 0),
        "coral" => (255, 127, 80),
        "gold" => (255, 215, 0),
        "khaki" => (240, 230, 140),
        "indigo" => (75, 0, 130),
        "violet" => (238, 130, 238),
        "orchid" => (218, 112, 214),
        "plum" => (221, 160, 221),
        "tan" => (210, 180, 140),
        "beige" => (245, 245, 220),
        "ivory" => (255, 255, 240),
        "skyblue" => (135, 206, 235),
        "steelblue" => (70, 130, 180),
        "royalblue" => (65, 105, 225),
        "dodgerblue" => (30, 144, 255),
        "deepskyblue" => (0, 191, 255),
        "cadetblue" => (95, 158, 160),
        "darkcyan" => (0, 139, 139),
        "darkgreen" => (0, 100, 0),
        "forestgreen" => (34, 139, 34),
        "seagreen" => (46, 139, 87),
        "limegreen" => (50, 205, 50),
        "yellowgreen" => (154, 205, 50),
        "olivedrab" => (107, 142, 35),
        "peru" => (205, 133, 63),
        "sienna" => (160, 82, 45),
        "chocolate" => (210, 105, 30),
        "saddlebrown" => (139, 69, 19),
        "rosybrown" => (188, 143, 143),
        "whitesmoke" => (245, 245, 245),
        _ => return None,
    })
}

/// Foreground colour with the dark-terminal lift. Dictionary CSS targets a
/// light page, so dark greys for examples/sources collapse into the terminal
/// background. Lift them toward the readable floor while keeping hue order.
fn parse_color(value: &str) -> Option<Rgb> {
    readable(parse_color_raw(value)?)
}

fn readable(Rgb(r, g, b): Rgb) -> Option<Rgb> {
    const FLOOR: u32 = 128;
    const GREY_FLOOR: u32 = 110;
    let l = luma(Rgb(r, g, b)) as u32;
    if l >= FLOOR {
        return Some(Rgb(r, g, b));
    }
    let spread = r.max(g).max(b) - r.min(g).min(b);
    if spread <= 24 {
        let target = GREY_FLOOR + l * (FLOOR - GREY_FLOOR) / FLOOR;
        let c = target.min(255) as u8;
        Some(Rgb(c, c, c))
    } else {
        let k = (FLOOR - l) as u8;
        Some(Rgb(r.saturating_add(k), g.saturating_add(k), b.saturating_add(k)))
    }
}

fn luma(Rgb(r, g, b): Rgb) -> u8 {
    ((r as u32 * 299 + g as u32 * 587 + b as u32 * 114) / 1000) as u8
}

fn parse_hex(value: &str) -> Option<(u8, u8, u8)> {
    // `##000000` appears in the wild, so strip every leading hash.
    let h: String = value
        .trim_start_matches('#')
        .chars()
        .take_while(|c| c.is_ascii_hexdigit())
        .collect();
    let d = |i: usize| (h.as_bytes()[i] as char).to_digit(16).unwrap_or(0) as u8;
    match h.len() {
        3 => Some((d(0) * 17, d(1) * 17, d(2) * 17)),
        4 => {
            if d(3) == 0 {
                return None; // fully transparent
            }
            Some((d(0) * 17, d(1) * 17, d(2) * 17))
        }
        6 => Some((
            u8::from_str_radix(&h[0..2], 16).ok()?,
            u8::from_str_radix(&h[2..4], 16).ok()?,
            u8::from_str_radix(&h[4..6], 16).ok()?,
        )),
        8 => {
            if &h[6..8] == "00" {
                return None; // transparent stop in a gradient
            }
            Some((
                u8::from_str_radix(&h[0..2], 16).ok()?,
                u8::from_str_radix(&h[2..4], 16).ok()?,
                u8::from_str_radix(&h[4..6], 16).ok()?,
            ))
        }
        _ => None,
    }
}

fn parse_rgb(value: &str) -> Option<(u8, u8, u8)> {
    let inner = value.split_once('(')?.1.trim_end_matches([')', ' ']);
    let mut it = inner.split(',').map(|s| s.trim());
    let rgb = (
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
    );
    if let Some(alpha) = it.next() {
        if alpha.parse::<f32>().map(|a| a <= 0.0).unwrap_or(false) {
            return None;
        }
    }
    Some(rgb)
}

/// Block-level tags that always start a new line, regardless of CSS.
const BLOCK_TAGS: &[&str] = &[
    "address", "article", "aside", "blockquote", "dd", "div", "dl", "dt", "figcaption",
    "figure", "footer", "h1", "h2", "h3", "h4", "h5", "h6", "header", "li", "main", "nav",
    "ol", "p", "pre", "section", "table", "tbody", "tfoot", "thead", "tr", "ul",
];

/// Class names that mark a short label which the following content may join.
const LABEL_CLASSES: &[&str] = &["biaoti", "label"];

/// Class names whose block joins the previous label line (`解释  内容`).
const CONTENT_CLASSES: &[&str] = &["neirong", "def", "definition", "meaning", "content"];

/// Inline classes that need a separating space from the text before them.
const SPACED_CLASSES: &[&str] = &[
    "pron", "tense", "class", "abc", "num", "zh", "brief_ex", "phonetic", "pos",
];

/// Indentation implied by dictionary class names, covering the layouts of
/// 成语词典 and 英汉词典. Unknown classes inherit their parent.
fn class_level(classes: &[&str]) -> Option<usize> {
    let mut best: Option<usize> = None;
    for class in classes {
        let level = if matches!(
            *class,
            "chengyu" | "header" | "headword" | "hw" | "word" | "title"
        ) {
            Some(0)
        } else if matches!(
            *class,
            "class_box" | "pos" | "class" | "abc"
        ) {
            Some(1)
        } else if matches!(
            *class,
            "pingyi" | "biaoti" | "label" | "neirong"
        ) {
            Some(0)
        } else if matches!(*class, "sense" | "num" | "se2" | "sensenum") {
            Some(2)
        } else if matches!(
            *class,
            "ex" | "zh" | "brief_ex" | "def" | "df" | "meaning" | "definition" | "tense"
        ) {
            Some(3)
        } else if let Some(rest) = class.strip_prefix("senselevel-") {
            rest.parse::<usize>().ok().map(|n| n.clamp(1, 6))
        } else {
            None
        };
        if let Some(level) = level {
            best = Some(best.map_or(level, |b| b.min(level)));
        }
    }
    best
}

fn is_label(classes: &[&str]) -> bool {
    classes.iter().any(|c| LABEL_CLASSES.contains(c))
}

fn is_content(classes: &[&str]) -> bool {
    classes.iter().any(|c| CONTENT_CLASSES.contains(c))
}

fn is_spaced(classes: &[&str]) -> bool {
    classes.iter().any(|c| SPACED_CLASSES.contains(c))
}

fn class_contains(classes: &[&str], want: &str) -> bool {
    classes.iter().any(|c| c.contains(want))
}

#[derive(Debug)]
struct CurLine {
    indent: usize,
    text: String,
    label: bool,
}

#[derive(Debug)]
struct LineOut {
    indent: usize,
    text: String,
    label: bool,
}

#[derive(Clone, Copy, Debug)]
struct Pending {
    indent: usize,
    label: bool,
    content: bool,
}

struct Frame {
    tag: String,
    css: Option<TermStyle>,
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    skipped: bool,
    block: bool,
    after: Option<String>,
}

struct Renderer<'a> {
    css: &'a StyleTable,
    color: bool,
    stack: Vec<Frame>,
    skip: usize,
    buf: String,
    cur: Option<CurLine>,
    lines: Vec<LineOut>,
    pending: Option<Pending>,
    last_indent: usize,
    /// Source text ended with a space; emit it only if more text follows on
    /// the same line, so lines never end with padding.
    trail_space: bool,
}

/// Render one entry body to text. When `color` is false no ANSI escapes are
/// emitted, which is the shape scripts and `--json` consume.
pub(crate) fn render(html: &str, css: &StyleTable, color: bool) -> String {
    let mut r = Renderer {
        css,
        color,
        stack: Vec::new(),
        skip: 0,
        buf: String::new(),
        cur: None,
        lines: Vec::new(),
        pending: None,
        last_indent: 0,
        trail_space: false,
    };
    r.run(html);
    r.finish()
}

/// `href` values of every `<link ...>` whose target is a stylesheet.
pub(crate) fn linked_stylesheets(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(pos) = rest.to_ascii_lowercase().find("<link") {
        rest = &rest[pos..];
        let Some(end) = rest.find('>') else {
            break;
        };
        let raw = &rest[..end];
        if let Some(href) = attr_value(raw, "href") {
            if href.to_ascii_lowercase().ends_with(".css") {
                out.push(href.to_string());
            }
        }
        rest = &rest[end + 1..];
    }
    out
}

/// Concatenated bodies of every `<style>` block in the entry.
pub(crate) fn inline_styles(html: &str) -> String {
    let mut out = String::new();
    let lower = html.to_ascii_lowercase();
    let mut from = 0;
    while let Some(start) = lower[from..].find("<style") {
        let start = from + start;
        let Some(open_end) = lower[start..].find('>') else {
            break;
        };
        let body_start = start + open_end + 1;
        let Some(close) = lower[body_start..].find("</style") else {
            break;
        };
        out.push_str(&html[body_start..body_start + close]);
        out.push('\n');
        from = body_start + close;
    }
    out
}

/// The dictionary-level sheet plus this entry's own `<style>` blocks. Returns
/// `None` when the entry has no inline sheet, so the caller keeps the shared
/// table instead of cloning it.
pub(crate) fn entry_style(base: &StyleTable, html: &str) -> Option<StyleTable> {
    let css = inline_styles(html);
    if css.trim().is_empty() {
        return None;
    }
    let mut table = base.clone();
    table.extend(StyleTable::parse(&css));
    Some(table)
}

impl<'a> Renderer<'a> {
    fn run(&mut self, html: &str) {
        let mut i = 0;
        let mut text_start = 0;
        while i < html.len() {
            if html.as_bytes()[i] == b'<' {
                self.push_text(&html[text_start..i]);
                match read_tag(html, i) {
                    Some((raw, end)) => {
                        self.tag(raw);
                        i = end;
                        text_start = i;
                    }
                    None => {
                        // Not a tag after all (an apostrophe in the text can
                        // leave the quote open). Keep the '<' as text and
                        // resume from it, or the text before it is emitted
                        // twice.
                        i += 1;
                        text_start = i - 1;
                    }
                }
            } else {
                i += 1;
            }
        }
        self.push_text(&html[text_start..]);
    }

    fn push_text(&mut self, text: &str) {
        if self.skip == 0 {
            self.buf.push_str(text);
        }
    }

    fn tag(&mut self, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('!') {
            return;
        }
        let closing = trimmed.starts_with('/');
        let name = tag_name(trimmed);
        if name.is_empty() {
            return;
        }
        if closing {
            self.close(&name);
            return;
        }
        if self.skip > 0 {
            return;
        }
        match name.as_str() {
            "br" => {
                self.break_line();
                return;
            }
            "hr" => {
                self.break_line();
                self.ensure_line();
                self.append_plain("────────");
                self.break_line();
                return;
            }
            "img" => {
                if let Some(alt) = attr_value(raw, "alt").or_else(|| attr_value(raw, "title")) {
                    let alt = alt.trim();
                    if !alt.is_empty() {
                        self.ensure_line();
                        self.append_plain(&format!("[{alt}]"));
                    }
                }
                return;
            }
            "link" | "meta" | "input" | "col" | "wbr" | "source" => return,
            _ => {}
        }
        self.open(&name, raw);
    }

    fn open(&mut self, name: &str, raw: &str) {
        // Inside a hidden subtree nothing is measured or emitted; push a plain
        // frame so the matching close still pops correctly.
        if self.skip > 0 {
            self.stack.push(Frame {
                tag: name.to_string(),
                css: None,
                bold: false,
                italic: false,
                underline: false,
                strike: false,
                skipped: false,
                block: false,
                after: None,
            });
            return;
        }
        let classes: Vec<String> = attr_value(raw, "class")
            .map(|v| v.split_whitespace().map(|c| c.to_ascii_lowercase()).collect())
            .unwrap_or_default();
        let class_refs: Vec<&str> = classes.iter().map(String::as_str).collect();

        let (mut style, before, after) = self.css.resolve(name, &class_refs);
        if let Some(inline) = attr_value(raw, "style") {
            style.merge(&parse_inline_style(inline));
        }

        let skipped = style.hidden || matches!(name, "style" | "script");
        if skipped {
            self.stack.push(Frame {
                tag: name.to_string(),
                css: None,
                bold: false,
                italic: false,
                underline: false,
                strike: false,
                skipped: true,
                block: false,
                after: None,
            });
            self.skip += 1;
            return;
        }

        let block = style.block || BLOCK_TAGS.contains(&name);
        if block {
            self.break_line();
            let indent = class_level(&class_refs).unwrap_or(self.last_indent);
            self.pending = Some(Pending {
                indent,
                label: is_label(&class_refs),
                content: is_content(&class_refs),
            });
        }

        if let Some(prefix) = before {
            self.push_text(&prefix);
        }
        if name == "li" {
            self.ensure_line();
            self.append_plain("• ");
        }
        if (name == "td" || name == "th") && self.line_has_text() {
            self.append_plain(" | ");
        }
        if !block && (name == "pron" || is_spaced(&class_refs)) {
            self.space_sep();
        }

        let bold = matches!(name, "b" | "strong") || class_contains(&class_refs, "bold");
        let italic = matches!(name, "i" | "em");
        let underline = name == "u" || class_contains(&class_refs, "underline");
        let strike = matches!(name, "s" | "del" | "strike");
        self.stack.push(Frame {
            tag: name.to_string(),
            css: Some(style).filter(|s| *s != TermStyle::default()),
            bold,
            italic,
            underline,
            strike,
            skipped: false,
            block,
            after,
        });
    }

    fn close(&mut self, name: &str) {
        let Some(pos) = self.stack.iter().rposition(|f| f.tag == name) else {
            if BLOCK_TAGS.contains(&name) {
                self.break_line();
            }
            return;
        };
        self.flush_text();
        while self.stack.len() > pos + 1 {
            let frame = self.stack.pop().unwrap();
            if frame.skipped {
                self.skip = self.skip.saturating_sub(1);
            }
        }
        let frame = self.stack.pop().unwrap();
        if frame.skipped {
            self.skip = self.skip.saturating_sub(1);
            return;
        }
        if let Some(suffix) = frame.after {
            self.push_text(&suffix);
        }
        if frame.block || BLOCK_TAGS.contains(&name) {
            self.break_line();
            // A block that produced no text must not lend its label/indent to
            // the next sibling.
            if self.cur.is_none() {
                self.pending = None;
            }
        }
    }

    fn ensure_line(&mut self) {
        if self.cur.is_some() {
            return;
        }
        let pending = self.pending.take().unwrap_or(Pending {
            indent: self.last_indent,
            label: false,
            content: false,
        });
        if pending.content {
            if let Some(last) = self.lines.last() {
                if last.label {
                    let last = self.lines.pop().unwrap();
                    let mut text = last.text;
                    text.push_str("  ");
                    self.cur = Some(CurLine {
                        indent: last.indent,
                        text,
                        label: false,
                    });
                    return;
                }
            }
        }
        self.cur = Some(CurLine {
            indent: pending.indent,
            text: String::new(),
            label: pending.label,
        });
    }

    fn append_plain(&mut self, text: &str) {
        self.ensure_line();
        if let Some(cur) = &mut self.cur {
            if self.trail_space && !cur.text.is_empty() {
                cur.text.push(' ');
            }
            cur.text.push_str(text);
            self.trail_space = false;
        }
    }

    fn space_sep(&mut self) {
        self.flush_text();
        if let Some(cur) = &mut self.cur {
            if !cur.text.is_empty() && !cur.text.ends_with(' ') {
                cur.text.push(' ');
            }
        }
        self.trail_space = false;
    }

    fn line_has_text(&self) -> bool {
        self.cur.as_ref().is_some_and(|c| !c.text.trim().is_empty())
    }

    fn flush_text(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        let raw = std::mem::take(&mut self.buf);
        let leading = raw.chars().next().is_some_and(|c| c.is_whitespace());
        let mut text = collapse_whitespace(&decode_entities(&raw));
        let trailing = text.ends_with(' ');
        if trailing {
            text.pop();
        }
        if text.is_empty() {
            self.trail_space |= trailing;
            return;
        }
        self.ensure_line();
        let style = if self.color {
            self.style_now()
        } else {
            TermStyle::default()
        };
        if leading {
            self.trail_space = true;
        }
        self.paint_sep();
        if let Some(cur) = &mut self.cur {
            let text = if cur.text.is_empty() {
                text.trim_start()
            } else {
                text.as_str()
            };
            paint_into(&mut cur.text, text, &style);
        }
        self.trail_space = trailing;
    }

    /// Emit the carried space once, before text that continues the line.
    fn paint_sep(&mut self) {
        if !self.trail_space {
            return;
        }
        if let Some(cur) = &mut self.cur {
            if !cur.text.is_empty() && !cur.text.ends_with(' ') {
                cur.text.push(' ');
            }
        }
        self.trail_space = false;
    }

    fn break_line(&mut self) {
        self.flush_text();
        if let Some(cur) = self.cur.take() {
            if cur.text.trim().is_empty() {
                return;
            }
            self.last_indent = cur.indent;
            self.trail_space = false;
            self.lines.push(LineOut {
                indent: cur.indent,
                text: cur.text,
                label: cur.label,
            });
        }
    }

    fn style_now(&self) -> TermStyle {
        let mut style = TermStyle::default();
        for frame in &self.stack {
            if let Some(css) = &frame.css {
                style.merge(css);
            }
            style.bold |= frame.bold;
            style.italic |= frame.italic;
            style.underline |= frame.underline;
            style.strike |= frame.strike;
        }
        if style.bg.is_some() {
            // Page backgrounds are designed for a light browser canvas. On a
            // terminal a filled block reads as a highlighter smear, so the
            // background is dropped. White text on that dropped background
            // would be invisible on a light terminal, so make it bold default.
            if let Some(Rgb(r, g, b)) = style.fg {
                if luma(Rgb(r, g, b)) >= 200 {
                    style.fg = None;
                    style.bold = true;
                }
            }
            style.bg = None;
        }
        style
    }

    fn finish(mut self) -> String {
        self.break_line();
        let mut out = String::new();
        for line in &self.lines {
            if !out.is_empty() {
                out.push('\n');
            }
            for _ in 0..line.indent {
                out.push_str("  ");
            }
            out.push_str(&line.text);
        }
        out
    }
}

fn paint_into(out: &mut String, text: &str, style: &TermStyle) {
    let mut codes = String::new();
    if style.bold {
        codes.push_str("\x1b[1m");
    }
    if style.italic {
        codes.push_str("\x1b[3m");
    }
    if style.underline {
        codes.push_str("\x1b[4m");
    }
    if style.strike {
        codes.push_str("\x1b[9m");
    }
    if let Some(Rgb(r, g, b)) = style.fg {
        codes.push_str(&format!("\x1b[38;2;{r};{g};{b}m"));
    }
    if codes.is_empty() {
        out.push_str(text);
        return;
    }
    out.push_str(&codes);
    out.push_str(text);
    out.push_str("\x1b[0m");
}

fn parse_inline_style(value: &str) -> TermStyle {
    let (style, _) = parse_body(value);
    style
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
    if pending_space {
        out.push(' ');
    }
    out
}

/// Read one `<...>` starting at `start`; returns the inner text and the index
/// after `>`. Quoted attribute values may contain `>`.
fn read_tag(html: &str, start: usize) -> Option<(&str, usize)> {
    if html[start..].starts_with("<!--") {
        let end = html[start + 4..].find("-->")?;
        return Some(("", start + 4 + end + 3));
    }
    let bytes = html.as_bytes();
    let mut i = start + 1;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => {
                if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == b'>' {
                    return Some((&html[start + 1..i], i + 1));
                }
            }
        }
        i += 1;
    }
    None
}

fn tag_name(raw: &str) -> String {
    let t = raw.trim_start_matches('/').trim_start();
    let end = t
        .find(|c: char| c.is_whitespace() || c == '/')
        .unwrap_or(t.len());
    t[..end].to_ascii_lowercase()
}

fn attr_value<'a>(raw: &'a str, want: &str) -> Option<&'a str> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len() && bytes[i] != b'=' && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let name = &raw[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            if i == name_start {
                i += 1;
            }
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        let value = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            i += 1;
            let start = i;
            while i < bytes.len() && bytes[i] != quote {
                i += 1;
            }
            let value = &raw[start..i];
            if i < bytes.len() {
                i += 1;
            }
            value
        } else {
            let start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                i += 1;
            }
            &raw[start..i]
        };
        if name.eq_ignore_ascii_case(want) {
            return Some(value);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(html: &str, css: &str) -> String {
        render(html, &StyleTable::parse(css), false)
    }

    #[test]
    fn style_wrapper_and_double_hash_are_tolerated() {
        let css = "<style type=\"text/css\">.a { color: #228B22; } .b { color: ##000000; }</style>";
        let table = StyleTable::parse(css);
        let (a, _, _) = table.resolve("div", &["a"]);
        assert!(a.fg.is_some());
        let (b, _, _) = table.resolve("div", &["b"]);
        assert_eq!(b.fg, None, "##000000 means default text");
    }

    #[test]
    fn hidden_rule_drops_the_whole_subtree() {
        let out = plain(
            "a<div class=\"x\">secret<b>deep</b></div>z",
            ".x { display: none; }",
        );
        assert!(!out.contains("secret"));
        assert!(!out.contains("deep"));
        assert_eq!(out, "az");
    }

    #[test]
    fn inline_style_hidden_works_without_css() {
        let out = plain("keep<div style=\"display:none\">drop</div>", "");
        assert_eq!(out, "keep");
    }

    #[test]
    fn descendant_selector_matches_its_last_compound() {
        let table = StyleTable::parse("div.sense span.zh { color: #33a3dc; }");
        let (style, _, _) = table.resolve("span", &["zh"]);
        assert!(style.fg.is_some());
    }

    #[test]
    fn blocks_become_lines_and_blanks_collapse() {
        let out = plain("<p>one</p><p>two</p><div>three</div>", "");
        assert_eq!(out, "one\ntwo\nthree");
    }

    #[test]
    fn list_table_and_image_markers() {
        let out = plain(
            "<ul><li>a</li><li>b</li></ul><table><tr><td>1</td><td>2</td></tr></table><img alt=\"pic\">",
            "",
        );
        assert!(out.contains("• a"));
        assert!(out.contains("1 | 2"));
        assert!(out.contains("[pic]"));
    }

    #[test]
    fn before_content_is_emitted() {
        let out = plain("<div class=\"x\">body</div>", ".x::before { content: \"§ \"; }");
        assert_eq!(out, "§ body");
    }

    #[test]
    fn label_and_content_join_on_one_line() {
        let out = plain(
            "<div class=\"biaoti\">解释</div><div class=\"neirong\">指不接受别人的劝告。</div>",
            "",
        );
        assert_eq!(out, "解释  指不接受别人的劝告。");
    }

    #[test]
    fn class_levels_indent_senses_and_examples() {
        let out = plain(
            "<span class=\"header\">take</span><div class=\"class_box\"><span class=\"abc\">A</span><span class=\"class\">vt.</span></div><div class=\"sense\"><b class=\"num\">1.</b><span class=\"zh\">释义</span></div><p class=\"ex\">example</p>",
            "",
        );
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 4, "{out:?}");
        assert_eq!(lines[0], "take");
        assert_eq!(lines[1], "  A vt.");
        assert_eq!(lines[2], "    1. 释义");
        assert_eq!(lines[3], "      example");
    }

    #[test]
    fn entities_are_decoded() {
        let out = plain("<div>Dutch&nbsp;oven &amp; wife&#33;</div>", "");
        assert_eq!(out, "Dutch oven & wife!");
    }

    #[test]
    fn color_mode_emits_ansi_but_plain_does_not() {
        let css = ".head { color: #ff0000; font-weight: bold; }";
        let plain_out = plain("<span class=\"head\">x</span>", css);
        assert!(!plain_out.contains('\x1b'));
        let colored = render("<span class=\"head\">x</span>", &StyleTable::parse(css), true);
        assert!(colored.contains("\x1b[1m"));
        assert!(colored.contains("\x1b[38;2;"));
    }

    #[test]
    fn backgrounds_are_never_painted() {
        let css = ".x{color:#123456;background:#008000}";
        let out = render("<span class=\"x\">t</span>", &StyleTable::parse(css), true);
        assert!(!out.contains("48;2"), "{out:?}");
    }

    #[test]
    fn white_on_colour_becomes_bold_default() {
        let css = ".lab{color:#ffffff;background:#008000}";
        let out = render("<span class=\"lab\">解释</span>", &StyleTable::parse(css), true);
        assert!(out.contains("\x1b[1m"), "{out:?}");
        assert!(!out.contains("255;255;255"), "{out:?}");
    }

    #[test]
    fn dark_colors_are_lifted() {
        let table = StyleTable::parse(".src { color: rgb(19,18,18); }");
        let (style, _, _) = table.resolve("span", &["src"]);
        let Rgb(r, g, b) = style.fg.expect("lifted colour");
        assert!(luma(Rgb(r, g, b)) >= 110);
    }

    #[test]
    fn malformed_tag_text_is_kept_once() {
        // The apostrophe in `one's` opens a quote the tag never closes; the
        // text before it must not be emitted twice.
        let html = "<div class=\"biaoti\">英文</div>\r\n<div class=\"neirong\">take the bit between one's teeth <to have one's own way; to throw off control></div>\r\n<div class=\"biaoti\">日文</div>\r\n<div class=\"neirong\">ひたすら</div>";
        let out = plain(html, "");
        assert_eq!(out.matches("take the bit").count(), 1, "{out}");
        assert!(out.contains("<to have one's own way"), "{out}");
        assert!(out.contains("日文"), "{out}");
    }

    #[test]
    fn inline_boundary_keeps_one_space() {
        let out = plain("<div>She quickly <em>took to</em> tap dancing.</div>", "");
        assert_eq!(out, "She quickly took to tap dancing.");
    }

    const CHENGYU_CSS: &str = r#"<style type="text/css">
a { padding: 10px;line-height: 35px;}
.chengyu {font-family:Kaiti;color:#228B22; font-size:1.6em;  text-align:center;font-weight:bold;word-spacing:5px;}
.chengyu::after{content: '';
    width: 20%;
	height: 3px;
	display: block;
	margin: 0 auto;
	border-bottom:8px solid #77b8e4;
opacity:0.4;	}
.biaoti { color: #FFFFFF; background: linear-gradient(to right,#008000, 10%, pink);width:80px;text-align:center;margin: 10px;text-indent: 1px;}
.neirong { font-family:"华文中宋";color:##000000;text-indent: 30px;line-height: 25px;}
.pingyi {margin: 10px;color:#33a3dc;font-size:18px;}
</style>"#;

    #[test]
    fn chengyu_stylesheet_maps_the_entry() {
        let table = StyleTable::parse(CHENGYU_CSS);
        let (chengyu, _, _) = table.resolve("div", &["chengyu"]);
        assert!(chengyu.bold);
        assert!(chengyu.fg.is_some());
        let (biaoti, _, _) = table.resolve("div", &["biaoti"]);
        assert_eq!(biaoti.fg, Some(Rgb(255, 255, 255)));
        assert!(biaoti.bg.is_some(), "gradient start kept as background");
        let (neirong, _, _) = table.resolve("div", &["neirong"]);
        assert_eq!(neirong.fg, None, "##000000 is default text");
    }

    #[test]
    fn chengyu_entry_renders_labels_and_content() {
        let html = "<link rel=\"stylesheet\" href=\"zhcydcd.css\"/><div class=\"chengyu\">一意孤行</div>\n<div class=\"pingyi\">【拼音】：yī  yì  gū  xíng</div>\n<div class=\"biaoti\">解释</div>\n<div class=\"neirong\">指不接受别人的劝告。</div>";
        let out = plain(html, CHENGYU_CSS);
        assert_eq!(out, "一意孤行\n【拼音】：yī yì gū xíng\n解释  指不接受别人的劝告。");
    }

    #[test]
    fn media_blocks_do_not_hide_content() {
        let out = plain("<div class=\"x\">kept</div>", "@media screen { .x { display: none; } }");
        assert_eq!(out, "kept");
    }

    #[test]
    fn tag_class_rule_beats_class_rule() {
        let table = StyleTable::parse(".a{color:#ff0000} div.a{color:#00ff00}");
        let (div, _, _) = table.resolve("div", &["a"]);
        let (span, _, _) = table.resolve("span", &["a"]);
        assert_eq!(div.fg, Some(Rgb(0, 255, 0)));
        // #ff0000 is below the readable floor, so it arrives lifted.
        assert_eq!(span.fg, Some(Rgb(255, 52, 52)));
    }

    #[test]
    fn css_block_forces_a_break_on_an_inline_tag() {
        let out = plain("<span class=\"b\">first</span>second", ".b{display:block}");
        assert_eq!(out, "first\nsecond");
    }

    #[test]
    fn after_content_is_appended() {
        let out = plain("<div class=\"x\">done</div>", ".x::after{content:\" ✓\"}");
        assert_eq!(out, "done ✓");
    }

    #[test]
    fn class_matching_is_case_insensitive() {
        let table = StyleTable::parse(".HEAD{color:#ff0000}");
        let (style, _, _) = table.resolve("div", &["head"]);
        assert!(style.fg.is_some());
    }

    #[test]
    fn at_media_does_not_leak_into_the_base_table() {
        let css = ".a{color:#00ff00} @media (prefers-color-scheme: dark){ .a{color:#ffffff} } .b{color:#ff0000}";
        let table = StyleTable::parse(css);
        let (a, _, _) = table.resolve("div", &["a"]);
        let (b, _, _) = table.resolve("div", &["b"]);
        assert_eq!(a.fg, Some(Rgb(0, 255, 0)), "dark block must not override");
        assert_eq!(b.fg, Some(Rgb(255, 52, 52)));
    }

    #[test]
    fn at_statement_is_skipped_without_eating_the_next_rule() {
        let table = StyleTable::parse("@charset \"utf-8\"; .a{color:#00ff00}");
        let (a, _, _) = table.resolve("div", &["a"]);
        assert_eq!(a.fg, Some(Rgb(0, 255, 0)));
    }

    #[test]
    fn named_and_alpha_colours_are_understood() {
        let table = StyleTable::parse("hw{color:darksalmon} .t{color:#ffffff00} .u{color:rgba(255,255,255,0)}");
        let (hw, _, _) = table.resolve("hw", &[]);
        assert!(hw.fg.is_some(), "darksalmon resolves");
        let (t, _, _) = table.resolve("span", &["t"]);
        assert_eq!(t.fg, None, "transparent 8-digit hex");
        let (u, _, _) = table.resolve("span", &["u"]);
        assert_eq!(u.fg, None, "rgba alpha 0");
    }

    #[test]
    fn custom_tags_and_uppercase_selectors_match() {
        let table = StyleTable::parse("HW { color: darksalmon; font-weight: 800 } ZI { display: block }");
        let (hw, _, _) = table.resolve("hw", &[]);
        assert!(hw.fg.is_some());
        assert!(hw.bold);
        let (zi, _, _) = table.resolve("zi", &[]);
        assert!(zi.block);
    }

    #[test]
    fn quoted_attributes_may_contain_angle_brackets() {
        assert_eq!(plain("<div title=\"a > b\">x</div>", ""), "x");
    }

    #[test]
    fn stylesheet_links_are_found() {
        let html = "<link rel=\"stylesheet\" href=\"zhcydcd.css\"/><link href=\"x.png\">";
        assert_eq!(linked_stylesheets(html), vec!["zhcydcd.css"]);
    }

    #[test]
    fn inline_style_blocks_are_collected() {
        let html = "<style>.a{color:red}</style><div>x</div>";
        assert!(inline_styles(html).contains(".a{color:red}"));
    }

    #[test]
    fn entry_inline_style_wins_over_the_shared_sheet() {
        let base = StyleTable::parse(".x{color:#ffcc00}");
        let html = "<style>.x{color:#00ee00}</style><span class=\"x\">hi</span>";
        let table = entry_style(&base, html).expect("inline sheet");
        let (style, _, _) = table.resolve("span", &["x"]);
        assert_eq!(style.fg, Some(Rgb(0, 238, 0)));
    }

    #[test]
    fn important_does_not_hide_display_or_weight() {
        let (style, _) = parse_body("display:none !important; font-weight:700 !important");
        assert!(style.hidden);
        assert!(style.bold);
    }
}

