//! Command-line mode resolution.
//!
//! Flags are parsed in `main`; this module turns the parsed fields into one
//! command. Keeping the mode as an enum stops boolean combinations from
//! deciding behavior.

use std::path::Path;

pub(crate) enum Mode {
    Serve,
    /// A headword, plus optional dictionary paths given on the same command
    /// line: `divi alpha D:/dicts/finance`.
    Lookup { word: String, paths: Vec<String> },
    Ask(String),
    Reverse(ReverseArgs),
}

pub(crate) struct ReverseArgs {
    pub(crate) groups: Vec<Vec<String>>,
    pub(crate) head: Vec<String>,
    pub(crate) limit: usize,
}

pub(crate) fn resolve_mode(
    service: bool,
    inputs: &[String],
    describe: Option<&str>,
    gloss_groups: Vec<Vec<String>>,
    head_terms: Vec<String>,
    limit: usize,
) -> Result<Mode, String> {
    let reverse = !gloss_groups.iter().all(Vec::is_empty);
    if service {
        if describe.is_some() {
            return Err("service does not accept -d".to_string());
        }
        if reverse {
            return Err("service does not accept --gloss".to_string());
        }
        return Ok(Mode::Serve);
    }
    if reverse && describe.is_some() {
        return Err("-d asks a question and --gloss ranks terms; pick one".to_string());
    }
    if let Some(question) = describe {
        return Ok(Mode::Ask(question.to_string()));
    }
    if reverse {
        return Ok(Mode::Reverse(ReverseArgs {
            groups: gloss_groups,
            head: head_terms,
            limit,
        }));
    }
    if inputs.len() == 1 {
        let only = &inputs[0];
        if Path::new(only).exists() {
            return Ok(Mode::Serve);
        }
        if looks_like_path(only) {
            // Keep a missing dictionary path a path. The loader reports it and
            // exits 1; turning it into a headword hides the spelling mistake.
            return Ok(Mode::Serve);
        }
        return Ok(Mode::Lookup {
            word: only.clone(),
            paths: Vec::new(),
        });
    }
    // `divi WORD PATH...`: the first argument is the word, and every other
    // argument must name a dictionary source. A path as the first argument
    // keeps the serve meaning, so `divi dir1 dir2` still loads both.
    if let Some((word, rest)) = inputs.split_first() {
        let word_is_path =
            Path::new(&crate::config::path_text(word)).exists() || looks_like_path(word);
        if !word_is_path
            && rest.iter().all(|raw| {
                Path::new(&crate::config::path_text(raw)).exists()
                    || looks_like_path(raw)
            })
        {
            return Ok(Mode::Lookup {
                word: word.clone(),
                paths: rest.to_vec(),
            });
        }
    }
    Ok(Mode::Serve)
}

/// A missing argument that names a dictionary stays a path; the loader reports
/// it. Bare words and dots inside a word stay headword lookups.
fn looks_like_path(raw: &str) -> bool {
    let normalized = crate::config::path_text(raw);
    let path = Path::new(&normalized);
    if path.components().count() > 1 {
        return true;
    }
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("mdx") | Some("mdd")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn bare_word_is_a_lookup() {
        assert!(matches!(
            resolve_mode(false, &inputs(&["穷而后工"]), None, Vec::new(), Vec::new(), 5),
            Ok(Mode::Lookup { word, .. }) if word == "穷而后工"
        ));
    }

    #[test]
    fn missing_dictionary_path_is_not_a_word() {
        assert!(matches!(
            resolve_mode(false, &inputs(&["missing.mdx"]), None, Vec::new(), Vec::new(), 5),
            Ok(Mode::Serve)
        ));
    }

    #[test]
    fn service_ignores_a_bare_word() {
        assert!(matches!(
            resolve_mode(true, &inputs(&["穷而后工"]), None, Vec::new(), Vec::new(), 5),
            Ok(Mode::Serve)
        ));
    }

    #[test]
    fn word_plus_dictionary_path_is_a_lookup() {
        let dict = env!("CARGO_MANIFEST_DIR");
        assert!(matches!(
            resolve_mode(false, &inputs(&["alpha", dict]), None, Vec::new(), Vec::new(), 5),
            Ok(Mode::Lookup { word, paths })
                if word == "alpha" && paths == vec![dict.to_string()]
        ));
        // Windows-style separators are a path even on a non-Windows host.
        assert!(matches!(
            resolve_mode(
                false,
                &inputs(&["alpha", r"D:\dicts\10 百科\金融"]),
                None,
                Vec::new(),
                Vec::new(),
                5
            ),
            Ok(Mode::Lookup { word, .. }) if word == "alpha"
        ));
    }

    #[test]
    fn two_directories_still_serve() {
        let dict = env!("CARGO_MANIFEST_DIR");
        assert!(matches!(
            resolve_mode(false, &inputs(&[dict, dict]), None, Vec::new(), Vec::new(), 5),
            Ok(Mode::Serve)
        ));
    }

    #[test]
    fn service_conflicts_with_a_question() {
        assert!(resolve_mode(true, &[], Some("问题"), Vec::new(), Vec::new(), 5).is_err());
    }

    #[test]
    fn question_conflicts_with_gloss() {
        let groups = vec![vec!["穷".to_string()]];
        assert!(resolve_mode(false, &[], Some("问题"), groups, Vec::new(), 5).is_err());
    }
}
