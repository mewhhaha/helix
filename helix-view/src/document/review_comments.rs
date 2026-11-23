//! Review notes belong to a sidecar, never to the source buffer or its history.

use std::{
    ops::Range,
    path::{Path, PathBuf},
};

use anyhow::{bail, Context, Result};
use helix_core::{Assoc, ChangeSet, Rope, RopeSlice};
use serde::{Deserialize, Serialize};

use super::Document;
use crate::DocumentId;

pub(crate) struct ReviewCommentTarget {
    pub source: DocumentId,
    pub id: u64,
    pub previous: Option<String>,
    pub was_dirty: bool,
}

mod store;
pub use store::{
    content_hash, default_author, read_sidecar, ReviewMessage, ReviewSession, ReviewSidecar,
    ReviewSnapshot, ReviewStore, ReviewThread,
};
pub(super) type ReviewComments = ReviewStore;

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

/// Editor-local positions. Source edits move these without dirtying messages
/// or publishing coordinates from an unsaved buffer.
#[derive(Clone)]
pub(super) struct TrackedAnchor {
    range: Range<usize>,
    matches: bool,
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

impl Document {
    /// Internal editable buffer whose text is persisted in its source's sidecar.
    pub fn review_comment_target(&self) -> Option<(DocumentId, u64)> {
        self.review_comment_target
            .as_ref()
            .map(|target| (target.source, target.id))
    }

    pub fn review_comments(&self) -> &[ReviewComment] {
        &self.review_comments.comments
    }

    pub fn review_comments_generation(&self) -> u64 {
        self.review_comments.generation
    }

    pub fn review_comments_dirty(&self) -> bool {
        self.review_comments.dirty
    }

    pub fn review_comment(&self, id: u64) -> Option<&ReviewComment> {
        self.review_comments()
            .iter()
            .find(|comment| comment.id == id)
    }

    pub fn load_review_comments(&mut self) -> Result<()> {
        let Some(source) = self.path().map(Path::to_owned) else {
            return Ok(());
        };
        let selected = self
            .is_diff_mode_read_only()
            .then(|| self.review_session().map(|review| review.id.clone()))
            .flatten();
        if self.review_comments.load(&source)? {
            self.track_review_anchors();
            if self.review_comments.editor_snapshot.is_none()
                && self.review_session().is_some_and(|session| {
                    session.snapshot.content_hash.is_empty()
                        || session.snapshot.content_hash == content_hash(self.text().slice(..))
                })
            {
                self.accept_review_snapshot();
            }
        }
        if let Some(id) = selected {
            self.restore_review_session(&id);
        }
        Ok(())
    }

    pub(super) fn refresh_review_anchors_after_reload(&mut self, text_changed: bool) {
        // An external edit can insert an identical copy at the old offset.
        // Validate against the new text, including previously detached threads.
        if text_changed && !self.review_comments.locations.is_empty() {
            self.review_comments.locations.clear();
            self.review_comments.generation = self.review_comments.generation.wrapping_add(1);
            self.review_comments.rebuild_comments();
        }
        self.track_review_anchors();
    }

    fn track_review_anchors(&mut self) {
        let text = self.text.slice(..);
        let store = &mut self.review_comments;
        let mut hash = None;
        let mut recovered = false;
        for thread in &store.data.threads {
            if thread.anchor.side != CommentSide::Current
                || store
                    .locations
                    .get(&thread.id)
                    .is_some_and(|location| location.matches)
            {
                continue;
            }
            let hash = hash.get_or_insert_with(|| content_hash(text));
            if let Some(range) = thread.locate(text, hash) {
                store.anchors_moved |= range != thread.anchor.range;
                store.locations.insert(
                    thread.id,
                    TrackedAnchor {
                        range,
                        matches: true,
                    },
                );
                recovered = true;
            } else if thread.anchor_content_hash.as_ref() == Some(hash)
                && thread.anchor.range.end <= text.len_chars()
            {
                store
                    .locations
                    .entry(thread.id)
                    .or_insert_with(|| TrackedAnchor {
                        range: thread.anchor.range.clone(),
                        matches: false,
                    });
            }
        }
        if recovered {
            store.generation = store.generation.wrapping_add(1);
            store.rebuild_comments();
        }
    }

    pub(crate) fn current_review_range(&self, thread: u64) -> Option<Range<usize>> {
        self.review_comments
            .locations
            .get(&thread)
            .filter(|location| location.matches)
            .map(|location| location.range.clone())
    }

