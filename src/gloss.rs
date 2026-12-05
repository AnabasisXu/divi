//! Definition text and the character index over it.
//!
//! A gloss search needs two things: the part of an entry that defines the word,
//! and candidate entries found without decompressing the whole dictionary. Both
//! live here so the tool layer and `reverse` share one implementation.

use crate::dict::Dict;
use crate::text::{definition_region, is_cjk, strip_html, strip_html_lines};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Postings one dictionary index may hold before it is abandoned. The largest
/// real dictionary measured (49k entries, 8.3M chars) needs ~5M, so this caps
/// the worst case at roughly 100 MB instead of letting the process run out.
const GLOSS_INDEX_MAX_POSTINGS: usize = 24_000_000;
/// Postings every index together may hold for the life of the process. The
/// per-dictionary cap alone lets N large dictionaries asked at once multiply
/// the memory ceiling by N.
const GLOSS_TOTAL_POSTINGS: usize = 48_000_000;
static GLOSS_POSTINGS: AtomicUsize = AtomicUsize::new(0);

/// Inverted index from a lowercased character to the entries whose body
/// contains it. Built once per dictionary on the first gloss search, so a
/// whole-dictionary body search looks candidates up instead of decompressing
/// every entry in id order.
pub(crate) struct GlossIndex {
    /// Lowercased character to the k_ids whose body holds it, ascending:
    /// `collect_postings` walks k_ids upward and pushes once per entry.
    postings: HashMap<char, Vec<u32>>,
    /// Entries that made it into the index.
    entries: u32,
}

impl GlossIndex {
    /// Character postings, for callers that rank instead of filtering.
    pub(crate) fn postings(&self) -> &HashMap<char, Vec<u32>> {
        &self.postings
    }

    /// Entries that made it into the index.
    pub(crate) fn entries(&self) -> u32 {
        self.entries
    }

    /// Index a whole dictionary, or give up when the postings would outgrow
    /// `GLOSS_INDEX_MAX_POSTINGS`; the caller then falls back to a bounded scan.
    /// Decompression dominates the build, so k_ids are split across workers and
    /// the per-worker maps merge in range order.
    pub(crate) fn build(dict: &Dict) -> Option<GlossIndex> {
        if GLOSS_POSTINGS.load(Ordering::Relaxed) >= GLOSS_TOTAL_POSTINGS {
            return None;
        }
        let started = std::time::Instant::now();
        let count = dict.mdx.count() as u32;
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(1, 8) as u32;
        let chunk = count.div_ceil(workers).max(1);
        // Each worker owns a slice of the budget; the merge re-checks the total
        // so a dictionary that is too large still falls back.
        let slice = GLOSS_INDEX_MAX_POSTINGS / workers as usize + 1;
        let mut parts: Vec<Part> = Vec::new();
        let mut within = true;
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .filter_map(|w| {
                    let start = w * chunk + 1;
                    (start <= count).then(|| {
                        let end = ((w + 1) * chunk).min(count);
                        scope.spawn(move || collect_range(dict, start, end, slice))
                    })
                })
                .collect();
            for handle in handles {
                match handle.join().unwrap_or(None) {
                    Some(part) => parts.push(part),
                    None => within = false,
                }
            }
        });
        let built = if within {
            let index = merge(parts);
            let total: usize = index.postings.values().map(Vec::len).sum();
            if total > GLOSS_INDEX_MAX_POSTINGS {
                None
            } else {
                // Two builds can pass the check above together; the atomic add
                // decides, and the loser frees its reservation.
                let used = GLOSS_POSTINGS.fetch_add(total, Ordering::Relaxed);
                if used + total > GLOSS_TOTAL_POSTINGS {
                    GLOSS_POSTINGS.fetch_sub(total, Ordering::Relaxed);
                    None
                } else {
                    Some(index)
                }
            }
        } else {
            None
        };
        match &built {
            Some(index) => {
                let postings: usize = index.postings.values().map(Vec::len).sum();
                eprintln!(
                    "prev: gloss index {}: {} entries, {} postings, {} ms",
                    dict.name,
                    index.entries,
                    postings,
                    started.elapsed().as_millis()
                );
            }
            None => eprintln!(
                "prev: gloss index {} abandoned after {} ms (postings budget)",
                dict.name,
                started.elapsed().as_millis()
            ),
        }
        built
    }

    /// Entries whose body may contain `needle`, ascending; empty means some
    /// character of the needle never occurs, so no body can hold the string.
    /// Only the unit tests call it now; the tool goes through `intersect_terms`.
    #[cfg(test)]
    pub(crate) fn candidates(&self, needle: &str) -> Option<Vec<u32>> {
        intersect(&self.postings, needle)
    }

}

