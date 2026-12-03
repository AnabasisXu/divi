//! Reverse lookup as a pure function of the dictionaries.
//!
//! The chat loop asked the model to search, read the hits, and search again.
//! Across 352 measured runs it never finished that loop, and any non-zero hit
//! ended the search before the one that mattered. Here a plan decides only
//! which words to look for. Recall, verification and order are Rust's, so the
//! same plan over the same dictionaries gives the same answer with no provider
//! in the loop, and the command line can reproduce any answer.
//!
//! A plan is groups of alternative terms. 穷/困/贫 is one requirement, 诗/文 is
//! another. The nesting carries meaning a flat list cannot: "either of these,
//! and either of those". The previous ranking used literal distances between
//! characters instead, where 文 inside 文辞 counted the same as 诗文.

use crate::aitools::{gloss_body, intersect};
use crate::dict::Dict;
use crate::text::{is_cjk, snippet_at};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

/// Bodies read per dictionary after the index narrowed them. A plan that
/// survives in more entries than this is too loose to answer; the cut is by
/// k_id, so the same plan still gives the same answer.
const MAX_VERIFIED: usize = 5000;

/// What the caller asked for: the words to look for, grouped by concept.
pub(crate) struct Plan {
    /// Requirements. Terms inside one group are alternatives.
    pub(crate) groups: Vec<Vec<String>>,
    /// Words the user may have named outright, matched against headwords.
    pub(crate) head: Vec<String>,
}

/// One entry that satisfied the index, with the terms it answered.
pub(crate) struct Hit {
    pub(crate) dict: usize,
    pub(crate) k_id: u32,
    pub(crate) word: String,
    pub(crate) body: String,
    /// One term per group: the longest one found in the body, or empty.
    pub(crate) matched: Vec<String>,
}

impl Hit {
    fn groups_matched(&self) -> usize {
        self.matched.iter().filter(|term| !term.is_empty()).count()
    }

    /// Specificity. One two-character term says more than two single
    /// characters, which is what keeps 诗文 ahead of 文 in 文辞.
    fn weight(&self) -> usize {
        self.matched
            .iter()
            .map(|term| match term.chars().count() {
                0 | 1 => 0,
                n => n,
            })
            .sum()
    }

    fn complete(&self, groups: usize) -> bool {
        groups > 0 && self.groups_matched() == groups
    }

    /// Breaking the entry open to show why it matched. The longest matched term
    /// is the most specific, so the snippet centres on it.
    pub(crate) fn snippet(&self) -> String {
        match self
            .matched
            .iter()
            .filter(|term| !term.is_empty())
            .max_by_key(|term| term.chars().count())
        {
            Some(term) => snippet_at(&self.body, term),
            None => snippet_at(&self.body, ""),
        }
    }
}

/// Ranked hits plus what the caller needs to label them.
pub(crate) struct Answer {
    pub(crate) hits: Vec<Hit>,
    /// False when some dictionary returned no index and was skipped.
    pub(crate) indexed: bool,
    /// True when every group has evidence in every returned hit.
    pub(crate) complete: bool,
    /// Entries read after the index narrowed them.
    pub(crate) verified: usize,
}

