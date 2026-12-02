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

    fn context_matches(&self, before: &str, after: &str) -> bool {
        // Empty context at capture denotes the corresponding file boundary.
        let prefix = if self.prefix.is_empty() {
            before.is_empty()
        } else {
            before.ends_with(&self.prefix)
        };
        let suffix = if self.suffix.is_empty() {
            after.is_empty()
        } else {
            after.starts_with(&self.suffix)
        };
        prefix || suffix
    }

    #[cfg(test)]
    pub fn locate(&self, text: RopeSlice) -> Option<Range<usize>> {
        relocate(text, &[(0, self)])
            .ok()?
            .remove(&0)?
            .range()
            .cloned()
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
    // Bound context probes independently from hashing. Rejected context on a
    // common short quote must not consume the expensive candidate budget.
    const MAX_HITS: usize = 1 << 20;
    for (n, hit) in searcher.find_overlapping_iter(&haystack).enumerate() {
        if n == MAX_HITS {
            for ((id, _), state) in anchors.iter().zip(states.iter_mut()) {
                if state.take().is_some() {
                    locations.insert(*id, LocateOutcome::SearchExhausted);
                }
            }
            break;
        }
        let i = hit.pattern().as_usize();
        let Some(state) = &mut states[i] else {
            continue;
        };
        if !haystack.is_char_boundary(hit.start()) {
            continue;
        }
        let (id, anchor) = anchors[i];
        let start = text.byte_to_char(hit.start());
        let Some(end) = start
            .checked_add(anchor.range.len())
            .filter(|end| *end <= text.len_chars())
        else {
            continue;
        };
        let range = start..end;
        let end_byte = text.char_to_byte(end);
        if !anchor.context_matches(&haystack[..hit.start()], &haystack[end_byte..]) {
            continue;
        }
        let cost = if anchor.selection_hash.is_some() {
            end_byte - hit.start()
        } else {
            0
        };
        let outcome = if state.candidates == 0 || state.hash_budget < cost {
            LocateOutcome::SearchExhausted
        } else {
            state.candidates -= 1;
            state.hash_budget -= cost;
            if !anchor.selection_matches(text, &range) {
                continue;
            }
            if state.found.is_none() {
                state.found = Some(range);
                continue;
            }
            LocateOutcome::Ambiguous
        };
        locations.insert(id, outcome);
        states[i] = None;
        remaining -= 1;
        if remaining == 0 {
            break;
        }
    }
    for ((id, _), state) in anchors.iter().zip(states) {
        if let Some(state) = state {
            locations.insert(
                *id,
                state
                    .found
                    .map_or(LocateOutcome::NotFound, LocateOutcome::Found),
            );
        }
    }
    Ok(locations)
}

#[derive(Debug, PartialEq, Eq)]
pub enum LocateOutcome {
    Found(Range<usize>),
    NotFound,
    Ambiguous,
    SearchExhausted,
}

impl LocateOutcome {
    pub fn range(&self) -> Option<&Range<usize>> {
        match self {
            Self::Found(range) => Some(range),
            _ => None,
        }
    }
}

pub type Locations = std::collections::HashMap<u64, LocateOutcome>;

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
            locations.insert(thread.id, LocateOutcome::Found(original.range.clone()));
        } else if thread.anchor_content_hash.as_deref() == Some(hash) {
            let outcome = if original.selection_matches(text, &thread.anchor.range) {
                LocateOutcome::Found(thread.anchor.range.clone())
            } else {
                LocateOutcome::NotFound
            };
            locations.insert(thread.id, outcome);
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