/// Navigation pages list every headword as an `entry://` link and define
/// nothing. Beyond this many links a body is treated as an index page.
const NAV_LINKS: usize = 20;

struct Part {
    postings: HashMap<char, Vec<u32>>,
    entries: u32,
}

/// One worker's k_id range. Navigation pages are skipped: they carry no
/// definitions and would flood the postings with every headword they list.
fn collect_range(dict: &Dict, start: u32, end: u32, max: usize) -> Option<Part> {
    let mut postings: HashMap<char, Vec<u32>> = HashMap::new();
    let mut seen: HashSet<char> = HashSet::new();
    let mut total = 0usize;
    let mut entries = 0u32;
    for k_id in start..=end {
        let Some(raw) = raw_body(dict, k_id) else {
            continue;
        };
        if raw.matches("entry://").count() > NAV_LINKS {
            continue;
        }
        seen.clear();
        let definition = definition_region(&raw).unwrap_or(&raw);
        for ch in strip_html(definition).to_lowercase().chars() {
            if !seen.insert(ch) {
                continue;
            }
            total += 1;
            if total > max {
                return None;
            }
            postings.entry(ch).or_default().push(k_id);
        }
        entries += 1;
    }
    Some(Part { postings, entries })
}

/// Ranges arrive in ascending k_id order, so extending each posting list keeps
/// it sorted without another pass.
fn merge(parts: Vec<Part>) -> GlossIndex {
    let mut postings: HashMap<char, Vec<u32>> = HashMap::new();
    let mut entries = 0u32;
    for part in parts {
        entries += part.entries;
        for (ch, ids) in part.postings {
            postings.entry(ch).or_default().extend(ids);
        }
    }
    GlossIndex { postings, entries }
}

/// Build postings out of `(k_id, plain body)` pairs, k_ids ascending. Split
/// from `build` so the budget branch is testable without a real .mdx file.
#[cfg(test)]
fn collect_postings(
    entries: impl IntoIterator<Item = (u32, String)>,
    max: usize,
) -> Option<GlossIndex> {
    let mut postings: HashMap<char, Vec<u32>> = HashMap::new();
    let mut seen: HashSet<char> = HashSet::new();
    let mut total = 0usize;
    let mut indexed = 0u32;
    for (k_id, plain) in entries {
        seen.clear();
        for ch in plain.to_lowercase().chars() {
            if !seen.insert(ch) {
                continue;
            }
            total += 1;
            if total > max {
                return None;
            }
            postings.entry(ch).or_default().push(k_id);
        }
        indexed += 1;
    }
    Some(GlossIndex {
        postings,
        entries: indexed,
    })
}

/// Candidate k_ids for a needle: the shortest posting list is the base, every
/// other character narrows it. `None` only for a needle without characters.
pub(crate) fn intersect(postings: &HashMap<char, Vec<u32>>, needle: &str) -> Option<Vec<u32>> {
    let mut chars: Vec<char> = Vec::new();
    for ch in needle.to_lowercase().chars() {
        if !chars.contains(&ch) {
            chars.push(ch);
        }
    }
    if chars.is_empty() {
        return None;
    }
    let mut lists: Vec<&Vec<u32>> = Vec::with_capacity(chars.len());
    for ch in &chars {
        match postings.get(ch) {
            Some(list) => lists.push(list),
            None => return Some(Vec::new()),
        }
    }
    lists.sort_by_key(|list| list.len());
    let (base, rest) = lists.split_first()?;
    Some(
        base.iter()
            .copied()
            .filter(|k_id| rest.iter().all(|list| list.binary_search(k_id).is_ok()))
            .collect(),
    )
}

