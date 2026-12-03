//! Turning one description into a plan.
//!
//! The only job left for the model is naming the words a definition would use.
//! Recall, order and confidence are not its decision, so a bad provider answer
//! can only produce poor terms, never a poor ranking: the same terms always
//! sort the same way.
//!
//! Without a provider the plan comes from the text itself. That split cannot
//! know which words belong together, so it offers alternatives instead of
//! requirements and the answer is labelled local.

use crate::ai::{self, AiConfig};
use crate::aitools::FACET_STOP;
use crate::reverse::Plan;
use crate::text::is_cjk;
use crate::dict::Dict;
use serde_json::{json, Value};
use std::sync::Arc;

/// Characters that carry no gloss evidence on their own. A window containing
/// one of these is a fragment of a sentence, not a word.
const NOISE: &str = "的了呢吗吧啊呀是我你他她它这那会能要就都也还很更最越把被给对从向在有与而但却其之啦哦么什怎哪谁";

const MAX_GROUPS: usize = 6;
const MAX_TERMS_PER_GROUP: usize = 3;
const MAX_HEAD_TERMS: usize = 5;
const MAX_LOCAL_TERMS: usize = 3;

const PROMPT: &str = "\
把一句话的意思拆成词典检索词。只输出一个 JSON 对象，不要解释。

