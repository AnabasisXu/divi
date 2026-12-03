//! Reverse lookup behind one plan: the model names concepts, this file ranks.
//!
//! The chat loop used to walk the model through searches and hope a second
//! round narrowed things. Here the model hands over one plan and the ranking
//! is a pure function of the dictionaries, so a wrong answer is reproducible
//! without a provider in the loop.
//!
//! `gloss_groups` hold synonyms of one concept: terms inside a group are
//! alternatives (OR), groups are requirements (AND). A flat term list cannot
//! say "缺钱 or 贫困" and "文学 or 诗文" at once, which is why the shape is
//! nested rather than a `Vec<String>`.

use crate::aitools;
use crate::Dict;
use std::collections::HashMap;
use std::sync::Arc;

/// Candidates past this count are a shortlist, never a single answer.
const MAX_SHORTLIST: usize = 10;
/// Complete hits allowed before the answer folds into a shortlist.
const MAX_ANSWERS: usize = 3;

/// What the model is allowed to decide: which words to look for, grouped by
/// concept. Order and confidence are settled here, not in the prompt.
pub(crate) struct QueryPlan {
    /// Exact or prefix headword candidates.
    pub(crate) head_terms: Vec<String>,
    /// Synonyms of one concept per group; groups are ANDed, terms ORed.
    pub(crate) gloss_groups: Vec<Vec<String>>,
}

