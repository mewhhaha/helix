//! Review notes belong to a sidecar, never to the source buffer or its history.

use std::{
    ops::Range,
    path::{Path, PathBuf},
};

use super::store::{content_hash, ReviewThread};
use helix_core::RopeSlice;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommentSide {
    Current,
    Base,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentAnchor {
    pub side: CommentSide,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// Unicode character offsets, with an exclusive end.
    pub range: Range<usize>,
    /// An excerpt from the beginning of the range, bounded for large selections.
    pub quote: String,
    pub prefix: String,
    pub suffix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection_hash: Option<String>,
}

impl CommentAnchor {
    pub fn new(
        side: CommentSide,
        reference: Option<String>,
        text: RopeSlice,
        range: Range<usize>,
    ) -> Self {
        Self {
            side,
            reference,
            quote: text
                .slice(range.start..range.end.min(range.start.saturating_add(1024)))
                .to_string(),
            prefix: text
                .slice(range.start.saturating_sub(40)..range.start)
                .to_string(),
            suffix: text
                .slice(range.end..(range.end + 40).min(text.len_chars()))
                .to_string(),
            selection_hash: Some(content_hash(text.slice(range.clone()))),
            range,
        }
    }

    fn selection_matches(&self, text: RopeSlice, range: &Range<usize>) -> bool {
        let quote_len = self.quote.chars().count();
        range.start <= range.end
            && range.end <= text.len_chars()
            && range.len() == self.range.len()
            && quote_len <= range.len()
            && text.slice(range.start..range.start + quote_len) == self.quote
            && self
                .selection_hash
                .as_ref()
                .is_none_or(|hash| *hash == content_hash(text.slice(range.clone())))
    }

    fn context_matches(&self, text: RopeSlice, range: &Range<usize>) -> bool {
        let prefix = self.prefix.chars().count();
        let suffix = self.suffix.chars().count();
        let before = if prefix == 0 {
            range.start == 0
        } else {
            range.start >= prefix && text.slice(range.start - prefix..range.start) == self.prefix
        };
        let after = if suffix == 0 {
            range.end == text.len_chars()
        } else {
            suffix <= text.len_chars() - range.end
                && text.slice(range.end..range.end + suffix) == self.suffix
        };
        before || after
    }

    #[cfg(test)]
    pub fn locate(&self, text: RopeSlice) -> Option<Range<usize>> {
        relocate(text, &[(0, self)]).ok()?.remove(&0)
    }
}

/// Search all unresolved quotes on this side of a file in one pass. Only a
/// unique match with the original context and selection hash can reattach.
fn relocate(text: RopeSlice, anchors: &[(u64, &CommentAnchor)]) -> anyhow::Result<Locations> {
    use aho_corasick::AhoCorasick;
    struct Search {
        found: Option<Range<usize>>,
        candidates: usize,
        hash_budget: usize,
    }
    let mut locations = Locations::new();
    if anchors.is_empty() {
        return Ok(locations);
    }
    let searcher = AhoCorasick::new(anchors.iter().map(|(_, a)| &a.quote))?;
    let haystack = text.to_string();
    let mut states: Vec<_> = anchors
        .iter()
        .map(|_| {
            Some(Search {
                found: None,
                candidates: 4096,
                hash_budget: haystack.len().saturating_mul(2).max(64 * 1024),
            })
        })
        .collect();
    let mut remaining = states.len();
    for hit in searcher.find_overlapping_iter(&haystack) {
        let i = hit.pattern().as_usize();
        let Some(state) = &mut states[i] else {
            continue;
        };
        if !haystack.is_char_boundary(hit.start()) {
            continue;
        }
        let anchor = anchors[i].1;
        let start = text.byte_to_char(hit.start());
        if state.candidates != 0 {
            state.candidates -= 1;
            let Some(end) = start
                .checked_add(anchor.range.len())
                .filter(|end| *end <= text.len_chars())
            else {
                continue;
            };
            let range = start..end;
            if !anchor.context_matches(text, &range) {
                continue;
            }
            let cost = if anchor.selection_hash.is_some() {
                text.slice(range.clone()).len_bytes()
            } else {
                0
            };
            if let Some(budget) = state.hash_budget.checked_sub(cost) {
                state.hash_budget = budget;
                if !anchor.selection_matches(text, &range) {
                    continue;
                }
                if state.found.is_none() {
                    state.found = Some(range);
                    continue;
                }
            }
        }
        states[i] = None;
        remaining -= 1;
        if remaining == 0 {
            break;
        }
    }
    for ((id, _), state) in anchors.iter().zip(states) {
        if let Some(range) = state.and_then(|s| s.found) {
            locations.insert(*id, range);
        }
    }
    Ok(locations)
}

pub type Locations = std::collections::HashMap<u64, Range<usize>>;

pub fn locate_threads<'a>(
    text: RopeSlice,
    threads: impl IntoIterator<Item = &'a ReviewThread>,
) -> anyhow::Result<Locations> {
    let mut locations = Locations::new();
    let mut unresolved = Vec::new();
    let hash = std::cell::OnceCell::new();
    for thread in threads {
        let hash = hash.get_or_init(|| content_hash(text));
        let original = &thread.original_anchor;
        let original_hash = match thread.anchor.side {
            CommentSide::Current => Some(thread.snapshot.content_hash.as_str()),
            CommentSide::Base => thread.snapshot.base_content_hash.as_deref(),
        };
        if original_hash == Some(hash) && original.selection_matches(text, &original.range) {
            locations.insert(thread.id, original.range.clone());
        } else if thread.anchor_content_hash.as_deref() == Some(hash) {
            if original.selection_matches(text, &thread.anchor.range) {
                locations.insert(thread.id, thread.anchor.range.clone());
            }
        } else {
            unresolved.push((thread.id, original));
        }
    }
    locations.extend(relocate(text, &unresolved)?);
    Ok(locations)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReviewComment {
    pub id: u64,
    pub anchor: CommentAnchor,
    pub text: String,
}

pub fn sidecar_path(source: &Path) -> PathBuf {
    let mut name = source.as_os_str().to_owned();
    name.push(".review.json");
    PathBuf::from(name)
}