格式：{\"gloss_groups\":[[\"词\",\"同义词\"]],\"head_terms\":[\"词\"]}
- gloss_groups 最多 2 组：先问「这句话说的是哪两件事」，只保留最必要的两个概念，能用一组说清就只给一组；组之间必须同时成立，多一组就少一半命中。
- 每组给 3 到 4 个同义说法，必须同时包含一个 2 字词和一个单字（例：穷/贫/困；诗/诗文/文章/文），2 字词决定具体含义，单字保证召得回；这些词必须能原样出现在词典释义里，不要写口语词组（没钱、变笨、拮据、出色）。
- head_terms 是提问里直接出现的词头候选，最多 5 个；没有就给空数组。

例：
有钱了反而更小气 → {\"gloss_groups\":[[\"富\",\"有钱\"],[\"小气\",\"吝啬\"]],\"head_terms\":[]}
表面温和心里却狠毒 → {\"gloss_groups\":[[\"表面\",\"外\"],[\"狠毒\",\"凶\"]],\"head_terms\":[]}
想找「吃不着葡萄说葡萄酸」那种意思 → {\"gloss_groups\":[[\"得不到\",\"无\"],[\"贬低\",\"贬\"]],\"head_terms\":[]}";

/// Where the terms came from, so a wrong answer can be attributed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    Model,
    Local,
}

pub(crate) struct Planned {
    pub(crate) plan: Plan,
    pub(crate) source: Source,
    /// Why the local split ran, or the provider error that forced it.
    pub(crate) note: String,
}

impl Planned {
    /// One line for the terminal and for `--json`.
    pub(crate) fn label(&self) -> String {
        let groups: Vec<String> = self
            .plan
            .groups
            .iter()
            .map(|group| group.join("/"))
            .collect();
        let source = match self.source {
            Source::Model => "model",
            Source::Local => "local",
        };
        let mut label = format!("{source}: {}", groups.join(" + "));
        if !self.plan.head.is_empty() {
            label.push_str(&format!(" (head {})", self.plan.head.join("/")));
        }
        if !self.note.is_empty() {
            label.push_str(&format!(" [{note}]", note = self.note));
        }
        label
    }
}

/// One provider call, or the local split when that is unavailable or unusable.
pub(crate) fn build(dicts: &[Arc<Dict>], ai: Option<&AiConfig>, description: &str) -> Planned {
    let description = description.trim();
    if let Some(cfg) = ai {
        match ask(cfg, description) {
            Ok(plan) => {
                return Planned {
                    plan,
                    source: Source::Model,
                    note: String::new(),
                }
            }
            Err(note) => {
                return Planned {
                    plan: local(dicts, description),
                    source: Source::Local,
                    note,
                }
            }
        }
    }
    Planned {
        plan: local(dicts, description),
        source: Source::Local,
        note: "no provider configured".to_string(),
    }
}

fn ask(cfg: &AiConfig, description: &str) -> Result<Plan, String> {
    let messages = [
        json!({"role": "system", "content": PROMPT}),
        json!({"role": "user", "content": description}),
    ];
    let reply = ai::chat_mode(cfg, &messages, &json!([]), "none").map_err(|e| e.message())?;
    parse(&reply.content)
}

/// Read the plan out of whatever the model wrapped it in. Anything unusable is
/// an error, never a silently empty plan: an empty plan would read as "no
/// match" and hide the provider failure.
pub(crate) fn parse(content: &str) -> Result<Plan, String> {
    let start = content.find('{').ok_or("reply held no JSON object")?;
    let end = content.rfind('}').ok_or("reply held no JSON object")?;
    let value: Value =
        serde_json::from_str(&content[start..=end]).map_err(|e| format!("plan is not JSON: {e}"))?;
    let groups = value
        .get("gloss_groups")
        .and_then(Value::as_array)
        .ok_or("plan has no gloss_groups")?;
    let plan = Plan {
        groups: groups
            .iter()
            .filter_map(group_terms)
            .take(MAX_GROUPS)
            .collect(),
        head: value
            .get("head_terms")
            .and_then(Value::as_array)
            .map(|list| terms_of(list, MAX_HEAD_TERMS))
            .unwrap_or_default(),
    };
    if plan.groups.is_empty() {
        return Err("plan named no usable gloss term".to_string());
    }
    Ok(plan)
}

fn group_terms(value: &Value) -> Option<Vec<String>> {
    let terms = terms_of(value.as_array()?, MAX_TERMS_PER_GROUP);
    (!terms.is_empty()).then_some(terms)
}

fn terms_of(list: &[Value], max: usize) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    for term in list.iter().filter_map(Value::as_str) {
        let term = clean(term);
        if term.is_empty() || terms.contains(&term) {
            continue;
        }
        terms.push(term);
        if terms.len() == max {
            break;
        }
    }
    terms
}

/// Drop the decoration a model may wrap a term in, and reject what can never
/// match one gloss phrase: punctuation only, or longer than a headword.
fn clean(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .trim_matches(|c: char| c.is_whitespace() || is_punct(c));
    let cjk = trimmed.chars().filter(|c| is_cjk(*c)).count();
    let letters = trimmed
        .chars()
        .filter(|c| c.is_alphabetic() && !is_cjk(*c))
        .count();
    if cjk > 4 || letters > 24 || (cjk == 0 && letters == 0) {
        return String::new();
    }
    trimmed.to_string()
}

fn is_punct(c: char) -> bool {
    c.is_ascii_punctuation()
        || matches!(
            c,
            '，' | '。'
                | '、'
                | '；'
                | '：'
                | '？'
                | '！'
                | '“'
                | '”'
                | '‘'
                | '’'
                | '（'
                | '）'
                | '《'
                | '》'
                | '·'
                | '…'
                | '—'
                | '「'
                | '」'
        )
}

/// The local split: two- and three-character windows of the description that
/// actually occur in some definition, rarest first. Alternatives rather than
/// requirements, because the split cannot know which words belong together.
fn local(dicts: &[Arc<Dict>], description: &str) -> Plan {
    let mut scored: Vec<(usize, usize, String)> = Vec::new();
    for (at, term) in windows(description) {
        if let Some(df) = frequency(dicts, &term) {
            scored.push((df, at, term));
        }
    }
    let head = headwords(dicts, &scored);
    scored.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.2.chars().count().cmp(&a.2.chars().count()))
            .then_with(|| a.1.cmp(&b.1))
    });
    let mut terms: Vec<String> = Vec::new();
    let mut taken: Vec<(usize, usize)> = Vec::new();
    for (_, at, term) in scored {
        let end = at + term.chars().count();
        if taken.iter().any(|(start, stop)| at < *stop && *start < end) {
            continue;
        }
        taken.push((at, end));
        terms.push(term);
        if terms.len() == MAX_LOCAL_TERMS {
            break;
        }
    }
    Plan {
        groups: if terms.is_empty() {
            Vec::new()
        } else {
            vec![terms]
        },
        head,
    }
}