    pub(crate) fn accept_review_snapshot(&mut self) {
        self.review_comments.editor_snapshot = self
            .review_session()
            .map(|session| (session.id.clone(), session.snapshot.clone()));
    }

    pub fn review_store(&self) -> &ReviewStore {
        &self.review_comments
    }

    pub fn review_session(&self) -> Option<&ReviewSession> {
        self.review_comments.active()
    }

    pub fn local_review_branch(&self) -> Option<&str> {
        self.local_review_revision
            .as_ref()
            .and_then(|revision| revision.branch.as_deref())
    }

    pub fn activate_review_session(&mut self, id: &str) -> Result<()> {
        self.review_comments.activate(id)
    }

    pub(crate) fn restore_review_session(&mut self, id: &str) {
        if let Some(session) = self.review_comments.session(id) {
            self.review_comments.data.active_review = Some(session.id.clone());
        }
    }

    pub fn begin_review_session(&mut self, pr: Option<String>) -> Result<()> {
        let was_dirty = self.review_comments.dirty;
        self.select_review_session(pr, true)?;
        self.track_review_anchors();
        if !self.review_comments.data.threads.is_empty() && self.review_comments.dirty {
            self.save_review_comments()?;
        } else {
            // Merely viewing a diff doesn't create a sidecar. The first note
            // persists the captured session along with its thread.
            self.review_comments.dirty = was_dirty;
        }
        Ok(())
    }

    pub fn review_comment_thread(&self, id: u64) -> Option<&ReviewThread> {
        self.review_comments.message_thread(id)
    }

    pub fn review_comment_visible(&self, id: u64) -> bool {
        self.review_comment_thread(id).is_some_and(|thread| {
            !thread.resolved
                && self.review_session().is_some_and(|review| {
                    thread.review_id == review.id
                        && review.target == self.review_diff_reference().unwrap_or("HEAD")
                })
        })
    }

    fn select_review_session(&mut self, pr: Option<String>, refresh: bool) -> Result<String> {
        self.load_review_comments()?;
        let target = self.review_diff_reference().unwrap_or("HEAD").to_owned();
        let revision = self
            .review_diff
            .as_ref()
            .and_then(|base| base.revision.as_ref())
            .or(self.local_review_revision.as_ref());
        let branch = revision.and_then(|revision| revision.branch.clone());
        let pr = pr.or_else(|| {
            self.review_session()
                .filter(|review| review.target == target && review.branch == branch)
                .and_then(|review| review.pr.clone())
        });
        let snapshot = ReviewSnapshot {
            target_commit: revision.map(|revision| revision.target_commit.clone()),
            base_commit: revision.map(|revision| revision.base_commit.clone()),
            head_commit: revision.map(|revision| revision.head_commit.clone()),
            content_hash: content_hash(self.text().slice(..)),
            base_content_hash: self
                .review_diff
                .as_ref()
                .map(|base| base.base_hash.clone())
                .or_else(|| {
                    self.review_diff_handle()
                        .map(|handle| content_hash(handle.load().diff_base().slice(..)))
                }),
        };
        let mut session = ReviewSession::new(target, branch, pr, snapshot);
        if let Some(saved) = self.review_comments.session(&session.id) {
            let expected = &saved.snapshot;
            let actual = &session.snapshot;
            let observed = self
                .review_comments
                .editor_snapshot
                .as_ref()
                .filter(|(id, _)| saved.recognizes(id))
                .map(|(_, snapshot)| snapshot);
            let changed_externally = observed.is_some_and(|snapshot| snapshot != expected);
            let different_base = expected.head_commit.is_some()
                && (expected.head_commit != actual.head_commit
                    || expected.target_commit != actual.target_commit
                    || expected.base_commit != actual.base_commit
                    || expected.base_content_hash != actual.base_content_hash);
            if !refresh && expected != actual && (different_base || changed_externally) {
                bail!("Review snapshot changed; reconcile any local source edits and run :review-mode {} before adding a comment", session.target);
            }
            // A newly discovered sidecar may describe a newer on-disk file
            // than this buffer. Conversely, an old sidecar can legitimately
            // be refreshed for a newly saved file. Check the source on this
            // conflict only, including when the user explicitly enters review.
            if observed != Some(expected)
                && !expected.content_hash.is_empty()
                && expected.content_hash != actual.content_hash
                && !self.matches_review_source()?
            {
                bail!("Review source differs from disk; reconcile any local edits and refresh the review before adding a comment");
            }
        }
        session.editor_only = true;
        let id = self.review_comments.select(session);
        self.accept_review_snapshot();
        Ok(id)
    }

