//! Lexical recall for the reverse dictionary.
//!
//! BM25 over entry bodies, scored on Chinese character bigrams and lowercased
//! Latin words. The answer space is entries with a Latin headword, because the
//! feature answers "how do you say this in English"; a Chinese query that also
//! matches a 成语 entry has no English word to offer.
//!
//! Built from an exported body snapshot at startup; see [`Index::build`].

use std::collections::HashMap;

/// One indexed entry: where it lives and what it is called.
pub(crate) struct Doc {
    pub dict: u32,
    pub k_id: u32,
    pub word: String,
}

pub(crate) struct Hit {
    pub dict: u32,
    pub k_id: u32,
    pub word: String,
    pub score: f32,
}

pub(crate) struct Index {
    docs: Vec<Doc>,
    tfs: Vec<HashMap<String, u16>>,
    lens: Vec<usize>,
    idf: HashMap<String, f32>,
    avg: f32,
}

/// Chinese runs become overlapping bigrams, Latin runs become words. Single
/// characters stand alone so a one-character query still matches.
pub(crate) fn terms(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cjk: Vec<char> = Vec::new();
    let mut latin = String::new();
    let flush_cjk = |run: &mut Vec<char>, out: &mut Vec<String>| {
        if run.len() == 1 {
            out.push(run[0].to_string());
        } else {
            for pair in run.windows(2) {
                out.push(pair.iter().collect());
            }
        }
        run.clear();
    };
    let flush_latin = |word: &mut String, out: &mut Vec<String>| {
        if !word.is_empty() {
            out.push(std::mem::take(word));
        }
    };
    for ch in text.chars() {
        if ('\u{4e00}'..='\u{9fff}').contains(&ch) {
            flush_latin(&mut latin, &mut out);
            cjk.push(ch);
        } else if ch.is_ascii_alphanumeric() || ch == '\'' {
            flush_cjk(&mut cjk, &mut out);
            latin.push(ch.to_ascii_lowercase());
        } else {
            flush_cjk(&mut cjk, &mut out);
            flush_latin(&mut latin, &mut out);
        }
    }
    flush_cjk(&mut cjk, &mut out);
    flush_latin(&mut latin, &mut out);
    out
}

impl Index {
    /// `rows` are (dict id, entry id, headword, body). Bodies are truncated to
    /// keep a run of boilerplate from dominating the term counts.
    pub fn build(rows: Vec<(u32, u32, String, String)>) -> Index {
        let mut docs = Vec::with_capacity(rows.len());
        let mut tfs = Vec::with_capacity(rows.len());
        let mut lens = Vec::with_capacity(rows.len());
        let mut df: HashMap<String, u32> = HashMap::new();
        for (dict, k_id, word, body) in rows {
            let mut tf: HashMap<String, u16> = HashMap::new();
            let toks = terms(&body);
            for term in &toks {
                let slot = tf.entry(term.clone()).or_insert(0);
                *slot = slot.saturating_add(1);
            }
            for term in tf.keys() {
                *df.entry(term.clone()).or_insert(0) += 1;
            }
            docs.push(Doc { dict, k_id, word });
            tfs.push(tf);
            lens.push(toks.len().min(1200));
        }
        let n = docs.len().max(1) as f32;
        let avg = (lens.iter().sum::<usize>() as f32 / n).max(1.0);
        let idf = df
            .into_iter()
            .map(|(term, d)| {
                let d = d as f32;
                (term, (1.0 + (n - d + 0.5) / (d + 0.5)).ln())
            })
            .collect();
        Index { docs, tfs, lens, idf, avg }
    }

    pub fn len(&self) -> usize {
        self.docs.len()
    }

    /// Top `k` entries by BM25 score, ties broken by entry order.
    pub fn search(&self, query: &str, k: usize) -> Vec<Hit> {
        const K1: f32 = 1.2;
        const B: f32 = 0.75;
        let mut weights: HashMap<String, f32> = HashMap::new();
        for term in terms(query) {
            if let Some(&idf) = self.idf.get(&term) {
                *weights.entry(term).or_insert(0.0) += idf;
            }
        }
        let mut scored: Vec<(f32, usize)> = Vec::new();
        for (i, tf) in self.tfs.iter().enumerate() {
            let mut score = 0.0;
            for (term, weight) in &weights {
                let Some(&f) = tf.get(term.as_str()) else { continue };
                let f = f as f32;
                let norm = K1 * (1.0 - B + B * self.lens[i] as f32 / self.avg);
                score += weight * f * (K1 + 1.0) / (f + norm);
            }
            if score > 0.0 {
                scored.push((score, i));
            }
        }
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        let mut seen: Vec<String> = Vec::new();
        let mut hits = Vec::new();
        for (score, i) in scored {
            // "hell and gone", "hellandgone" and "hell-and-gone" are the same
            // answer; the first one by score keeps the slot.
            let key = headword_key(&self.docs[i].word);
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            hits.push(Hit {
                dict: self.docs[i].dict,
                k_id: self.docs[i].k_id,
                word: self.docs[i].word.clone(),
                score,
            });
            if hits.len() == k {
                break;
            }
        }
        hits
    }
}

/// Variant spellings of one headword collapse to the same key.
pub(crate) fn headword_key(word: &str) -> String {
    word.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(dict: u32, k_id: u32, word: &str, body: &str) -> (u32, u32, String, String) {
        (dict, k_id, word.to_string(), body.to_string())
    }

    #[test]
    fn terms_split_scripts() {
        assert_eq!(terms("完蛋了"), vec!["完蛋", "蛋了"]);
        assert_eq!(terms("a bunch"), vec!["a", "bunch"]);
        assert_eq!(terms("混合 mix"), vec!["混合", "mix"]);
        assert_eq!(terms("单"), vec!["单"]);
    }

    #[test]
    fn ranks_the_matching_entry_first() {
        let index = Index::build(vec![
            row(0, 1, "hell and gone", "偏僻的地方，鬼才知道在哪"),
            row(0, 2, "chicken out", "因胆小而食言，临阵退缩"),
            row(0, 3, "hot shit", "自以为了不起的人"),
        ]);
        let hits = index.search("那地方很偏僻，鬼才知道在哪", 3);
        assert_eq!(hits[0].word, "hell and gone");
        assert_eq!((hits[0].dict, hits[0].k_id), (0, 1));
    }

    #[test]
    fn collapses_spelling_variants() {
        let index = Index::build(vec![
            row(0, 1, "hell and gone", "偏僻的地方"),
            row(0, 2, "hellandgone", "偏僻的地方"),
            row(0, 3, "hell-and-gone", "偏僻的地方"),
            row(0, 4, "middle of nowhere", "荒无人烟的地方"),
        ]);
        let hits = index.search("偏僻的地方", 5);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].word, "hell and gone");
    }

    #[test]
    fn empty_query_returns_nothing() {
        let index = Index::build(vec![row(0, 1, "x", "内容")]);
        assert!(index.search("", 5).is_empty());
    }
}
