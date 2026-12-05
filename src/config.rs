//! One config file for dictionaries and the AI provider.
//!
//! Two shapes are accepted. The YAML form mirrors tuider's `groups:` map:
//!
//! ```yaml
//! dicts: /usr/share/prev/dicts
//! group: 成语
//! groups:
//!   成语: [a.mdx, b.mdx]
//! ai:
//!   url: ...
//!   model: ...
//!   key: ${DUDU_API_KEY}
//! ```
//!
//! The env form is the original `KEY=VALUE` file, still read for
//! `--ai-config` and existing installs. Real environment variables override
//! both. A relative path in the YAML form is resolved against the file's
//! directory, the same rule group files use.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Default)]
pub(crate) struct Config {
    /// `PREV_DICTS` equivalents: files or directories (recursive).
    pub dicts: Vec<String>,
    /// `PREV_GROUP` equivalent: a group name or a path list.
    pub group: Option<String>,
    /// Named groups: name -> files or directories.
    pub groups: BTreeMap<String, Vec<String>>,
    /// `PREV_AI_*` raw values, `${NAME}` not yet expanded.
    pub ai: BTreeMap<String, String>,
    /// The variable named by a `PREV_AI_KEY=${NAME}` reference.
    pub key_reference: Option<String>,
}

impl Config {
    /// Read one config file, then apply `PREV_*` environment overrides. A
    /// missing file is an error; `None` means "environment only".
    pub(crate) fn read(path: Option<&Path>) -> Result<Config, String> {
        let mut config = match path {
            Some(path) => {
                if !path.is_file() {
                    return Err(format!("cannot read {}: no such file", path.display()));
                }
                let text = fs::read_to_string(path)
                    .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
                if is_yaml(path) {
                    from_yaml(&text, path)?
                } else {
                    from_env(&text)
                }
            }
            None => Config::default(),
        };
        config.apply_env();
        config.fill_default_dicts();
        Ok(config)
    }

    /// Merge an explicit `--ai-config` file over the default one. Dictionary
    /// paths and groups survive an AI-only file, which is how `divi-work.env`
    /// has always worked.
    pub(crate) fn merge(mut self, over: Config) -> Config {
        if !over.dicts.is_empty() {
            self.dicts = over.dicts;
        }
        if over.group.is_some() {
            self.group = over.group;
        }
        for (name, paths) in over.groups {
            self.groups.insert(name, paths);
        }
        for (key, value) in over.ai {
            self.ai.insert(key, value);
        }
        if over.key_reference.is_some() {
            self.key_reference = over.key_reference;
        }
        self
    }

    /// Real environment variables win over the file, the same rule the env
    /// form always had.
    fn apply_env(&mut self) {
        if let Ok(value) = std::env::var("PREV_DICTS") {
            self.dicts = split_list(&value);
        }
        if let Ok(value) = std::env::var("PREV_GROUP") {
            self.group = Some(value);
        }
        for key in ["PREV_AI_URL", "PREV_AI_MODEL", "PREV_AI_KEY", "PREV_AI_REASONING"] {
            if let Ok(value) = std::env::var(key) {
                self.ai.insert(key.to_string(), value);
            }
        }
        self.note_key_reference();
    }

    /// An install without `dicts:` reads the packaged directory, recursively.
    fn fill_default_dicts(&mut self) {
        if self.dicts.is_empty() {
            let packaged = PathBuf::from("/usr/share/prev/dicts");
            if packaged.is_dir() {
                self.dicts.push(packaged.to_string_lossy().into_owned());
            }
        }
    }

    fn note_key_reference(&mut self) {
        self.key_reference = self
            .ai
            .get("PREV_AI_KEY")
            .and_then(|raw| name_in_braces(raw.trim()));
    }
}

fn is_yaml(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref(),
        Some("yml") | Some("yaml")
    )
}

fn split_list(value: &str) -> Vec<String> {
    std::env::split_paths(value)
        .map(|path| path.to_string_lossy().into_owned())
        .collect()
}

/// `${NAME}` without the braces, or `None` for a literal value.
fn name_in_braces(raw: &str) -> Option<String> {
    raw.strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))
        .map(str::to_string)
}