    fn matches_review_source(&self) -> Result<bool> {
        let path = self
            .path()
            .context("Review comments require a source path")?;
        match std::fs::File::open(path) {
            Ok(mut file) => {
                let (disk, ..) = super::from_reader(&mut file, Some(self.encoding()))?;
                Ok(&disk == self.text())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(self.text().len_chars() == 0)
            }
            Err(error) => Err(error.into()),
        }
    }

    pub fn add_review_comment(&mut self, anchor: CommentAnchor) -> Result<u64> {
        if self.path().is_none() {
            bail!("Save this buffer to a file before adding review comments");
        }
        if self.local_review_revision.is_none()
            && self
                .review_diff
                .as_ref()
                .is_none_or(|base| base.revision.is_none())
            && self.vcs_controller.is_running()
        {
            bail!("Review baseline is still loading; retry when Git preparation finishes");
        }
        // Pending startup and non-Git buffers can still hold local notes. A
        // deleted-row anchor carries its selected target even in that case.
        let target = match anchor.side {
            CommentSide::Current => self.review_diff_reference().unwrap_or("HEAD"),
            CommentSide::Base => anchor.reference.as_deref().unwrap_or("HEAD"),
        }
        .to_owned();
        let id = if self.review_diff_reference().unwrap_or("HEAD") == target {
            self.select_review_session(None, false)?
        } else {
            let mut session = ReviewSession::new(
                target,
                None,
                None,
                ReviewSnapshot {
                    content_hash: content_hash(self.text().slice(..)),
                    ..ReviewSnapshot::default()
                },
            );
            session.editor_only = true;
            self.review_comments.select(session)
        };
        let location = (anchor.side == CommentSide::Current).then(|| TrackedAnchor {
            range: anchor.range.clone(),
            matches: true,
        });
        let thread = self
            .review_comments
            .add(&id, anchor, default_author(), String::new())?;
        if let Some(location) = location {
            self.review_comments.locations.insert(thread, location);
        }
        Ok(thread)
    }

    pub fn reply_review_comment(&mut self, thread: u64) -> Result<u64> {
        self.review_comments
            .reply(thread, default_author(), String::new())
    }

    pub fn set_review_comment_text(&mut self, id: u64, text: String) -> bool {
        self.review_comments.set_text(id, text)
    }

    pub fn resolve_review_thread(&mut self, id: u64, resolved: bool) -> Result<()> {
        let previous = self.review_comments.clone();
        self.review_comments.resolve(id, resolved)?;
        if let Err(error) = self.save_review_comments() {
            self.review_comments = previous;
            return Err(error);
        }
        Ok(())
    }

    pub fn remove_review_comment(&mut self, id: u64) -> Result<()> {
        let previous = self.review_comments.clone();
        self.review_comments.remove(id)?;
        if let Err(error) = self.save_review_comments() {
            self.review_comments = previous;
            return Err(error);
        }
        Ok(())
    }

    pub fn cancel_review_comment_edit(
        &mut self,
        id: u64,
        previous: Option<String>,
        was_dirty: bool,
    ) {
        if let Some(text) = previous {
            self.set_review_comment_text(id, text);
        } else {
            let _ = self.review_comments.remove(id);
        }
        self.review_comments.dirty = was_dirty;
        self.review_comments.error = None;
        let result = if was_dirty {
            self.load_review_comments()
        } else if let Some(path) = self.path().map(Path::to_owned) {
            self.review_comments
                .discard(&path)
                .map(|()| self.track_review_anchors())
        } else {
            Ok(())
        };
        if let Err(error) = result {
            log::warn!("Cannot reload review comments: {error:#}");
        }
    }

    pub fn save_review_comments(&mut self) -> Result<()> {
        let source = self
            .path()
            .context("Review comments require a source path")?
            .to_owned();
        self.review_comments.save(&source)
    }

