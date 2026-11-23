//! Shared sidecar transactions for the editor and non-interactive review tools.

use std::{
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{bail, ensure, Context, Result};
use helix_core::RopeSlice;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{sidecar_path, CommentAnchor, ReviewComment};

const MAX_SIDECAR_BYTES: u64 = 8 * 1024 * 1024;

/// SHA-256 of the UTF-8 editor text, independent of rope chunk boundaries.
pub fn content_hash(text: RopeSlice<'_>) -> String {
    let mut hash = Sha256::new();
    for chunk in text.chunks() {
        hash.update(chunk.as_bytes());
    }
    hex(&hash.finalize())
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        result.push(DIGITS[(byte >> 4) as usize] as char);
        result.push(DIGITS[(byte & 15) as usize] as char);
    }
    result
}

pub fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn default_author() -> String {
    std::env::var("HELIX_REVIEW_AUTHOR")
        .or_else(|_| std::env::var("USER"))
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "user".into())
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_commit: Option<String>,
    pub content_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_content_hash: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSession {
    pub id: String,
    /// Earlier versions issued the branchless ID before adopting a v1 review.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    aliases: Vec<String>,
    pub target: String,
    /// An implicit editor session can be removed with its last note. Older v2
    /// sidecars lack provenance, so retain their sessions conservatively.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) editor_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr: Option<String>,
    pub snapshot: ReviewSnapshot,
    pub created_at: u64,
    pub updated_at: u64,
}

impl ReviewSession {
    pub(crate) fn recognizes(&self, id: &str) -> bool {
        self.id == id || self.aliases.iter().any(|alias| alias == id)
    }