/// Every dictionary runs the same plan, then one ranking orders the union.
pub(crate) fn search(dicts: &[Arc<Dict>], plan: &Plan, limit: usize) -> Answer {
    let groups = plan.groups.len();
    let mut hits = Vec::new();
    let mut indexed = true;
    let mut verified = 0usize;
    if groups > 0 {
        for dict in dicts {
            let Some(index) = dict.gloss() else {
                indexed = false;
                continue;
            };
            let mut ids = recall(index.postings(), &plan.groups);
            if ids.is_empty() {
                // Nothing holds every group. Reading one narrow group is how
                // the caller still sees the closest entries; `complete` stays
                // false, so nothing pretends the plan was met.
                ids = closest(index.postings(), &plan.groups);
            }
            let mut read = read_ids(dict, &ids, plan, &mut verified);
            if read.iter().all(|hit| hit.matched.iter().all(String::is_empty)) {
                // Character-level recall can land on an entry that holds the
                // letters but none of the terms (a cross-reference or a listing
                // page). That is not evidence, and returning it would hide the
                // closest entries behind an empty answer.
                let fallback = closest(index.postings(), &plan.groups);
                let again = read_ids(dict, &fallback, plan, &mut verified);
                if !again.is_empty() {
                    read = again;
                }
            }
            hits.extend(read);
        }
    }
    // A partial answer only appears when nothing covers the whole plan; mixing
    // the two would let a strong half-match outrank a complete one.
    let complete = hits.iter().any(|hit| hit.complete(groups));
    if complete {
        hits.retain(|hit| hit.complete(groups));
    } else {
        let best = hits.iter().map(Hit::groups_matched).max().unwrap_or(0);
        hits.retain(|hit| hit.groups_matched() == best);
    }
    rank(&mut hits, plan);
    hits.truncate(limit);
    Answer {
        hits,
        indexed,
        complete,
        verified,
    }
}

/// k_ids that can hold every group: alternatives inside a group are merged,
/// groups are intersected. Both inputs are ascending, so the merge keeps them
/// ascending without a sort.
fn recall(postings: &HashMap<char, Vec<u32>>, groups: &[Vec<String>]) -> Vec<u32> {
    let mut ids: Option<Vec<u32>> = None;
    for group in groups {
        let union = group_union(postings, group);
        ids = Some(match ids {
            None => union,
            Some(previous) => previous
                .into_iter()
                .filter(|k_id| union.binary_search(k_id).is_ok())
                .collect(),
        });
        if ids.as_ref().is_some_and(Vec::is_empty) {
            break;
        }
    }
    ids.unwrap_or_default()
}

/// Read the candidate bodies and keep the ones that carry a plan term.
fn read_ids(dict: &Dict, ids: &[u32], plan: &Plan, verified: &mut usize) -> Vec<Hit> {
    let mut out = Vec::new();
    for &k_id in ids.iter().take(MAX_VERIFIED) {
        let (Some(body), Ok(Some(word))) = (gloss_body(dict, k_id), dict.mdx.word(k_id)) else {
            continue;
        };
        *verified += 1;
        if lists_entries(&body) {
            continue;
        }
        out.push(Hit {
            dict: dict.id,
            k_id,
            word: word.to_string(),
            matched: match_groups(&body, &plan.groups),
            body,
        });
    }
    out
}

/// Every entry holding at least one term of the group.
fn group_union(postings: &HashMap<char, Vec<u32>>, group: &[String]) -> Vec<u32> {
    let mut ids: Vec<u32> = Vec::new();
    for term in group {
        if let Some(found) = intersect(postings, term) {
            ids = merge(&ids, found);
        }
    }
    ids
}

/// When no entry meets the whole plan, the smallest groups are read together,
/// rarest first, until the verification budget is used. That is the closest the
/// index can get: entries answering several of the concepts still outrank
/// entries answering one, because the ranking decides afterwards.
fn closest(postings: &HashMap<char, Vec<u32>>, groups: &[Vec<String>]) -> Vec<u32> {
    let mut unions: Vec<Vec<u32>> = groups
        .iter()
        .map(|group| group_union(postings, group))
        .filter(|union| !union.is_empty())
        .collect();
    unions.sort_by_key(Vec::len);
    let mut combined: Vec<u32> = Vec::new();
    for union in unions {
        let joined = merge(&combined, union);
        if !combined.is_empty() && joined.len() > MAX_VERIFIED {
            break;
        }
        combined = joined;
    }
    combined
}