    /// Only persist mapped anchors when the completed save matches this buffer.
    /// An older queued save must not publish positions from newer unsaved edits.
    pub fn save_review_comments_after_source_write(
        &mut self,
        text: &Rope,
        path: &Path,
    ) -> Result<()> {
        if self.review_comments.anchors_moved
            && !self.is_diff_mode_read_only()
            && self.path() == Some(path)
            && self.text().is_instance(text)
        {
            // Get the latest agent edits under the same lock as the write. A
            // pending message edit still goes through the regular conflict check.
            let _guard = store::lock(&sidecar_path(path), false)?;
            self.load_review_comments()?;
            self.restore_original_review_ranges();
            let store = &mut self.review_comments;
            let mut hash = None;
            let mut original = Vec::new();
            for (index, thread) in store.data.threads.iter_mut().enumerate() {
                if let Some(location) = store.locations.get(&thread.id) {
                    let hash = hash.get_or_insert_with(|| content_hash(text.slice(..)));
                    if thread.anchor.range != location.range
                        || thread.anchor_content_hash.as_ref() != Some(hash)
                    {
                        let old_range =
                            std::mem::replace(&mut thread.anchor.range, location.range.clone());
                        let old_hash = thread.anchor_content_hash.replace(hash.clone());
                        original.push((index, old_range, old_hash));
                    }
                }
            }
            if store.dirty || !original.is_empty() {
                if let Err(error) = store.save_locked(&sidecar_path(path)) {
                    for (index, range, hash) in original {
                        store.data.threads[index].anchor.range = range;
                        store.data.threads[index].anchor_content_hash = hash;
                    }
                    return Err(error);
                }
            }
            store.anchors_moved = false;
        }
        Ok(())
    }

    /// Undoing a deletion can restore surrounding text as well as the word
    /// inside it. Recover its precise original coordinates from the snapshot.
    pub(super) fn restore_original_review_ranges(&mut self) {
        let store = &mut self.review_comments;
        if !store.locations.values().any(|location| !location.matches) {
            return;
        }
        let text = self.text.slice(..);
        let hash = content_hash(text);
        let mut changed = false;
        for thread in &store.data.threads {
            if let Some(location) = store.locations.get_mut(&thread.id) {
                if !location.matches
                    && thread.snapshot.content_hash == hash
                    && thread
                        .original_anchor
                        .selection_matches(text, &thread.original_anchor.range)
                {
                    location.range.clone_from(&thread.original_anchor.range);
                    location.matches = true;
                    changed = true;
                }
            }
        }
        if changed {
            store.generation = store.generation.wrapping_add(1);
            store.anchors_moved = true;
            store.rebuild_comments();
        }
    }

    pub(super) fn map_review_comments(&mut self, changes: &ChangeSet) {
        let store = &mut self.review_comments;
        if store.locations.is_empty() {
            return;
        }
        // Map known positions directly. Only recheck the selected text when
        // an edit touches it. Detached threads are searched on load, never
        // once per keystroke.
        let edits: Vec<_> = changes
            .changes_iter()
            .map(|(from, to, _)| from..to)
            .collect();
        let mut changed = false;
        for thread in &store.data.threads {
            let Some(location) = store.locations.get_mut(&thread.id) else {
                continue;
            };
            let old = &location.range;
            let touched = edits
                .iter()
                .any(|edit| edit.start < old.end && edit.end > old.start);
            // Include replacement text at an edited boundary, so undo can
            // restore the original selection even after a full replacement.
            let replaced_start = edits
                .iter()
                .any(|edit| edit.start <= old.start && old.start < edit.end);
            let replaced_end = edits
                .iter()
                .any(|edit| edit.start < old.end && old.end <= edit.end);
            let start = changes.map_pos(
                old.start,
                if replaced_start || !location.matches {
                    Assoc::Before
                } else {
                    Assoc::After
                },
            );
            let end = changes
                .map_pos(
                    old.end,
                    if replaced_end || !location.matches {
                        Assoc::After
                    } else {
                        Assoc::Before
                    },
                )
                .max(start);
            let range = start..end;
            let matches = if touched
                || (!location.matches
                    && edits
                        .iter()
                        .any(|edit| edit.start <= old.end && edit.end >= old.start))
            {
                thread
                    .original_anchor
                    .selection_matches(self.text.slice(..), &range)
            } else {
                location.matches
            };
            changed |= location.range != range || location.matches != matches;
            location.range = range;
            location.matches = matches;
        }
        // Even if the offsets stayed fixed, the edit can introduce an
        // identical block elsewhere. Record the new fingerprint on source save.
        store.anchors_moved = true;
        if changed {
            store.generation = store.generation.wrapping_add(1);
            store.rebuild_comments();
        }
    }
}

#[cfg(test)]
mod tests;
