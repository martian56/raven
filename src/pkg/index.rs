//! The curated package index behind `rvpm search` and `rvpm add <name>`.
//!
//! The index is `packages/index.toml` in the Raven repository, compiled into
//! rvpm. `RVPM_INDEX` names another index file to read instead.

use serde::Deserialize;

/// The index rvpm ships with.
pub const BUNDLED_INDEX: &str = include_str!("../../packages/index.toml");

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct IndexEntry {
    pub name: String,
    pub path: String,
    pub description: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct IndexFile {
    #[serde(default)]
    package: Vec<IndexEntry>,
}

pub fn parse_index(text: &str) -> Result<Vec<IndexEntry>, String> {
    toml::from_str::<IndexFile>(text)
        .map(|f| f.package)
        .map_err(|e| format!("invalid package index: {e}"))
}

/// The index in use: the file `RVPM_INDEX` names, or the bundled one.
pub fn load_index() -> Result<Vec<IndexEntry>, String> {
    match std::env::var_os("RVPM_INDEX") {
        Some(p) => {
            let text = std::fs::read_to_string(&p)
                .map_err(|e| format!("cannot read RVPM_INDEX '{}': {e}", p.to_string_lossy()))?;
            parse_index(&text)
        }
        None => parse_index(BUNDLED_INDEX),
    }
}

/// The entries matching every word of `query`, best first: a name match
/// ranks above a tag match, which ranks above a description match. An empty
/// query lists everything by name.
pub fn search<'a>(index: &'a [IndexEntry], query: &str) -> Vec<&'a IndexEntry> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut hits: Vec<(u32, &IndexEntry)> = index
        .iter()
        .filter_map(|e| {
            let name = e.name.to_lowercase();
            let desc = e.description.to_lowercase();
            let path = e.path.to_lowercase();
            let mut score = 0;
            for w in &words {
                score += if name == *w {
                    100
                } else if name.contains(w.as_str()) {
                    50
                } else if e.tags.iter().any(|t| t.eq_ignore_ascii_case(w)) {
                    30
                } else if desc.contains(w.as_str()) || path.contains(w.as_str()) {
                    10
                } else {
                    return None;
                };
            }
            Some((score, e))
        })
        .collect();
    hits.sort_by(|(a, x), (b, y)| b.cmp(a).then_with(|| x.name.cmp(&y.name)));
    hits.into_iter().map(|(_, e)| e).collect()
}

/// The entry named `name`, ignoring case and an omitted `raven-` prefix, so
/// `rvpm add postgres` finds `raven-postgres`.
pub fn find_by_name<'a>(index: &'a [IndexEntry], name: &str) -> Option<&'a IndexEntry> {
    let name = name.to_lowercase();
    index
        .iter()
        .find(|e| e.name.eq_ignore_ascii_case(&name))
        .or_else(|| {
            index.iter().find(|e| {
                e.name
                    .to_lowercase()
                    .strip_prefix("raven-")
                    .is_some_and(|n| n == name)
            })
        })
}

/// Index entries worth suggesting for a name that matched nothing: a close
/// spelling, or a tag or description match.
pub fn suggestions<'a>(index: &'a [IndexEntry], name: &str) -> Vec<&'a IndexEntry> {
    let mut out: Vec<&IndexEntry> = Vec::new();
    if let Some(close) = crate::error::closest_match(name, index.iter().map(|e| e.name.as_str())) {
        out.extend(index.iter().filter(|e| e.name == close));
    }
    for e in search(index, name) {
        if !out.iter().any(|o| o.path == e.path) {
            out.push(e);
        }
    }
    out.truncate(3);
    out
}