/// CJK windows of two and three characters, in reading order.
fn windows(text: &str) -> Vec<(usize, String)> {
    let run: Vec<char> = text
        .chars()
        .filter(|c| is_cjk(*c) || *c == ' ')
        .collect::<String>()
        .chars()
        .collect();
    let mut found = Vec::new();
    for size in 2..=3 {
        for at in 0..run.len().saturating_sub(size - 1) {
            let slice = &run[at..at + size];
            if slice.iter().any(|c| !is_cjk(*c) || NOISE.contains(*c)) {
                continue;
            }
            let term: String = slice.iter().collect();
            if FACET_STOP.contains(&term.as_str()) {
                continue;
            }
            found.push((at, term));
        }
    }
    found
}

/// Postings shared by every character of the term, summed over dictionaries.
/// `None` when a character never occurs, so no definition can hold the term.
fn frequency(dicts: &[Arc<Dict>], term: &str) -> Option<usize> {
    let mut rarest = usize::MAX;
    for ch in term.chars() {
        let mut total = 0usize;
        let mut seen = false;
        for dict in dicts {
            if let Some(index) = dict.gloss() {
                seen = true;
                total += index.postings().get(&ch).map_or(0, Vec::len);
            }
        }
        if !seen || total == 0 {
            return None;
        }
        rarest = rarest.min(total);
    }
    Some(rarest)
}

/// Windows that are already headwords, so the description that names a word
/// outright still ranks that entry first.
fn headwords(dicts: &[Arc<Dict>], scored: &[(usize, usize, String)]) -> Vec<String> {
    let mut head: Vec<String> = Vec::new();
    let mut longest = scored.iter().map(|(_, _, term)| term).collect::<Vec<_>>();
    longest.sort_by_key(|term| std::cmp::Reverse(term.chars().count()));
    for term in longest {
        if head.contains(term) || !dicts.iter().any(|dict| dict.mdx.find(term).is_some()) {
            continue;
        }
        head.push(term.clone());
        if head.len() == MAX_HEAD_TERMS {
            break;
        }
    }
    head
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_is_read_out_of_a_fenced_reply() {
        let reply = "好的\n```json\n{\"gloss_groups\": [[\"穷\"], [\"迟钝\", \"笨\"]], \"head_terms\": [\"穷\"]}\n```";
        let plan = parse(reply).expect("plan parses");
        assert_eq!(plan.groups, vec![vec!["穷"], vec!["迟钝", "笨"]]);
        assert_eq!(plan.head, vec!["穷"]);
    }

    #[test]
    fn long_terms_and_punctuation_are_dropped() {
        let plan = parse("{\"gloss_groups\":[[\"穷\",\"这个问题很长的一段\"],[\"，\"]]}").expect("plan parses");
        assert_eq!(plan.groups, vec![vec!["穷"]]);
    }

    #[test]
    fn a_reply_without_json_is_an_error() {
        assert!(parse("我不知道").is_err());
    }

    #[test]
    fn a_plan_without_terms_is_an_error_not_an_empty_answer() {
        assert!(parse("{\"gloss_groups\":[[\"，\"]]}").is_err());
    }

    #[test]
    fn groups_and_terms_are_capped() {
        let reply = "{\"gloss_groups\":[[\"一\",\"二\",\"三\",\"四\"],[\"五\"],[\"六\"],[\"七\"],[\"八\"],[\"九\"],[\"十\"]]}";
        let plan = parse(reply).expect("plan parses");
        assert_eq!(plan.groups.len(), MAX_GROUPS);
        assert_eq!(plan.groups[0].len(), MAX_TERMS_PER_GROUP);
    }

    #[test]
    fn windows_stay_inside_one_word_run_and_skip_noise() {
        let terms: Vec<String> = windows("他的贫穷会让人变笨").into_iter().map(|(_, t)| t).collect();
        assert!(terms.contains(&"贫穷".to_string()));
        assert!(!terms.iter().any(|term| term.contains('的')));
        assert!(!terms.iter().any(|term| term.starts_with('会')));
    }
}