impl QueryPlan {
    /// Test and adapter constructor. Blank terms are dropped here so no caller
    /// can smuggle an empty needle into the index.
    pub(crate) fn from_groups(groups: &[Vec<&str>]) -> QueryPlan {
        QueryPlan {
            head_terms: Vec::new(),
            gloss_groups: groups
                .iter()
                .map(|group| {
                    group
                        .iter()
                        .map(|term| term.trim())
                        .filter(|term| !term.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .filter(|group: &Vec<String>| !group.is_empty())
                .collect(),
        }
    }
}

/// One entry that survived the channels, with what the ranking needs.
pub(crate) struct Hit {
    pub(crate) dict: usize,
    pub(crate) k_id: u32,
    pub(crate) head: String,
    pub(crate) body: String,
    /// One flag per gloss group: did any term of that group occur in the body.
    pub(crate) groups_hit: Vec<bool>,
    /// Query terms whose characters appear in the headword. A name that repeats
    /// the question ("穷而后工" for 穷) outranks a body-only hit, which is the
    /// rule the old gloss search already used.
    pub(crate) head_hits: usize,
    /// A body that lists two or more bracketed idioms is a category page, not
    /// an entry: it repeats the words of both concepts without being about the
    /// relation between them.
    pub(crate) listing: bool,
}

impl Hit {
    fn coverage(&self) -> usize {
        self.groups_hit.iter().filter(|hit| **hit).count()
    }

    fn complete(&self) -> bool {
        !self.groups_hit.is_empty() && self.coverage() == self.groups_hit.len()
    }
}

/// A confident single answer, or the ranked list when nothing covers every
/// group. The UI folds the second case.
pub(crate) enum Lookup {
    Answer(Hit),
    Shortlist(Vec<Hit>),
}

/// Run every channel, then rank once.
pub(crate) fn reverse_lookup(dicts: &[Arc<Dict>], plan: &QueryPlan) -> Lookup {
    let mut hits = candidates(dicts, plan);
    if hits.is_empty() {
        return Lookup::Shortlist(hits);
    }
    for hit in &mut hits {
        hit.head_hits = head_hits(&hit.head, plan);
    }
    rank(&mut hits, plan);
    // Thousands of entries can cover two common words. A single answer needs a
    // plan that narrows the dictionary, so a pile of complete hits stays a
    // shortlist even though every one of them matches.
    let complete = hits.iter().take_while(|hit| hit.complete()).count();
    if hits[0].complete() && !hits[0].listing && complete <= MAX_ANSWERS {
        Lookup::Answer(hits.remove(0))
    } else {
        hits.truncate(MAX_SHORTLIST);
        Lookup::Shortlist(hits)
    }
}

/// Headword channel first (it needs no body read), then the gloss index.
/// Concept dictionaries join here once their parsing moves next to the rest of
/// the retrieval code.
fn candidates(dicts: &[Arc<Dict>], plan: &QueryPlan) -> Vec<Hit> {
    let groups = plan.gloss_groups.len();
    let mut found: HashMap<(usize, u32), Hit> = HashMap::new();
    let mut bodies: HashMap<(usize, u32), String> = HashMap::new();
    for dict in dicts {
        for term in &plan.head_terms {
            let Some(k_id) = dict.mdx.find(term) else {
                continue;
            };
            let body = body_of(dict, k_id, &mut bodies);
            enter(&mut found, dict, k_id, body, groups);
        }
        let Some(index) = dict.gloss() else {
            continue;
        };
        for (at, group) in plan.gloss_groups.iter().enumerate() {
            for term in group {
                let needle = term.to_lowercase();
                let Some(ids) = aitools::intersect_terms(index.postings(), &[needle.as_str()])
                else {
                    continue;
                };
                for k_id in ids {
                    let body = body_of(dict, k_id, &mut bodies);
                    if !body.to_lowercase().contains(&needle) {
                        continue;
                    }
                    let hit = enter(&mut found, dict, k_id, body, groups);
                    hit.groups_hit[at] = true;
                }
            }
        }
    }
    found.into_values().collect()
}

/// Entries that enumerate other headwords: bracketed idiom lists, or a run of
/// semicolon-separated names. Both are index pages, not definitions.
fn lists_idioms(body: &str) -> bool {
    body.matches('【').count() >= 2
        || body.matches('[').count() >= 2
        || body.matches(';').count() + body.matches('；').count() >= 5
}

/// How many query terms share at least one character with the headword.
fn head_hits(head: &str, plan: &QueryPlan) -> usize {
    let lower = head.to_lowercase();
    plan.gloss_groups
        .iter()
        .flatten()
        .filter(|term| term.chars().any(|ch| lower.contains(ch)))
        .count()
}

fn body_of(dict: &Dict, k_id: u32, cache: &mut HashMap<(usize, u32), String>) -> String {
    cache
        .entry((dict.id, k_id))
        .or_insert_with(|| aitools::gloss_body(dict, k_id).unwrap_or_default())
        .clone()
}

fn enter<'a>(
    found: &'a mut HashMap<(usize, u32), Hit>,
    dict: &Dict,
    k_id: u32,
    body: String,
    groups: usize,
) -> &'a mut Hit {
    let listing = lists_idioms(&body);
    found
        .entry((dict.id, k_id))
        .or_insert_with(|| Hit {
            dict: dict.id,
            k_id,
            head: dict
                .mdx
                .word(k_id)
                .ok()
                .flatten()
                .unwrap_or_default()
                .to_string(),
            body,
            groups_hit: vec![false; groups],
            head_hits: 0,
            listing,
        })
}

/// Coverage first, then a headword that repeats the query, then how close the
/// groups' terms sit, then the shorter body. Length is a tie-breaker, not the
/// primary key: a long definition that covers both concepts beats a short one
/// that covers a single concept.
pub(crate) fn rank(hits: &mut [Hit], plan: &QueryPlan) {
    hits.sort_by(|a, b| {
        a.listing
            .cmp(&b.listing)
            .then_with(|| b.coverage().cmp(&a.coverage()))
            .then_with(|| b.head_hits.cmp(&a.head_hits))
            .then_with(|| weight(b, plan).cmp(&weight(a, plan)))
            .then_with(|| span(a, plan).cmp(&span(b, plan)))
            .then_with(|| a.body.chars().count().cmp(&b.body.chars().count()))
            .then_with(|| a.k_id.cmp(&b.k_id))
    });
}

/// Specificity: the longest matching term per group, summed. Two characters of
/// 诗文 say more than 文 inside 文辞, which is why a pure character-distance
/// ranking put 辞穷理尽 ahead of 穷而后工.
fn weight(hit: &Hit, plan: &QueryPlan) -> usize {
    plan.gloss_groups
        .iter()
        .filter_map(|group| {
            group
                .iter()
                .filter(|term| hit.body.contains(term.as_str()))
                .map(|term| term.chars().count())
                .max()
        })
        .sum()
}

/// Smallest distance, in characters, between terms of two different groups.
/// `usize::MAX` when fewer than two groups matched.
fn span(hit: &Hit, plan: &QueryPlan) -> usize {
    if hit.coverage() < 2 {
        return usize::MAX;
    }
    let chars: Vec<char> = hit.body.chars().collect();
    let mut positions: Vec<(usize, usize)> = Vec::new();
    for (at, group) in plan.gloss_groups.iter().enumerate() {
        if !hit.groups_hit.get(at).copied().unwrap_or(false) {
            continue;
        }
        for term in group {
            let needle: Vec<char> = term.to_lowercase().chars().collect();
            if needle.is_empty() || needle.len() > chars.len() {
                continue;
            }
            for start in 0..=chars.len() - needle.len() {
                if chars[start..start + needle.len()] == needle[..] {
                    positions.push((at, start));
                }
            }
        }
    }
    let mut best = usize::MAX;
    for (i, (group_a, at_a)) in positions.iter().enumerate() {
        for (group_b, at_b) in &positions[i + 1..] {
            if group_a == group_b {
                continue;
            }
            let distance = at_a.abs_diff(*at_b);
            if distance < best {
                best = distance;
            }
        }
    }
    best
}

impl QueryPlan {
    /// Parse the model's JSON into a plan. External text is untrusted: wrong
    /// types, empty groups, and oversized terms are dropped here so the
    /// retrieval side never sees an impossible plan.
    pub(crate) fn parse(value: &serde_json::Value) -> Result<QueryPlan, String> {
        fn terms(value: &serde_json::Value) -> Vec<String> {
            value
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str())
                        .map(str::trim)
                        .filter(|term| !term.is_empty() && term.chars().count() <= 12)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        }
        let head_terms = terms(&value["head_terms"]);
        let gloss_groups: Vec<Vec<String>> = value["gloss_groups"]
            .as_array()
            .map(|groups| {
                groups
                    .iter()
                    .map(terms)
                    .filter(|group| !group.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if head_terms.is_empty() && gloss_groups.is_empty() {
            return Err("plan has no head terms and no gloss groups".to_string());
        }
        if gloss_groups.len() > 4 {
            return Err(format!("plan has {} groups, at most 4", gloss_groups.len()));
        }
        Ok(QueryPlan {
            head_terms,
            gloss_groups,
        })
    }
}

/// Ask the provider for a plan and parse it. One retry, because the provider
/// drops a fifth of its calls; a second failure is reported, not hidden.
pub(crate) fn plan_from_question(cfg: &crate::ai::AiConfig, question: &str) -> Result<QueryPlan, String> {
    let messages = vec![
        serde_json::json!({"role": "system", "content": PLAN_PROMPT}),
        serde_json::json!({"role": "user", "content": question}),
    ];
    let mut last = String::new();
    for _ in 0..2 {
        let reply = crate::ai::chat_mode(cfg, &messages, &serde_json::json!([]), "none")
            .map_err(|error| error.message())?;
        let text = reply.content;
        let start = text.find('{');
        let end = text.rfind('}');
        let (Some(start), Some(end)) = (start, end) else {
            last = format!("no JSON in answer: {text}");
            continue;
        };
        let value: serde_json::Value = match serde_json::from_str(&text[start..=end]) {
            Ok(value) => value,
            Err(error) => {
                last = format!("bad JSON: {error}");
                continue;
            }
        };
        match QueryPlan::parse(&value) {
            Ok(plan) => return Ok(plan),
            Err(error) => last = error,
        }
    }
    Err(last)
}

const PLAN_PROMPT: &str = "把用户的问题拆成检索计划，只输出 JSON，不要解释。\
问题通常涉及两个概念，每个概念给 2 到 4 个可能出现在成语释义里的词，不要照抄问题原词：\
缺钱 → 穷、困、贫；文学 → 诗、文；话多 → 说话、嘴、啰嗦。\
格式：{\"head_terms\": [], \"gloss_groups\": [[\"概念一的同义词\"], [\"概念二的同义词\"]]}\
head_terms 只在你确定成语本身时填，否则留空数组。";