/// Candidate k_ids that may hold every term: each term narrows the set, so a
/// question naming two concepts ("穷" + "思想迟钝") can be answered by one call
/// instead of two searches the model has to compare itself. A term with no
/// character at all is skipped; a term whose character never occurs empties
/// the result. `None` means no usable term was left.
pub(crate) fn intersect_terms(
    postings: &HashMap<char, Vec<u32>>,
    terms: &[&str],
) -> Option<Vec<u32>> {
    let mut result: Option<Vec<u32>> = None;
    for term in terms {
        let Some(ids) = intersect(postings, term) else {
            continue;
        };
        result = Some(match result {
            None => ids,
            Some(prev) => prev
                .into_iter()
                .filter(|k_id| ids.binary_search(k_id).is_ok())
                .collect(),
        });
        if result.as_ref().is_some_and(Vec::is_empty) {
            break;
        }
    }
    result
}

/// Gloss searches read the definition, not the whole entry: quotations and
/// examples repeat common characters and would bury the entry that defines the
/// relation.
pub(crate) fn gloss_body(dict: &Dict, k_id: u32) -> Option<String> {
    let raw = raw_body(dict, k_id)?;
    Some(strip_html(definition_region(&raw).unwrap_or(&raw)))
}

/// The entry as printed lines, one label per line. The CLI lookup uses this;
/// the tool layer stays on `plain_body`, which is one flat line.
pub(crate) fn entry_lines(dict: &Dict, k_id: u32) -> Option<String> {
    // The whole entry, not just the definition block: a reader asking for a
    // word wants its pronunciation, source and examples too.
    Some(strip_html_lines(&raw_body(dict, k_id)?))
}

/// Everything the entry says, tags stripped; used for filtering.
pub(crate) fn plain_body(dict: &Dict, k_id: u32) -> Option<String> {
    Some(strip_html(&raw_body(dict, k_id)?))
}

/// Entry markup before tags are stripped. The index skips navigation pages by
/// counting `entry://` links here, which stripping would erase.
pub(crate) fn raw_body(dict: &Dict, k_id: u32) -> Option<String> {
    dict.mdx.text(k_id).ok()?
}

/// Bigrams that recur across the matching bodies, most frequent first. These
/// are the words the entry language actually uses, so a model can pick one for
/// `also` instead of translating the question into a synonym the body never
/// contains. Stopwords and the needles themselves are left out.
pub(crate) fn facet_terms<'a>(
    bodies: impl Iterator<Item = &'a str>,
    needles: &[String],
    max: usize,
) -> Vec<(String, usize)> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut scanned = 0usize;
    for body in bodies {
        if scanned == FACET_BODY_LIMIT {
            break;
        }
        scanned += 1;
        let lower = body.to_lowercase();
        let chars: Vec<(usize, char)> = lower.char_indices().collect();
        let mut seen: Vec<&str> = Vec::with_capacity(64);
        for pair in chars.windows(2) {
            let (start, first) = pair[0];
            let (next, second) = pair[1];
            if !is_cjk(first) || !is_cjk(second) {
                continue;
            }
            let gram = &lower[start..next + second.len_utf8()];
            if FACET_STOP.contains(&gram) || needles.iter().any(|n| n.as_str() == gram) {
                continue;
            }
            if seen.contains(&gram) {
                continue;
            }
            seen.push(gram);
            match counts.get_mut(gram) {
                Some(count) => *count += 1,
                None => {
                    counts.insert(gram.to_string(), 1);
                }
            }
        }
    }
    let mut rows: Vec<(String, usize)> = counts
        .into_iter()
        .filter(|(_, count)| *count >= FACET_MIN_COUNT)
        .collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    rows.truncate(max);
    rows
}