fn merge(left: &[u32], right: Vec<u32>) -> Vec<u32> {
    if left.is_empty() {
        return right;
    }
    let mut out = Vec::with_capacity(left.len() + right.len());
    let (mut i, mut j) = (0usize, 0usize);
    while i < left.len() && j < right.len() {
        match left[i].cmp(&right[j]) {
            Ordering::Less => {
                out.push(left[i]);
                i += 1;
            }
            Ordering::Greater => {
                out.push(right[j]);
                j += 1;
            }
            Ordering::Equal => {
                out.push(left[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out.extend_from_slice(&left[i..]);
    out.extend_from_slice(&right[j..]);
    out
}

/// A page that lists other headwords answers the query by repeating it, not by
/// defining it. Six four-character entries in a row is the shape those index
/// pages have; a definition quotes at most a couple of examples.
fn lists_entries(body: &str) -> bool {
    let mut run = 0usize;
    for token in body.split([';', '；', '、', '`']) {
        let token = token.trim();
        let width = token.chars().count();
        if width == 4 && token.chars().all(is_cjk) {
            run += 1;
            if run >= 6 {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

/// For each group, the longest term found in the body; empty means unmet. The
/// index only proves the characters exist somewhere, not that they form the
/// term, so the body decides.
fn match_groups(body: &str, groups: &[Vec<String>]) -> Vec<String> {
    let lower = body.to_lowercase();
    groups
        .iter()
        .map(|group| {
            let mut best = String::new();
            for term in group {
                if term.is_empty() || !lower.contains(&term.to_lowercase()) {
                    continue;
                }
                if term.chars().count() > best.chars().count() {
                    best.clone_from(term);
                }
            }
            best
        })
        .collect()
}

/// Coverage, then term specificity, then a headword that repeats a named word,
/// then the shorter body. Every key is a total order over the pool, so the same
/// plan cannot reorder itself between runs.
fn rank(hits: &mut [Hit], plan: &Plan) {
    hits.sort_by(|a, b| {
        b.groups_matched()
            .cmp(&a.groups_matched())
            .then_with(|| b.weight().cmp(&a.weight()))
            .then_with(|| head_hits(&b.word, plan).cmp(&head_hits(&a.word, plan)))
            .then_with(|| a.body.chars().count().cmp(&b.body.chars().count()))
            .then_with(|| a.dict.cmp(&b.dict))
            .then_with(|| a.k_id.cmp(&b.k_id))
    });
}

/// How many of the plan's words the headword repeats, whether the user named
/// them (`head`) or the plan requires them as gloss evidence. An entry named
/// with the searched word is the canonical one; a variant that only mentions it
/// in a cross-reference ("同…") is not. A character that merely sits in a
/// headword is still not evidence.
fn head_hits(word: &str, plan: &Plan) -> usize {
    let lower = word.to_lowercase();
    plan.head
        .iter()
        .chain(plan.groups.iter().flatten())
        .filter(|term| !term.is_empty() && lower.contains(&term.to_lowercase()))
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(k_id: u32, word: &str, body: &str, matched: &[&str]) -> Hit {
        Hit {
            dict: 0,
            k_id,
            word: word.to_string(),
            body: body.to_string(),
            matched: matched.iter().map(|term| term.to_string()).collect(),
        }
    }

    fn plan(groups: &[&[&str]], head: &[&str]) -> Plan {
        Plan {
            groups: groups
                .iter()
                .map(|group| group.iter().map(|term| term.to_string()).collect())
                .collect(),
            head: head.iter().map(|term| term.to_string()).collect(),
        }
    }

    #[test]
    fn a_longer_term_outranks_a_shorter_one() {
        let mut hits = vec![
            hit(2, "辞穷理尽", "文辞，穷尽", &["穷", "文"]),
            hit(4, "穷而后工", "穷困不得志，诗文就写得越好", &["穷", "诗文"]),
        ];
        rank(&mut hits, &plan(&[&["穷"], &["诗", "文"]], &[]));
        assert_eq!(hits[0].word, "穷而后工");
    }

    #[test]
    fn a_headword_naming_the_word_wins_the_tie() {
        let mut hits = vec![
            hit(2, "甲条", "穷，迟钝", &["穷", "迟钝"]),
            hit(3, "穷而后工", "穷，迟钝", &["穷", "迟钝"]),
        ];
        rank(&mut hits, &plan(&[&["穷"], &["迟钝"]], &["穷"]));
        assert_eq!(hits[0].word, "穷而后工");
    }

    #[test]
    fn a_gloss_term_in_the_headword_beats_a_cross_reference() {
        let mut hits = vec![
            hit(2, "人贫智短", "指人无路可走时思想迟钝。同“人穷智短”。", &["穷", "迟钝"]),
            hit(3, "人穷智短", "穷：困厄；短：短小。指人无路可走时思想迟钝。", &["穷", "迟钝"]),
        ];
        rank(&mut hits, &plan(&[&["穷"], &["迟钝"]], &[]));
        assert_eq!(hits[0].word, "人穷智短");
    }

    #[test]
    fn ties_end_at_the_dictionary_and_k_id() {
        let mut hits = vec![
            hit(9, "乙", "穷，迟钝", &["穷", "迟钝"]),
            hit(3, "甲", "穷，迟钝", &["穷", "迟钝"]),
        ];
        rank(&mut hits, &plan(&[&["穷"], &["迟钝"]], &["穷"]));
        let order: Vec<u32> = hits.iter().map(|hit| hit.k_id).collect();
        assert_eq!(order, vec![3, 9]);
    }

    #[test]
    fn the_body_decides_between_alternatives() {
        let groups = plan(&[&["穷", "贫"], &["啰嗦", "话多"]], &[]).groups;
        let matched = match_groups("指人穷困时说话啰嗦。", &groups);
        assert_eq!(matched, vec!["穷", "啰嗦"]);
    }

    #[test]
    fn a_group_without_evidence_stays_empty() {
        let groups = plan(&[&["穷"], &["迟钝"]], &[]).groups;
        let matched = match_groups("指人穷困时说话啰嗦。", &groups);
        assert_eq!(matched, vec!["穷", ""]);
    }

    #[test]
    fn alternatives_merge_into_one_group() {
        let postings: HashMap<char, Vec<u32>> = [
            ('穷', vec![1, 3, 5]),
            ('困', vec![3, 5]),
            ('诗', vec![5, 7]),
        ]
        .into_iter()
        .collect();
        let plan = [vec!["穷".to_string(), "困".to_string()], vec!["诗".to_string()]];
        assert_eq!(recall(&postings, &plan), vec![5]);
    }

    #[test]
    fn a_page_listing_idioms_is_not_an_answer() {
        let page = "位于第2字的成语有`8` 百鸟朝凤; 坌鸟先飞; 笨鸟先飞; 飞鸟惊蛇; 飞鸟依人; 倦鸟知还; 笼鸟槛猿";
        assert!(lists_entries(page));
        let entry = "穷：困厄；短：短小。指人一到无路可走的时候，思想迟钝，办法也就不多了。";
        assert!(!lists_entries(entry));
    }

    #[test]
    fn the_fallback_reads_the_smallest_group_first() {
        let postings: HashMap<char, Vec<u32>> =
            [('穷', vec![1, 2, 3]), ('智', vec![4])].into_iter().collect();
        let groups = vec![vec!["穷".to_string()], vec!["智".to_string()]];
        assert_eq!(closest(&postings, &groups), vec![1, 2, 3, 4]);
    }

    #[test]
    fn a_missing_character_kills_the_group() {
        let postings: HashMap<char, Vec<u32>> = [('穷', vec![1, 3])].into_iter().collect();
        let plan = [vec!["穷".to_string()], vec!["诗".to_string()]];
        assert!(recall(&postings, &plan).is_empty());
    }
}