    pub fn new(
        target: String,
        branch: Option<String>,
        pr: Option<String>,
        snapshot: ReviewSnapshot,
    ) -> Self {
        // A review survives new commits, but is isolated from other branches,
        // targets and PRs. The same identity is usable across file sidecars.
        let detached = branch
            .is_none()
            .then_some(snapshot.head_commit.as_deref())
            .flatten();
        let identity = if pr.is_some() {
            serde_json::to_vec(&(&target, &pr)).unwrap()
        } else {
            serde_json::to_vec(&(&target, &branch, detached)).unwrap()
        };
        let id = hex(&Sha256::digest(identity));
        let now = timestamp();
        Self {
            id,
            aliases: Vec::new(),
            target,
            editor_only: false,
            branch,
            pr,
            snapshot,
            created_at: now,
            updated_at: now,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReviewMessage {
    pub id: u64,
    pub author: String,
    pub created_at: u64,
    pub updated_at: u64,
    pub text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReviewThread {
    pub id: u64,
    pub review_id: String,
    /// Position in the current file, updated separately from the original.
    pub anchor: CommentAnchor,
    pub original_anchor: CommentAnchor,
    /// File version for which the editor persisted the mapped current-side range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) anchor_content_hash: Option<String>,
    /// Immutable snapshot against which the first message was written.
    pub snapshot: ReviewSnapshot,
    pub resolved: bool,
    pub messages: Vec<ReviewMessage>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReviewSidecar {
    pub version: u32,
    pub next_id: u64,
    pub active_review: Option<String>,
    pub reviews: Vec<ReviewSession>,
    pub threads: Vec<ReviewThread>,
}

impl Default for ReviewSidecar {
    fn default() -> Self {
        Self {
            version: 2,
            next_id: 1,
            active_review: None,
            reviews: Vec::new(),
            threads: Vec::new(),
        }
    }
}

impl ReviewSidecar {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        #[derive(Deserialize)]
        struct Version {
            version: u32,
        }
        let version = serde_json::from_slice::<Version>(bytes)
            .context("Invalid review sidecar")?
            .version;
        let sidecar = match version {
            1 => {
                #[derive(Deserialize)]
                struct Legacy {
                    comments: Vec<ReviewComment>,
                }
                let legacy: Legacy = serde_json::from_slice(bytes)?;
                let mut sidecar = Self::default();
                for comment in legacy.comments {
                    let target = comment.anchor.reference.as_deref().unwrap_or("HEAD");
                    let mut session =
                        ReviewSession::new(target.into(), None, None, ReviewSnapshot::default());
                    session.editor_only = true;
                    if !sidecar.reviews.iter().any(|review| review.id == session.id) {
                        sidecar.reviews.push(session.clone());
                    }
                    sidecar.next_id = sidecar
                        .next_id
                        .max(comment.id.checked_add(1).context("Review IDs exhausted")?);
                    sidecar.threads.push(ReviewThread {
                        id: comment.id,
                        review_id: session.id,
                        original_anchor: comment.anchor.clone(),
                        anchor_content_hash: None,
                        anchor: comment.anchor,
                        snapshot: ReviewSnapshot::default(),
                        resolved: false,
                        messages: vec![ReviewMessage {
                            id: comment.id,
                            author: "unknown".into(),
                            created_at: 0,
                            updated_at: 0,
                            text: comment.text,
                        }],
                    });
                }
                sidecar.active_review = sidecar
                    .reviews
                    .iter()
                    .find(|review| review.target == "HEAD")
                    .or_else(|| sidecar.reviews.first())
                    .map(|review| review.id.clone());
                sidecar
            }
            2 => serde_json::from_slice(bytes).context("Invalid review sidecar")?,
            _ => bail!("Unsupported review sidecar version {version}"),
        };
        sidecar.validate()?;
        Ok(sidecar)
    }

    fn validate(&self) -> Result<()> {
        let mut reviews = HashSet::new();
        ensure!(
            self.reviews
                .iter()
                .all(|review| !review.id.is_empty() && reviews.insert(&review.id)),
            "Invalid or duplicate reviews"
        );
        ensure!(
            self.active_review
                .as_ref()
                .is_none_or(|id| reviews.contains(id)),
            "Unknown active review"
        );
        let mut aliases = HashSet::new();
        for review in &self.reviews {
            ensure!(
                review
                    .aliases
                    .iter()
                    .all(|id| !id.is_empty() && !reviews.contains(id) && aliases.insert(id)),
                "Invalid or ambiguous review alias"
            );
        }
        let mut threads = HashSet::new();
        let mut messages = HashSet::new();
        for thread in &self.threads {
            ensure!(
                thread.id != 0 && threads.insert(thread.id) && reviews.contains(&thread.review_id),
                "Invalid or duplicate review threads"
            );
            ensure!(
                !thread.messages.is_empty()
                    && thread.anchor.range.start <= thread.anchor.range.end
                    && thread.original_anchor.range.start <= thread.original_anchor.range.end,
                "Invalid review thread anchor"
            );
            for message in &thread.messages {
                ensure!(
                    message.id != 0 && message.id < self.next_id && messages.insert(message.id),
                    "Invalid or duplicate review message IDs"
                );
            }
        }
        Ok(())
    }
}

/// Readers retain their last bytes; writers lock, compare, then atomically replace.
/// CLI transactions take the same lock before reading, so concurrent additions
/// allocate distinct IDs and preserve each other's threads.
#[derive(Clone, Default)]
pub struct ReviewStore {
    pub(crate) data: ReviewSidecar,
    pub(crate) comments: Vec<ReviewComment>,
    pub(super) locations: HashMap<u64, super::TrackedAnchor>,
    pub(super) anchors_moved: bool,
    /// Last snapshot adopted by this editor. Sidecar reloads can advance the
    /// stored session while the open view still has its previous baseline.
    pub(super) editor_snapshot: Option<(String, ReviewSnapshot)>,
    pub(crate) generation: u64,
    pub(crate) path: Option<PathBuf>,
    saved: Option<Vec<u8>>,
    stamp: Option<(SystemTime, u64)>,
    pub(crate) dirty: bool,
    pub(crate) error: Option<String>,
}

pub fn read_sidecar(path: &Path) -> Result<Option<Vec<u8>>> {
    match File::open(path) {
        Ok(file) => {
            let mut bytes = Vec::new();
            file.take(MAX_SIDECAR_BYTES + 1).read_to_end(&mut bytes)?;
            ensure!(
                bytes.len() as u64 <= MAX_SIDECAR_BYTES,
                "Review sidecar is too large"
            );
            Ok(Some(bytes))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn lock(path: &Path, wait: bool) -> Result<File> {
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(PathBuf::from(name))?;
    if wait {
        file.lock().context("Cannot lock review sidecar")?;
    } else {
        file.try_lock()
            .context("Another review writer is saving this sidecar; retry the operation")?;
    }
    Ok(file)
}

fn file_stamp(path: &Path) -> Result<Option<(SystemTime, u64)>> {
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(Some((metadata.modified()?, metadata.len()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

impl ReviewStore {
    pub fn data(&self) -> &ReviewSidecar {
        &self.data
    }

    pub fn load(&mut self, source: &Path) -> Result<bool> {
        self.load_inner(source, false)
    }

    fn load_inner(&mut self, source: &Path, discard: bool) -> Result<bool> {
        let path = sidecar_path(source);
        let result = (|| {
            let stamp = file_stamp(&path)?;
            let bytes =
                read_sidecar(&path).with_context(|| format!("Cannot read {}", path.display()))?;
            if self.path.as_ref() == Some(&path) {
                if !discard && bytes == self.saved {
                    self.stamp = stamp;
                    return Ok(false);
                }
                ensure!(discard || !self.dirty, "Review sidecar changed outside Helix; finish or discard the pending comment first");
            }
            let data = bytes
                .as_deref()
                .map(ReviewSidecar::from_bytes)
                .transpose()?
                .unwrap_or_default();
            // A concurrent reply or state change doesn't invalidate the editor's
            // change tracking, even if the buffer has since gained duplicate text.
            if self.path.as_ref() == Some(&path) && !self.locations.is_empty() {
                let previous: HashMap<_, _> = self.data.threads.iter().map(|t| (t.id, t)).collect();
                let mut locations = HashMap::new();
                for thread in &data.threads {
                    if previous.get(&thread.id).is_some_and(|old| {
                        old.original_anchor == thread.original_anchor
                            && old.snapshot == thread.snapshot
                            && old.anchor == thread.anchor
                            && old.anchor_content_hash == thread.anchor_content_hash
                    }) {
                        if let Some(location) = self.locations.remove(&thread.id) {
                            locations.insert(thread.id, location);
                        }
                    }
                }
                self.locations = locations;
            } else {
                self.locations.clear();
            }
            self.data = data;
            self.path = Some(path);
            self.saved = bytes;
            self.stamp = stamp;
            self.dirty = false;
            self.generation = self.generation.wrapping_add(1);
            self.rebuild_comments();
            Ok(true)
        })();
        self.error = result.as_ref().err().map(|error| format!("{error:#}"));
        result
    }

    pub fn save(&mut self, source: &Path) -> Result<()> {
        let path = sidecar_path(source);
        let _guard = lock(&path, false)?;
        self.save_locked(&path)
    }

    pub(super) fn save_locked(&mut self, path: &Path) -> Result<()> {
        if let Some(error) = &self.error {
            bail!("{error}");
        }
        ensure!(
            self.path.as_deref() == Some(path),
            "Source path changed while editing a comment"
        );
        ensure!(
            read_sidecar(path)? == self.saved,
            "Review sidecar changed outside Helix; refusing to overwrite its comments"
        );
        self.data.validate()?;
        if self.data.reviews.is_empty() && self.data.threads.is_empty() {
            if self.saved.is_some() {
                std::fs::remove_file(path)?;
            }
            self.saved = None;
        } else {
            let mut bytes = serde_json::to_vec_pretty(&self.data)?;
            bytes.push(b'\n');
            ensure!(
                bytes.len() as u64 <= MAX_SIDECAR_BYTES,
                "Review sidecar is too large"
            );
            let mut file = tempfile::NamedTempFile::new_in(
                path.parent().context("Missing sidecar directory")?,
            )?;
            file.write_all(&bytes)?;
            file.flush()?;
            file.persist(path).map_err(|error| error.error)?;
            self.saved = Some(bytes);
        }
        self.dirty = false;
        // The atomic replacement has committed. A failed metadata lookup only
        // invalidates the polling cache and should not roll back in-memory data.
        self.stamp = file_stamp(path).unwrap_or(None);
        Ok(())
    }

    pub fn externally_changed(&self) -> Result<bool> {
        self.path
            .as_deref()
            .map(|path| file_stamp(path).map(|stamp| stamp != self.stamp))
            .transpose()
            .map(|changed| changed.unwrap_or(false))
    }

    pub fn transaction<T>(source: &Path, edit: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let path = sidecar_path(source);
        let _guard = lock(&path, true)?;
        let mut store = Self::default();
        store.load(source)?;
        let result = edit(&mut store)?;
        if store.dirty {
            store.save_locked(&path)?;
        }
        Ok(result)
    }

    pub fn active(&self) -> Option<&ReviewSession> {
        self.data
            .active_review
            .as_ref()
            .and_then(|id| self.session(id))
    }

    pub fn discard(&mut self, source: &Path) -> Result<()> {
        self.load_inner(source, true)?;
        Ok(())
    }

    pub fn session(&self, id: &str) -> Option<&ReviewSession> {
        self.data
            .reviews
            .iter()
            .find(|review| review.recognizes(id))
    }

    pub fn select(&mut self, mut session: ReviewSession) -> String {
        // Adopt a legacy session once its real branch is known. Preserve thread
        // IDs, and use the canonical session ID on subsequent starts.
        // A metadata-less session requested while Git is initializing can
        // have the same ID as a historical alias. Keep its existing owner.
        if let Some(existing) = self.session(&session.id).filter(|r| r.id != session.id) {
            let id = existing.id.clone();
            if self.data.active_review.as_ref() != Some(&id) {
                self.data.active_review = Some(id.clone());
                self.changed();
            }
            return id;
        }
        let legacy = self.data.reviews.iter().position(|review| {
            if review.id == session.id || review.target != session.target || review.pr != session.pr
            {
                return false;
            }
            if let Some(branch) = &review.branch {
                return session.branch.as_ref() == Some(branch);
            }
            review.snapshot.head_commit.is_none()
                || (session.branch.is_none()
                    && review.snapshot.head_commit == session.snapshot.head_commit)
        });
        if let Some(index) = legacy {
            // Old v2 writers could already have created both a legacy and a
            // canonical session for this branch. Reunite their threads.
            let legacy = self.data.reviews.remove(index);
            session.created_at = session.created_at.min(legacy.created_at);
            session.editor_only &= legacy.editor_only;
            session.aliases.extend(legacy.aliases);
            session.aliases.push(legacy.id.clone());
            for thread in &mut self.data.threads {
                if thread.review_id == legacy.id {
                    thread.review_id.clone_from(&session.id);
                }
            }
            self.changed();
        }
        if let Some(existing) = self
            .data
            .reviews
            .iter_mut()
            .find(|review| review.id == session.id)
        {
            for alias in &existing.aliases {
                if !session.aliases.contains(alias) {
                    session.aliases.push(alias.clone());
                }
            }
            session.editor_only &= existing.editor_only;
            session.created_at = session.created_at.min(existing.created_at);
            if existing.snapshot != session.snapshot
                || existing.branch != session.branch
                || existing.editor_only != session.editor_only
                || existing.created_at != session.created_at
                || existing.aliases != session.aliases
            {
                *existing = session.clone();
                self.changed();
            }
        } else {
            self.data.reviews.push(session.clone());
            self.changed();
        }
        if self.data.active_review.as_deref() != Some(&session.id) {
            self.data.active_review = Some(session.id.clone());
            self.changed();
        }
        session.id
    }

    pub fn activate(&mut self, id: &str) -> Result<()> {
        let id = self
            .session(id)
            .with_context(|| format!("Unknown review {id}"))?
            .id
            .clone();
        if self.data.active_review.as_ref() != Some(&id) {
            self.data.active_review = Some(id);
            self.changed();
        }
        Ok(())
    }

    pub fn thread(&self, id: u64) -> Option<&ReviewThread> {
        self.data.threads.iter().find(|thread| thread.id == id)
    }

    pub fn message_thread(&self, id: u64) -> Option<&ReviewThread> {
        self.data
            .threads
            .iter()
            .find(|thread| thread.messages.iter().any(|message| message.id == id))
    }

    fn allocate_id(&mut self) -> Result<u64> {
        let id = self.data.next_id;
        self.data.next_id = id.checked_add(1).context("Review IDs exhausted")?;
        Ok(id)
    }

    pub fn add(
        &mut self,
        review_id: &str,
        anchor: CommentAnchor,
        author: String,
        text: String,
    ) -> Result<u64> {
        let session = self
            .session(review_id)
            .context("Review session is missing")?;
        let review_id = session.id.clone();
        let snapshot = session.snapshot.clone();
        let id = self.allocate_id()?;
        let now = timestamp();
        self.data.threads.push(ReviewThread {
            id,
            review_id,
            original_anchor: anchor.clone(),
            anchor_content_hash: None,
            anchor,
            snapshot,
            resolved: false,
            messages: vec![ReviewMessage {
                id,
                author,
                created_at: now,
                updated_at: now,
                text,
            }],
        });
        self.changed();
        self.rebuild_comments();
        Ok(id)
    }

    pub fn reply(&mut self, thread_id: u64, author: String, text: String) -> Result<u64> {
        ensure!(
            self.thread(thread_id).is_some(),
            "Unknown review thread {thread_id}"
        );
        let id = self.allocate_id()?;
        let now = timestamp();
        let thread = self
            .data
            .threads
            .iter_mut()
            .find(|thread| thread.id == thread_id)
            .unwrap();
        thread.messages.push(ReviewMessage {
            id,
            author,
            created_at: now,
            updated_at: now,
            text,
        });
        thread.resolved = false;
        self.changed();
        self.rebuild_comments();
        Ok(id)
    }

    pub fn set_text(&mut self, id: u64, text: String) -> bool {
        let Some(message) = self
            .data
            .threads
            .iter_mut()
            .flat_map(|thread| &mut thread.messages)
            .find(|message| message.id == id)
        else {
            return false;
        };
        if message.text != text {
            message.text.clone_from(&text);
            message.updated_at = timestamp();
            if let Some(comment) = self.comments.iter_mut().find(|comment| comment.id == id) {
                comment.text = text;
            }
            self.changed();
        }
        true
    }

    pub fn resolve(&mut self, id: u64, resolved: bool) -> Result<()> {
        let thread = self
            .data
            .threads
            .iter_mut()
            .find(|thread| thread.id == id)
            .context("Unknown review thread")?;
        if thread.resolved != resolved {
            thread.resolved = resolved;
            self.changed();
        }
        Ok(())
    }

    pub fn remove(&mut self, id: u64) -> Result<()> {
        ensure!(
            self.message_thread(id).is_some(),
            "Review comment no longer exists"
        );
        for thread in &mut self.data.threads {
            thread.messages.retain(|message| message.id != id);
        }
        self.data
            .threads
            .retain(|thread| !thread.messages.is_empty());
        if self.data.threads.is_empty() {
            self.data.reviews.retain(|review| !review.editor_only);
            if self.active().is_none() {
                self.data.active_review = self.data.reviews.first().map(|review| review.id.clone());
            }
        }
        self.locations
            .retain(|id, _| self.data.threads.iter().any(|thread| thread.id == *id));
        self.changed();
        self.rebuild_comments();
        Ok(())
    }

    pub(crate) fn changed(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.dirty = true;
    }

    pub(crate) fn rebuild_comments(&mut self) {
        self.comments = self
            .data
            .threads
            .iter()
            .flat_map(|thread| {
                let mut anchor = thread.anchor.clone();
                if let Some(location) = self.locations.get(&thread.id) {
                    anchor.range.clone_from(&location.range);
                }
                thread.messages.iter().map(move |message| ReviewComment {
                    id: message.id,
                    anchor: anchor.clone(),
                    text: message.text.clone(),
                })
            })
            .collect();
    }
}