/// Words that appear in nearly every definition and say nothing about the
/// concept the user asked for.
pub(crate) const FACET_STOP: &[&str] = &[
    // Function words and definition boilerplate. Structural labels are why a
    // whole-dictionary build would otherwise suggest 用法, 类别, 示例 first.
    "形容", "比喻", "没有", "的人", "一个", "什么", "就是", "可以", "表示", "用来",
    "指人", "指事", "指物", "现在", "后来", "因此", "所以", "以及", "或者", "但是",
    "不是", "不能", "这样", "那样", "时间", "事情", "意思", "用于", "谓语", "定语",
    "宾语", "主语", "补语", "状语", "对于", "关于", "自己", "别人", "十分", "非常",
    "也有", "这个", "用法", "实用", "真实", "类别", "示例", "例句", "出处", "拼音",
    "近义", "反义", "同义", "歇后", "语法", "英文", "日文", "德文", "俄文", "注音",
    "释义", "解释", "本义", "引申", "泛指", "特指", "原指", "后指", "现指", "多指",
    "借指", "事物", "情况", "样子", "地方", "时候", "方面", "数量", "程度",
];
const FACET_MIN_COUNT: usize = 2;
/// Bodies read for facets; the page itself already reads every candidate, this
/// only bounds the bigram pass for a very common term.
const FACET_BODY_LIMIT: usize = 600;

#[cfg(test)]
mod tests {
    use super::*;


    fn postings(rows: &[(char, &[u32])]) -> HashMap<char, Vec<u32>> {
        rows.iter().map(|(ch, ids)| (*ch, ids.to_vec())).collect()
    }

    #[test]
    fn intersect_takes_the_shortest_list_and_keeps_order() {
        let map = postings(&[
            ('穷', &[1, 4, 9, 12]),
            ('困', &[4, 9, 12]),
            ('人', &[9, 12]),
        ]);
        assert_eq!(intersect(&map, "穷困"), Some(vec![4, 9, 12]));
        assert_eq!(intersect(&map, "困穷"), Some(vec![4, 9, 12]));
        assert_eq!(intersect(&map, "穷困人"), Some(vec![9, 12]));
        assert_eq!(intersect(&map, "穷人"), Some(vec![9, 12]));
        assert_eq!(intersect(&map, "困人"), Some(vec![9, 12]));
        // A repeated character must not change the result.
        assert_eq!(intersect(&map, "困困人"), Some(vec![9, 12]));
    }

    #[test]
    fn intersect_returns_empty_for_a_missing_character() {
        let map = postings(&[('穷', &[1, 4])]);
        assert_eq!(intersect(&map, "穷富"), Some(Vec::new()));
        assert_eq!(intersect(&map, "富"), Some(Vec::new()));
        // No characters at all is not a search the callers can use.
        assert_eq!(intersect(&map, ""), None);
    }

    #[test]
    fn intersect_terms_needs_every_term_in_the_same_entry() {
        let map = postings(&[
            ('穷', &[1, 4, 9]),
            ('说', &[4, 9, 12]),
            ('话', &[4, 9, 12]),
            ('迟', &[9]),
        ]);
        assert_eq!(intersect_terms(&map, &["穷", "说话"]), Some(vec![4, 9]));
        assert_eq!(
            intersect_terms(&map, &["穷", "说", "迟"]),
            Some(vec![9])
        );
        // One term whose character never occurs empties the intersection.
        assert_eq!(intersect_terms(&map, &["穷", "富"]), Some(Vec::new()));
        // A term without characters is skipped rather than emptying it.
        assert_eq!(intersect_terms(&map, &["穷", ""]), Some(vec![1, 4, 9]));
        assert_eq!(intersect_terms(&map, &[]), None);
    }

    #[test]
    fn postings_budget_abandons_a_large_dictionary() {
        let entries = vec![
            (1, "穷困".to_string()),
            (2, "穷穷".to_string()),
            (3, "AB".to_string()),
        ];
        let index = collect_postings(entries.clone(), 5).unwrap();
        assert_eq!(index.entries, 3);
        assert_eq!(index.postings[&'穷'], vec![1, 2], "one posting per entry");
        assert_eq!(index.postings[&'困'], vec![1]);
        assert_eq!(index.postings[&'a'], vec![3]);
        assert!(index.postings.get(&'A').is_none(), "keys are lowercased");
        assert_eq!(index.candidates("穷"), Some(vec![1, 2]));
        assert_eq!(index.candidates("穷困"), Some(vec![1]));

        // Five postings fit; one less abandons the whole index.
        assert!(collect_postings(entries, 4).is_none());
    }
}