fn from_env(text: &str) -> Config {
    let mut config = Config::default();
    for (key, value) in crate::ai::parse_env_raw(text) {
        match key.as_str() {
            "PREV_DICTS" => config.dicts = split_list(&value),
            "PREV_GROUP" => config.group = Some(value),
            key if key.starts_with("PREV_AI_") => {
                config.ai.insert(key.to_string(), value);
            }
            _ => {}
        }
    }
    config.note_key_reference();
    config
}

fn from_yaml(text: &str, path: &Path) -> Result<Config, String> {
    let doc: serde_yaml::Value =
        serde_yaml::from_str(text).map_err(|e| format!("{}: {e}", path.display()))?;
    let map = doc
        .as_mapping()
        .ok_or_else(|| format!("{}: the top level must be a map", path.display()))?;
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    let mut config = Config::default();
    if let Some(value) = map.get("dicts") {
        config.dicts = list_of_paths(value, base);
    }
    if let Some(value) = map.get("group") {
        config.group = value.as_str().map(str::to_string);
    }
    if let Some(value) = map.get("groups").and_then(serde_yaml::Value::as_mapping) {
        for (name, paths) in value {
            let Some(name) = name.as_str() else {
                continue;
            };
            config.groups.insert(name.to_string(), list_of_paths(paths, base));
        }
    }
    if let Some(value) = map.get("ai").and_then(serde_yaml::Value::as_mapping) {
        for (field, env_key) in [
            ("url", "PREV_AI_URL"),
            ("model", "PREV_AI_MODEL"),
            ("key", "PREV_AI_KEY"),
            ("reasoning", "PREV_AI_REASONING"),
        ] {
            if let Some(value) = value.get(field).and_then(serde_yaml::Value::as_str) {
                config.ai.insert(env_key.to_string(), value.to_string());
            }
        }
    }
    config.note_key_reference();
    Ok(config)
}

/// A YAML scalar or a list of scalars, resolved against the config directory.
fn list_of_paths(value: &serde_yaml::Value, base: &Path) -> Vec<String> {
    let raw = match value {
        serde_yaml::Value::String(s) => vec![s.clone()],
        serde_yaml::Value::Sequence(items) => items
            .iter()
            .filter_map(serde_yaml::Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    };
    raw.into_iter()
        .map(|raw| {
            let path = PathBuf::from(&raw);
            if path.is_absolute() {
                return raw;
            }
            // A bare name is left for the dictionary search path to resolve,
            // so `groups: 成语: [成语词典]` works without an absolute
            // path. Anything with a separator, or a file next to the config,
            // resolves against the config directory.
            let joined = base.join(&path);
            if path.components().count() > 1 || joined.exists() {
                joined.to_string_lossy().into_owned()
            } else {
                raw
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yaml_groups_and_ai_reference() {
        let dir = std::env::temp_dir().join(format!("prev-config-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("prev.yml");
        fs::write(
            &path,
            "dicts: /usr/share/prev/dicts\ngroup: 成语\ngroups:\n  成语:\n    - a.mdx\n    - sub/b.mdx\n  eng: c.mdx\nai:\n  url: https://example.test/v1/chat/completions\n  model: m\n  key: ${DADA_KEY}\n  reasoning: medium\n",
        )
        .unwrap();
        let config = Config::read(Some(&path)).unwrap();
        assert_eq!(config.dicts, vec!["/usr/share/prev/dicts"]);
        assert_eq!(config.group.as_deref(), Some("成语"));
        assert_eq!(
            config.groups["成语"],
            vec!["a.mdx".to_string(), dir.join("sub/b.mdx").to_string_lossy().into_owned()]
        );
        assert_eq!(config.groups["eng"], vec!["c.mdx".to_string()]);
        assert_eq!(config.ai["PREV_AI_MODEL"], "m");
        assert_eq!(config.ai["PREV_AI_REASONING"], "medium");
        assert_eq!(config.key_reference.as_deref(), Some("DADA_KEY"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn env_file_still_reads_dicts_and_group() {
        let config = from_env("PREV_DICTS=/a:/b\nPREV_GROUP=成语\nPREV_AI_REASONING=none\n");
        assert_eq!(config.dicts, vec!["/a", "/b"]);
        assert_eq!(config.group.as_deref(), Some("成语"));
        assert_eq!(config.ai["PREV_AI_REASONING"], "none");
    }
}
