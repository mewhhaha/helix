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

    /// On externally changed text even the saved offset can point at a copy.
    /// Accept only a unique match. Include overlapping occurrences.
    pub fn locate(&self, text: RopeSlice) -> Option<Range<usize>> {
        if self.range.start > self.range.end || self.quote.chars().count() > self.range.len() {
            return None;
        }
        let string = text.to_string();
        let mut offset = 0;
        let mut found = None;
        // Context and a short excerpt cannot disambiguate repetitive text.
        // Bound candidate checks and total verification bytes per relocation.
        let mut candidates = 4096usize;
        let mut hash_budget = string.len().saturating_mul(2).max(64 * 1024);
        while let Some(index) = string[offset..].find(&self.quote) {
            candidates = candidates.checked_sub(1)?;
            let byte = offset + index;
            let start = text.byte_to_char(byte);
            let end = start.checked_add(self.range.len())?;
            let range = start..end;
            if end <= text.len_chars() && self.context_matches(text, &range) {
                if self.selection_hash.is_some() {
                    hash_budget = hash_budget.checked_sub(text.slice(range.clone()).len_bytes())?;
                }
                if self.selection_matches(text, &range) {
                    if found.is_some() {
                        return None;
                    }
                    found = Some(range);
                }
            }
            let Some(ch) = string[byte..].chars().next() else {
                break;
            };
            offset = byte + ch.len_utf8();
        }
        found
    }
}

impl ReviewThread {
    /// Offsets into the original file are authoritative only when the text
    /// matches the immutable snapshot the reviewer actually saw.
    pub fn locate(&self, text: RopeSlice, text_hash: &str) -> Option<Range<usize>> {
        let original_hash = match self.anchor.side {
            CommentSide::Current => Some(self.snapshot.content_hash.as_str()),
            CommentSide::Base => self.snapshot.base_content_hash.as_deref(),
        };
        if original_hash == Some(text_hash) {
            let range = &self.original_anchor.range;
            if self.original_anchor.selection_matches(text, range) {
                return Some(range.clone());
            }
        }
        if self.anchor_content_hash.as_deref() == Some(text_hash) {
            return self
                .original_anchor
                .selection_matches(text, &self.anchor.range)
                .then(|| self.anchor.range.clone());
        }
        // The mapped range can shrink when the anchored code is deleted.
        // Search using the immutable selection's original length and context.
        self.original_anchor.locate(text)
    }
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
