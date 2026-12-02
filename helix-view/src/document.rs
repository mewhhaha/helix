use anyhow::{anyhow, bail, Error};
use arc_swap::access::DynAccess;
use arc_swap::ArcSwap;
use futures_util::future::BoxFuture;
use futures_util::FutureExt;
use helix_core::auto_pairs::AutoPairs;
use helix_core::chars::char_is_word;
use helix_core::command_line::Token;
use helix_core::diagnostic::DiagnosticProvider;
use helix_core::doc_formatter::{FormatterCache, TextFormat};
use helix_core::encoding::Encoding;
use helix_core::snippets::{ActiveSnippet, SnippetRenderCtx};
use helix_core::syntax::config::LanguageServerFeature;
use helix_core::text_annotations::{InlineAnnotation, Overlay, TextAnnotations};
use helix_event::{TaskController, TaskHandle};
use helix_lsp::util::lsp_pos_to_pos;
use helix_stdx::faccess::{copy_metadata, readonly};
use helix_vcs::{DiffHandle, DiffProviderRegistry};
use once_cell::sync::OnceCell;
use thiserror;

use ::parking_lot::Mutex;
use serde::de::{self, Deserialize, Deserializer};
use serde::Serialize;
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Weak};
use std::time::SystemTime;

use helix_core::{
    editor_config::EditorConfig,
    encoding,
    history::{History, State, UndoKind},
    indent::{auto_detect_indent_style, IndentStyle},
    line_ending::auto_detect_line_ending,
    syntax::{self, config::LanguageConfiguration},
    Assoc, ChangeSet, Diagnostic, LineEnding, Range, Rope, RopeBuilder, Selection, Syntax,
    Transaction,
};

use crate::{
    editor::Config,
    events::{DocumentDidChange, SelectionDidChange},
    expansion,
    graphics::Color,
    handlers::word_index::Coordinator as WordIndexCoordinator,
    view::ViewPosition,
    DocumentId, Editor, Theme, View, ViewId,
};

const MAX_DIAGNOSTIC_MESSAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_DIAGNOSTIC_MESSAGES: usize = 128;

#[derive(Default)]
struct DiagnosticMessageDimensionsCache {
    entries: HashMap<Box<str>, DiagnosticMessageDimensions>,
    bytes: usize,
    clock: u64,
}

struct DiagnosticMessageDimensions {
    layouts: Vec<DiagnosticMessageLayout>,
    used: u64,
}

struct DiagnosticMessageLayout {
    soft_wrap: bool,
    tab_width: u16,
    max_wrap: u16,
    max_indent_retain: u16,
    wrap_indicator: Box<str>,
    width: u16,
    soft_wrap_at_text_width: bool,
    dimensions: (usize, u16),
}

impl DiagnosticMessageLayout {
    fn matches(&self, format: &TextFormat) -> bool {
        self.soft_wrap == format.soft_wrap
            && self.tab_width == format.tab_width
            && self.max_wrap == format.max_wrap
            && self.max_indent_retain == format.max_indent_retain
            && self.wrap_indicator == format.wrap_indicator
            && self.width == format.viewport_width
            && self.soft_wrap_at_text_width == format.soft_wrap_at_text_width
    }
}

impl DiagnosticMessageDimensionsCache {
    fn get(&mut self, message: &str, format: &TextFormat) -> (usize, u16) {
        self.clock = self.clock.wrapping_add(1);
        let used = self.clock;
        if let Some(entry) = self.entries.get_mut(message) {
            entry.used = used;
            if let Some(layout) = entry.layouts.iter().find(|layout| layout.matches(format)) {
                return layout.dimensions;
            }
        }
        let dimensions = helix_core::softwrapped_dimensions(message.into(), format);
        if message.len() > MAX_DIAGNOSTIC_MESSAGE_BYTES {
            return dimensions;
        }
        if !self.entries.contains_key(message) {
            while self.entries.len() >= MAX_DIAGNOSTIC_MESSAGES
                || self.bytes + message.len() > MAX_DIAGNOSTIC_MESSAGE_BYTES
            {
                let oldest = self
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.used)
                    .map(|(message, _)| message.clone())
                    .unwrap();
                self.bytes -= oldest.len();
                self.entries.remove(&oldest);
            }
            self.bytes += message.len();
            self.entries.insert(
                message.into(),
                DiagnosticMessageDimensions {
                    layouts: Vec::new(),
                    used,
                },
            );
        }
        let entry = self.entries.get_mut(message).unwrap();
        if entry.layouts.len() >= 4 {
            entry.layouts.remove(0);
        }
        entry.layouts.push(DiagnosticMessageLayout {
            soft_wrap: format.soft_wrap,
            tab_width: format.tab_width,
            max_wrap: format.max_wrap,
            max_indent_retain: format.max_indent_retain,
            wrap_indicator: format.wrap_indicator.clone(),
            width: format.viewport_width,
            soft_wrap_at_text_width: format.soft_wrap_at_text_width,
            dimensions,
        });
        dimensions
    }
}

/// 8kB of buffer space for encoding and decoding `Rope`s.
const BUF_SIZE: usize = 8192;

const DEFAULT_INDENT: IndentStyle = IndentStyle::Tabs;
const DEFAULT_TAB_WIDTH: usize = 4;

pub const DEFAULT_LANGUAGE_NAME: &str = "text";

pub const SCRATCH_BUFFER_NAME: &str = "[scratch]";

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum Mode {
    Normal = 0,
    Select = 1,
    Insert = 2,
}

impl Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Mode::Normal => f.write_str("normal"),
            Mode::Select => f.write_str("select"),
            Mode::Insert => f.write_str("insert"),
        }
    }
}

impl FromStr for Mode {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "normal" => Ok(Mode::Normal),
            "select" => Ok(Mode::Select),
            "insert" => Ok(Mode::Insert),
            _ => bail!("Invalid mode '{}'", s),
        }
    }
}

// toml deserializer doesn't seem to recognize string as enum
impl<'de> Deserialize<'de> for Mode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(de::Error::custom)
    }
}

impl Serialize for Mode {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.collect_str(self)
    }
}
/// A snapshot of the text of a document that we want to write out to disk
#[derive(Debug, Clone)]
pub struct DocumentSavedEvent {
    pub revision: usize,
    pub save_time: SystemTime,
    pub doc_id: DocumentId,
    pub path: PathBuf,
    pub text: Rope,
}

pub type DocumentSavedEventResult = Result<DocumentSavedEvent, anyhow::Error>;
pub type DocumentSavedEventFuture = BoxFuture<'static, DocumentSavedEventResult>;

#[derive(Debug)]
pub struct SavePoint {
    /// The view this savepoint is associated with
    pub view: ViewId,
    revert: Mutex<Transaction>,
}

#[derive(Debug, thiserror::Error)]
pub enum DocumentOpenError {
    #[error("path must be a regular file, symlink, or directory")]
    IrregularFile,
    #[error(transparent)]
    IoError(#[from] io::Error),
}

/// Diagnostic counts refreshed with their document's diagnostic ranges.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiagnosticCounts {
    pub hints: usize,
    pub info: usize,
    pub warnings: usize,
    pub errors: usize,
}

impl DiagnosticCounts {
    pub fn as_tuple(self) -> (usize, usize, usize, usize) {
        (self.hints, self.info, self.warnings, self.errors)
    }
}

#[derive(Debug, Clone, Copy)]
pub enum DiagnosticHighlightKind {
    Default,
    Unnecessary,
    Deprecated,
    Info,
    Hint,
    Warning,
    Error,
}

pub struct DiagnosticSnapshot {
    pub counts: DiagnosticCounts,
    ranges: [Arc<Vec<std::ops::Range<usize>>>; 7],
}

#[cfg(test)]
mod diagnostic_snapshot_tests {
    use helix_core::diagnostic::{DiagnosticTag, Severity};

    use super::*;

    fn document() -> Document {
        Document::from(
            Rope::from_str("abcdefghij\nabcdefghij\n"),
            None,
            Arc::new(ArcSwap::from_pointee(Config::default())),
            Arc::new(ArcSwap::from_pointee(syntax::Loader::default())),
        )
    }

    fn provider(identifier: &str) -> DiagnosticProvider {
        DiagnosticProvider::Lsp {
            server_id: LanguageServerId::default(),
            identifier: Some(identifier.into()),
        }
    }

    fn diagnostic(start: usize, end: usize, severity: Option<Severity>) -> Diagnostic {
        Diagnostic {
            range: helix_core::diagnostic::Range { start, end },
            ends_at_word: false,
            starts_at_word: false,
            zero_width: start == end,
            line: 0,
            message: String::new(),
            severity,
            code: None,
            provider: provider("push"),
            tags: Vec::new(),
            source: None,
            data: None,
        }
    }

    #[test]
    fn snapshots_merge_ranges_preserve_tag_rules_and_count_missing_severity() {
        let mut doc = document();
        let mut tagged_hint = diagnostic(4, 8, Some(Severity::Hint));
        tagged_hint.tags = vec![DiagnosticTag::Unnecessary];
        let mut tagged_error = diagnostic(7, 12, Some(Severity::Error));
        tagged_error.tags = vec![DiagnosticTag::Unnecessary, DiagnosticTag::Deprecated];
        doc.replace_diagnostics(
            [
                tagged_error,
                diagnostic(2, 6, Some(Severity::Warning)),
                tagged_hint,
                diagnostic(0, 3, Some(Severity::Warning)),
                diagnostic(13, 15, None),
                diagnostic(16, 18, Some(Severity::Info)),
            ],
            &[],
            None,
        );
        let snapshot = doc.diagnostic_snapshot();
        assert_eq!(snapshot.counts.as_tuple(), (2, 1, 2, 1));
        assert_eq!(
            snapshot.ranges(DiagnosticHighlightKind::Warning).as_slice(),
            std::slice::from_ref(&(0..6))
        );
        assert!(snapshot.ranges(DiagnosticHighlightKind::Hint).is_empty());
        assert_eq!(
            snapshot.ranges(DiagnosticHighlightKind::Default).as_slice(),
            std::slice::from_ref(&(13..15))
        );
        assert_eq!(
            snapshot
                .ranges(DiagnosticHighlightKind::Unnecessary)
                .as_slice(),
            std::slice::from_ref(&(4..12))
        );
        assert_eq!(
            snapshot
                .ranges(DiagnosticHighlightKind::Deprecated)
                .as_slice(),
            std::slice::from_ref(&(7..12))
        );
        assert_eq!(
            snapshot.ranges(DiagnosticHighlightKind::Error).as_slice(),
            std::slice::from_ref(&(7..12))
        );
        let ranges = snapshot.ranges(DiagnosticHighlightKind::Warning).clone();
        assert!(Arc::ptr_eq(
            &ranges,
            doc.diagnostic_snapshot()
                .ranges(DiagnosticHighlightKind::Warning)
        ));
        let generation = doc.diagnostics_generation();
        doc.replace_diagnostics([], &[], None);
        assert_ne!(generation, doc.diagnostics_generation());
        assert_eq!(ranges.as_slice(), std::slice::from_ref(&(0..6)));
        assert!(doc
            .diagnostic_snapshot()
            .ranges(DiagnosticHighlightKind::Warning)
            .is_empty());
        assert_eq!(
            doc.diagnostic_snapshot().counts,
            DiagnosticCounts::default()
        );
    }

    #[tokio::test]
    async fn edits_after_diagnostics_reuse_the_snapshot_but_boundary_edits_remap() {
        let mut doc = document();
        let view = ViewId::default();
        doc.ensure_view_init(view);
        doc.replace_diagnostics(
            [
                diagnostic(2, 4, Some(Severity::Warning)),
                diagnostic(4, 4, Some(Severity::Error)),
            ],
            &[],
            None,
        );
        let generation = doc.diagnostics_generation();
        let ranges = doc
            .diagnostic_snapshot()
            .ranges(DiagnosticHighlightKind::Warning)
            .clone();
        let transaction = Transaction::change(doc.text(), [(5, 5, Some("\n".into()))].into_iter());
        assert!(doc.apply(&transaction, view));
        assert_eq!(doc.diagnostics_generation(), generation);
        assert!(Arc::ptr_eq(
            &ranges,
            doc.diagnostic_snapshot()
                .ranges(DiagnosticHighlightKind::Warning)
        ));
        assert_eq!(doc.diagnostics()[1].line, 0);

        let transaction = Transaction::change(doc.text(), [(4, 4, Some("\n".into()))].into_iter());
        assert!(doc.apply(&transaction, view));
        assert_ne!(doc.diagnostics_generation(), generation);
        assert_eq!(doc.diagnostics()[1].range.start, 5);
        assert_eq!(doc.diagnostics()[1].line, 1);
        let transaction = Transaction::change(doc.text(), [(0, 0, Some("\n".into()))].into_iter());
        assert!(doc.apply(&transaction, view));
        assert_eq!(doc.diagnostics()[0].range.start, 3);
        assert_eq!(doc.diagnostics()[0].line, 1);
    }

    #[tokio::test]
    async fn inlay_requests_reuse_coverage_and_cancel_on_edits_and_view_removal() {
        let mut doc = document();
        let first_view = ViewId::default();
        let mut views = slotmap::SlotMap::<ViewId, ()>::with_key();
        let second_view = views.insert(());
        doc.ensure_view_init(first_view);
        doc.ensure_view_init(second_view);
        let id = DocumentInlayHintsId {
            first_line: 0,
            last_line: 3,
            version: doc.version(),
            server_id: LanguageServerId::default(),
            length_limit: None,
        };
        let visible = DocumentInlayHintsId {
            first_line: 1,
            last_line: 2,
            ..id
        };
        let first = doc.request_inlay_hints(first_view, id, visible).unwrap();
        assert!(doc.request_inlay_hints(first_view, id, visible).is_none());
        let second = doc.request_inlay_hints(second_view, id, visible).unwrap();
        doc.set_inlay_hints(first_view, DocumentInlayHints::empty_with_id(id));
        assert!(doc.request_inlay_hints(first_view, id, visible).is_none());
        let distant = DocumentInlayHintsId {
            first_line: 5,
            last_line: 8,
            ..id
        };
        let pending = doc
            .request_inlay_hints(first_view, distant, distant)
            .unwrap();
        assert!(doc.request_inlay_hints(first_view, id, visible).is_none());
        assert!(
            pending.is_canceled(),
            "returning to cached coverage cancels an obsolete viewport request"
        );
        let transaction = Transaction::change(doc.text(), [(0, 0, Some("x".into()))].into_iter());
        assert!(doc.apply(&transaction, first_view));
        assert!(first.is_canceled());
        assert!(second.is_canceled());
        let new_id = DocumentInlayHintsId {
            version: doc.version(),
            ..id
        };
        let pending = doc.request_inlay_hints(first_view, new_id, new_id).unwrap();
        doc.remove_view(first_view);
        assert!(pending.is_canceled());
        let pending = doc
            .request_inlay_hints(second_view, new_id, new_id)
            .unwrap();
        doc.reset_all_inlay_hints();
        assert!(pending.is_canceled());
    }

    #[tokio::test]
    async fn link_and_reference_snapshots_survive_remapping_without_mutation() {
        let mut doc = document();
        let view = ViewId::default();
        doc.ensure_view_init(view);
        let link = |start, end| DocumentLink {
            start,
            end,
            link: lsp::DocumentLink {
                range: lsp::Range::default(),
                target: None,
                tooltip: None,
                data: None,
            },
            language_server_id: LanguageServerId::default(),
        };
        doc.set_document_links(vec![link(6, 8), link(1, 4), link(3, 6), link(9, 9)]);
        doc.set_document_highlights(view, vec![6..8, 1..4, 2..3]);
        let links = doc.document_link_ranges().clone();
        let references = doc.document_highlight_ranges(view).unwrap().clone();
        assert_eq!(links.as_slice(), std::slice::from_ref(&(1..8)));
        let transaction = Transaction::change(doc.text(), [(0, 0, Some("x".into()))].into_iter());
        // The link hook lives in helix-term; exercise the same public mapping here.
        doc.map_document_links(transaction.changes());
        assert!(doc.apply(&transaction, view));
        assert_eq!(links.as_slice(), std::slice::from_ref(&(1..8)));
        assert_eq!(
            doc.document_link_ranges().as_slice(),
            std::slice::from_ref(&(2..9))
        );
        assert_eq!(references.as_slice(), &[1..4, 6..8]);
        assert_eq!(doc.document_highlights(view), Some([2..5, 7..9].as_slice()));
        doc.set_document_links(Vec::new());
        assert!(doc.document_link_ranges().is_empty());
    }

    #[test]
    fn partial_provider_updates_and_cleanup_refresh_the_snapshot() {
        let mut doc = document();
        let mut preserved = diagnostic(0, 2, Some(Severity::Warning));
        preserved.source = Some("unchanged".into());
        let mut other = diagnostic(4, 6, Some(Severity::Error));
        other.provider = provider("pull");
        doc.replace_diagnostics([preserved, other], &[], None);
        let generation = doc.diagnostics_generation();
        doc.replace_diagnostics(
            [diagnostic(8, 10, Some(Severity::Hint))],
            &["unchanged".into()],
            Some(&provider("push")),
        );
        assert_ne!(doc.diagnostics_generation(), generation);
        assert_eq!(doc.diagnostic_snapshot().counts.as_tuple(), (1, 0, 1, 1));
        doc.replace_diagnostics([], &[], Some(&provider("pull")));
        assert_eq!(doc.diagnostic_snapshot().counts.as_tuple(), (1, 0, 1, 0));
        doc.clear_diagnostics_for_language_server(LanguageServerId::default());
        assert_eq!(
            doc.diagnostic_snapshot().counts,
            DiagnosticCounts::default()
        );
        assert!(doc.diagnostics().is_empty());
    }

    #[tokio::test]
    async fn remapping_diagnostics_refreshes_ranges_and_removes_deleted_entries() {
        let mut doc = document();
        let view = View::new(doc.id(), Config::default().gutters);
        doc.set_selection(view.id, Selection::single(0, 0));
        doc.replace_diagnostics(
            [
                diagnostic(2, 4, Some(Severity::Error)),
                diagnostic(12, 14, Some(Severity::Warning)),
            ],
            &[],
            None,
        );
        let previous = doc
            .diagnostic_snapshot()
            .ranges(DiagnosticHighlightKind::Warning)
            .clone();
        let generation = doc.diagnostics_generation();
        let transaction = Transaction::change(doc.text(), [(0, 6, None)].into_iter());
        assert!(doc.apply(&transaction, view.id));
        assert_ne!(doc.diagnostics_generation(), generation);
        assert_eq!(doc.diagnostic_snapshot().counts.as_tuple(), (0, 0, 1, 0));
        assert_eq!(previous.as_slice(), std::slice::from_ref(&(12..14)));
        assert_eq!(
            doc.diagnostic_snapshot()
                .ranges(DiagnosticHighlightKind::Warning)
                .as_slice(),
            std::slice::from_ref(&(6..8))
        );
    }
}

impl Default for DiagnosticSnapshot {
    fn default() -> Self {
        let empty = Arc::new(Vec::new());
        Self {
            counts: DiagnosticCounts::default(),
            ranges: std::array::from_fn(|_| empty.clone()),
        }
    }
}

impl DiagnosticSnapshot {
    pub fn ranges(&self, kind: DiagnosticHighlightKind) -> &Arc<Vec<std::ops::Range<usize>>> {
        &self.ranges[kind as usize]
    }
}

/// File contents and metadata prepared off the UI thread for a picker preview.
/// Unlike `Document`, this excludes editor-owned configuration and view state.
pub struct LoadedDocument {
    text: Rope,
    path: Option<PathBuf>,
    encoding: &'static Encoding,
    has_bom: bool,
    indent_style: IndentStyle,
    editor_config: EditorConfig,
    line_ending: LineEnding,
    syntax: Option<Syntax>,
    language: Option<Arc<LanguageConfiguration>>,
    last_saved_time: SystemTime,
    saved_file_times: HashMap<PathBuf, Arc<Mutex<SystemTime>>>,
    readonly: bool,
}

pub struct Document {
    pub(crate) id: DocumentId,
    /// Assigned alongside the editor's document ID.
    pub(crate) word_index: Option<WordIndexCoordinator>,
    text: Rope,
    formatter_cache: Arc<FormatterCache>,
    grapheme_position_cache: helix_core::GraphemePositionCache,
    selections: HashMap<ViewId, Selection>,
    view_data: HashMap<ViewId, ViewData>,
    pub active_snippet: Option<ActiveSnippet>,

    /// Inlay hints annotations for the document, by view.
    ///
    /// To know if they're up-to-date, check the `id` field in `DocumentInlayHints`.
    pub(crate) inlay_hints: HashMap<ViewId, DocumentInlayHints>,
    /// Jump label overlays for each view.
    pub(crate) jump_labels: HashMap<ViewId, Vec<Overlay>>,
    /// LSP document highlights for each view, stored as char ranges.
    pub(crate) document_highlights: HashMap<ViewId, DocumentHighlights>,
    /// LSP code action hints for each view.
    pub(crate) code_action_hints: HashSet<ViewId>,
    /// Pending requests, canceled on edits, annotation resets and view removal.
    inlay_hint_requests: HashMap<ViewId, InlayHintRequest>,

    path: Option<PathBuf>,
    relative_path: OnceCell<Option<PathBuf>>,
    /// Lazily-computed workspace root for this document (the ancestor that contains a `.git` /
    /// `.svn` / `.jj` / `.helix`). Avoids per-call `find_workspace_in` ancestor walks for hot
    /// consumers like the statusline trust indicator, LSP launch, and DAP launch. Taken in
    /// `set_path` so save-as recomputes.
    workspace_root: OnceCell<PathBuf>,
    encoding: &'static encoding::Encoding,
    has_bom: bool,

    pub restore_cursor: bool,

    /// Current indent style.
    pub indent_style: IndentStyle,
    editor_config: EditorConfig,

    /// The document's default line ending.
    pub line_ending: LineEnding,

    pub syntax: Option<Syntax>,
    /// Corresponding language scope name. Usually `source.<lang>`.
    pub language: Option<Arc<LanguageConfiguration>>,

    /// Pending changes since last history commit.
    changes: ChangeSet,
    /// State at last commit. Used for calculating reverts.
    old_state: Option<State>,
    /// Undo tree.
    // It can be used as a cell where we will take it out to get some parts of the history and put
    // it back as it separated from the edits. We could split out the parts manually but that will
    // be more troublesome.
    pub history: Cell<History>,
    pub config: Arc<dyn DynAccess<Config>>,

    savepoints: Vec<Weak<SavePoint>>,

    // Last time we wrote to the file. This will carry the time the file was last opened if there
    // were no saves.
    last_saved_time: SystemTime,

    /// Expected modification times shared by saves queued for each destination.
    /// Reloading replaces an entry so earlier saves retain their original baseline.
    saved_file_times: HashMap<PathBuf, Arc<Mutex<SystemTime>>>,

    last_saved_revision: usize,
    version: i32, // should be usize?
    selection_generation: u64,
    pub(crate) modified_since_accessed: bool,

    pub(crate) diagnostics: Vec<Diagnostic>,
    diagnostic_snapshot: OnceCell<DiagnosticSnapshot>,
    diagnostic_counts: DiagnosticCounts,
    diagnostic_max_end: usize,
    diagnostic_message_dimensions: Mutex<DiagnosticMessageDimensionsCache>,
    diagnostics_generation: u64,
    diagnostics_layout_generation: u64,
    pub(crate) language_servers: HashMap<LanguageServerName, Arc<Client>>,

    diff_handle: Option<DiffHandle>,
    version_control_head: Option<Arc<ArcSwap<Box<str>>>>,
    pub(crate) vcs_controller: TaskController,

    // when document was used for most-recent-used buffer picker
    pub focused_at: std::time::Instant,

    pub readonly: bool,

    pub previous_diagnostic_ids: HashMap<LanguageServerId, String>,

    /// Annotations for LSP document color swatches
    pub color_swatches: Option<DocumentColorSwatches>,
    /// Cached LSP document links for navigation (e.g. goto_file).
    document_links: Vec<DocumentLink>,
    document_link_ranges: Arc<Vec<std::ops::Range<usize>>>,
    // NOTE: ideally this would live on the handler for color swatches. This is blocked on a
    // large refactor that would make `&mut Editor` available on the `DocumentDidChange` event.
    pub color_swatch_controller: TaskController,
    /// Per-view task controllers for canceling in-flight document highlight requests.
    pub document_highlight_controllers: HashMap<ViewId, TaskController>,
    /// Per-view task controllers for canceling in-flight code action requests.
    pub code_action_controllers: HashMap<ViewId, TaskController>,
    pub pull_diagnostic_controller: TaskController,
    pub document_link_controller: TaskController,

    // NOTE: this field should eventually go away - we should use the Editor's syn_loader instead
    // of storing a copy on every doc. Then we can remove the surrounding `Arc` and use the
    // `ArcSwap` directly.
    syn_loader: Arc<ArcSwap<syntax::Loader>>,
}

#[derive(Debug, Clone, Default)]
pub struct DocumentColorSwatches {
    pub color_swatches: Vec<InlineAnnotation>,
    pub colors: Vec<syntax::Highlight>,
    pub color_swatches_padding: Vec<InlineAnnotation>,
    /// Source character ranges sorted by start and aligned with swatches, colors, and padding.
    pub swatch_ranges: Vec<std::ops::Range<usize>>,
    /// Sorted, non-overlapping character ranges with LSP color backgrounds
    /// and contrasting foregrounds.
    pub color_ranges: Arc<Vec<(syntax::Highlight, std::ops::Range<usize>)>>,
    /// Raw channels in the same order as the corresponding swatch and value highlights.
    pub swatch_rgba: Vec<[f32; 4]>,
    pub range_rgba: Vec<[f32; 4]>,
    pub composited_background: Option<Color>,
    /// Immutable content/color fingerprints, refreshed when positions change.
    pub layout_keys: Option<[u64; 3]>,
}

impl DocumentColorSwatches {
    pub fn theme_background(theme: &Theme) -> Option<Color> {
        theme
            .get("ui.background")
            .bg
            .or_else(|| theme.get("ui.text").bg)
    }

    pub fn recomposite(&mut self, background: Option<Color>) {
        if self.composited_background == background {
            return;
        }

        let translucent = |rgba: &[f32; 4]| rgba[3] < 1.0;
        let swatches_changed = self.swatch_rgba.iter().any(translucent);
        let ranges_changed = self.range_rgba.iter().any(translucent);
        if !swatches_changed && !ranges_changed {
            return;
        }
        if swatches_changed {
            for (highlight, &rgba) in self.colors.iter_mut().zip(&self.swatch_rgba) {
                if translucent(&rgba) {
                    let (r, g, b) = composite_rgba(rgba, background);
                    *highlight = Theme::rgb_highlight(r, g, b);
                }
            }
        }
        if ranges_changed {
            for ((highlight, _), &rgba) in Arc::make_mut(&mut self.color_ranges)
                .iter_mut()
                .zip(&self.range_rgba)
            {
                if translucent(&rgba) {
                    let (r, g, b) = composite_rgba(rgba, background);
                    *highlight = Theme::rgb_background_highlight(r, g, b);
                }
            }
        }
        self.composited_background = background;
        self.refresh_layout_keys();
    }

    pub fn refresh_layout_keys(&mut self) {
        self.layout_keys = Some([
            InlineAnnotation::layout_key(&self.color_swatches),
            InlineAnnotation::layout_key(&self.color_swatches_padding),
            TextAnnotations::highlights_key(&self.colors),
        ]);
    }
}

/// Track surviving color ranges through a history batch. The document-change
/// hook receives the combined changeset and remaps these survivors from their
/// original positions, which still belong to the pre-batch rope.
struct HistoryColorRanges {
    swatches: Vec<(usize, std::ops::Range<usize>)>,
    values: Vec<(usize, std::ops::Range<usize>)>,
}

#[derive(Default)]
struct DiagnosticChanges {
    changed: bool,
    removed: bool,
    annotation_start: Option<usize>,
}

impl HistoryColorRanges {
    fn new(colors: &DocumentColorSwatches) -> Self {
        Self {
            swatches: colors.swatch_ranges.iter().cloned().enumerate().collect(),
            values: colors
                .color_ranges
                .iter()
                .map(|(_, range)| range.clone())
                .enumerate()
                .collect(),
        }
    }

    fn map(&mut self, changes: &ChangeSet) {
        for ranges in [&mut self.swatches, &mut self.values] {
            let mut edits = changes.changes_iter().peekable();
            ranges.retain(|(_, range)| {
                while edits.peek().is_some_and(|(from, to, _)| {
                    *to < range.start || (*to == range.start && from != to)
                }) {
                    edits.next();
                }
                !edits.peek().is_some_and(|(from, to, _)| {
                    if from == to {
                        range.start <= *from && *from <= range.end
                    } else {
                        *from < range.end && range.start < *to
                    }
                })
            });
            changes.update_positions(ranges.iter_mut().flat_map(|(_, range)| {
                [
                    (&mut range.start, Assoc::After),
                    (&mut range.end, Assoc::Before),
                ]
            }));
        }
    }

    fn retain_survivors(&self, colors: &mut DocumentColorSwatches) {
        fn retain<T>(entries: &mut Vec<T>, ranges: &[(usize, std::ops::Range<usize>)]) {
            let mut survivors = ranges.iter().map(|(index, _)| *index).peekable();
            let mut index = 0;
            entries.retain(|_| {
                let keep = survivors.next_if_eq(&index).is_some();
                index += 1;
                keep
            });
        }

        if self.swatches.len() < colors.swatch_ranges.len() {
            retain(&mut colors.swatch_ranges, &self.swatches);
            retain(&mut colors.color_swatches, &self.swatches);
            retain(&mut colors.color_swatches_padding, &self.swatches);
            retain(&mut colors.colors, &self.swatches);
            retain(&mut colors.swatch_rgba, &self.swatches);
            colors.layout_keys = None;
        }
        if self.values.len() < colors.color_ranges.len() {
            retain(Arc::make_mut(&mut colors.color_ranges), &self.values);
            retain(&mut colors.range_rgba, &self.values);
        }
    }
}

/// Convert normalized RGBA to terminal RGB, blending over a known RGB background.
pub fn composite_rgba([r, g, b, alpha]: [f32; 4], background: Option<Color>) -> (u8, u8, u8) {
    let rgb = match background {
        Some(Color::Rgb(br, bg, bb)) => [
            r * alpha + br as f32 / 255.0 * (1.0 - alpha),
            g * alpha + bg as f32 / 255.0 * (1.0 - alpha),
            b * alpha + bb as f32 / 255.0 * (1.0 - alpha),
        ],
        _ => [r, g, b],
    };
    (
        (rgb[0] * 255.0).round() as u8,
        (rgb[1] * 255.0).round() as u8,
        (rgb[2] * 255.0).round() as u8,
    )
}

/// Highlight ranges returned by LSP `textDocument/documentHighlight` for a view.
#[derive(Debug, Clone, Default)]
pub struct DocumentHighlights {
    pub ranges: Arc<Vec<std::ops::Range<usize>>>,
}

#[derive(Debug, Clone)]
pub struct DocumentLink {
    /// Character offsets in the document for the link range.
    pub start: usize,
    pub end: usize,
    pub link: lsp::DocumentLink,
    pub language_server_id: LanguageServerId,
}

/// Inlay hints for a single `(Document, View)` combo.
///
/// There are `*_inlay_hints` field for each kind of hints an LSP can send since we offer the
/// option to style theme differently in the theme according to the (currently supported) kinds
/// (`type`, `parameter` and the rest).
///
/// Inlay hints are always `InlineAnnotation`s, not overlays or line-ones: LSP may choose to place
/// them anywhere in the text and will sometime offer config options to move them where the user
/// wants them but it shouldn't be Helix who decides that so we use the most precise positioning.
///
/// The padding for inlay hints needs to be stored separately for before and after (the LSP spec
/// uses 'left' and 'right' but not all text is left to right so let's be correct) padding because
/// the 'before' padding must be added to a layer *before* the regular inlay hints and the 'after'
/// padding comes ... after.
#[derive(Debug, Clone)]
pub struct DocumentInlayHints {
    /// Identifier for the inlay hints stored in this structure. To be checked to know if they have
    /// to be recomputed on idle or not.
    pub id: DocumentInlayHintsId,

    /// Inlay hints of `TYPE` kind, if any.
    pub type_inlay_hints: Vec<InlineAnnotation>,

    /// Inlay hints of `PARAMETER` kind, if any.
    pub parameter_inlay_hints: Vec<InlineAnnotation>,

    /// Inlay hints that are neither `TYPE` nor `PARAMETER`.
    ///
    /// LSPs are not required to associate a kind to their inlay hints, for example Rust-Analyzer
    /// currently never does (February 2023) and the LSP spec may add new kinds in the future that
    /// we want to display even if we don't have some special highlighting for them.
    pub other_inlay_hints: Vec<InlineAnnotation>,

    /// Inlay hint padding. When creating the final `TextAnnotations`, the `before` padding must be
    /// added first, then the regular inlay hints, then the `after` padding.
    pub padding_before_inlay_hints: Vec<InlineAnnotation>,
    pub padding_after_inlay_hints: Vec<InlineAnnotation>,
    pub layout_keys: Option<[u64; 5]>,
}

impl DocumentInlayHints {
    /// Generate an empty list of inlay hints with the given ID.
    pub fn empty_with_id(id: DocumentInlayHintsId) -> Self {
        Self {
            id,
            type_inlay_hints: Vec::new(),
            parameter_inlay_hints: Vec::new(),
            other_inlay_hints: Vec::new(),
            padding_before_inlay_hints: Vec::new(),
            padding_after_inlay_hints: Vec::new(),
            layout_keys: None,
        }
    }

    pub fn refresh_layout_keys(&mut self) {
        self.layout_keys = Some([
            InlineAnnotation::layout_key(&self.padding_before_inlay_hints),
            InlineAnnotation::layout_key(&self.type_inlay_hints),
            InlineAnnotation::layout_key(&self.parameter_inlay_hints),
            InlineAnnotation::layout_key(&self.other_inlay_hints),
            InlineAnnotation::layout_key(&self.padding_after_inlay_hints),
        ]);
    }
}

/// Associated with a [`Document`] and [`ViewId`], uniquely identifies the state of inlay hints for
/// for that document and view: if this changed since the last save, the inlay hints for the view
/// should be recomputed.
///
/// We can't store the `ViewOffset` instead of the first and last asked-for lines because if
/// softwrapping changes, the `ViewOffset` may not change while the displayed lines will.
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct DocumentInlayHintsId {
    /// First line for which the inlay hints were requested.
    pub first_line: usize,
    /// Last line for which the inlay hints were requested.
    pub last_line: usize,
    pub version: i32,
    pub server_id: LanguageServerId,
    pub length_limit: Option<std::num::NonZeroU8>,
}

impl DocumentInlayHintsId {
    pub fn covers(&self, other: &Self) -> bool {
        self.version == other.version
            && self.server_id == other.server_id
            && self.length_limit == other.length_limit
            && self.first_line <= other.first_line
            && self.last_line >= other.last_line
    }
}

struct InlayHintRequest {
    id: DocumentInlayHintsId,
    controller: TaskController,
}

use std::{fmt, mem};
impl fmt::Debug for Document {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Document")
            .field("id", &self.id)
            .field("text", &self.text)
            .field("selections", &self.selections)
            .field("text_annotations", &self.inlay_hints)
            .field("view_data", &self.view_data)
            .field("path", &self.path)
            .field("encoding", &self.encoding)
            .field("restore_cursor", &self.restore_cursor)
            .field("syntax", &self.syntax)
            .field("language", &self.language)
            .field("changes", &self.changes)
            .field("old_state", &self.old_state)
            // .field("history", &self.history)
            .field("last_saved_time", &self.last_saved_time)
            .field("last_saved_revision", &self.last_saved_revision)
            .field("version", &self.version)
            .field("modified_since_accessed", &self.modified_since_accessed)
            .field("diagnostics", &self.diagnostics)
            // .field("language_server", &self.language_server)
            .finish()
    }
}

impl fmt::Debug for DocumentInlayHintsId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Much more agreable to read when debugging
        f.debug_struct("DocumentInlayHintsId")
            .field("lines", &(self.first_line..self.last_line))
            .finish()
    }
}

impl Editor {
    pub(crate) fn clear_doc_relative_paths(&mut self) {
        for doc in self.documents_mut() {
            doc.relative_path.take();
        }
    }
}

enum Encoder {
    Utf16Be,
    Utf16Le,
    EncodingRs(encoding::Encoder),
}

impl Encoder {
    fn from_encoding(encoding: &'static encoding::Encoding) -> Self {
        if encoding == encoding::UTF_16BE {
            Self::Utf16Be
        } else if encoding == encoding::UTF_16LE {
            Self::Utf16Le
        } else {
            Self::EncodingRs(encoding.new_encoder())
        }
    }

    fn encode_from_utf8(
        &mut self,
        src: &str,
        dst: &mut [u8],
        is_empty: bool,
    ) -> (encoding::CoderResult, usize, usize) {
        if src.is_empty() {
            return (encoding::CoderResult::InputEmpty, 0, 0);
        }
        let mut write_to_buf = |convert: fn(u16) -> [u8; 2]| {
            let to_write = src.char_indices().map(|(indice, char)| {
                let mut encoded: [u16; 2] = [0, 0];
                (
                    indice,
                    char.encode_utf16(&mut encoded)
                        .iter_mut()
                        .flat_map(|char| convert(*char))
                        .collect::<Vec<u8>>(),
                )
            });

            let mut total_written = 0usize;

            for (indice, utf16_bytes) in to_write {
                let character_size = utf16_bytes.len();

                if dst.len() <= (total_written + character_size) {
                    return (encoding::CoderResult::OutputFull, indice, total_written);
                }

                for character in utf16_bytes {
                    dst[total_written] = character;
                    total_written += 1;
                }
            }

            (encoding::CoderResult::InputEmpty, src.len(), total_written)
        };

        match self {
            Self::Utf16Be => write_to_buf(u16::to_be_bytes),
            Self::Utf16Le => write_to_buf(u16::to_le_bytes),
            Self::EncodingRs(encoder) => {
                let (code_result, read, written, ..) = encoder.encode_from_utf8(src, dst, is_empty);

                (code_result, read, written)
            }
        }
    }
}

// Apply BOM if encoding permit it, return the number of bytes written at the start of buf
fn apply_bom(encoding: &'static encoding::Encoding, buf: &mut [u8; BUF_SIZE]) -> usize {
    if encoding == encoding::UTF_8 {
        buf[0] = 0xef;
        buf[1] = 0xbb;
        buf[2] = 0xbf;
        3
    } else if encoding == encoding::UTF_16BE {
        buf[0] = 0xfe;
        buf[1] = 0xff;
        2
    } else if encoding == encoding::UTF_16LE {
        buf[0] = 0xff;
        buf[1] = 0xfe;
        2
    } else {
        0
    }
}

// The documentation and implementation of this function should be up-to-date with
// its sibling function, `to_writer()`.
//
/// Decodes a stream of bytes into UTF-8, returning a `Rope` and the
/// encoding it was decoded as with BOM information. The optional `encoding`
/// parameter can be used to override encoding auto-detection.
pub fn from_reader<R: std::io::Read + ?Sized>(
    reader: &mut R,
    encoding: Option<&'static Encoding>,
) -> Result<(Rope, &'static Encoding, bool), io::Error> {
    // These two buffers are 8192 bytes in size each and are used as
    // intermediaries during the decoding process. Text read into `buf`
    // from `reader` is decoded into `buf_out` as UTF-8. Once either
    // `buf_out` is full or the end of the reader was reached, the
    // contents are appended to `builder`.
    let mut buf = [0u8; BUF_SIZE];
    let mut buf_out = [0u8; BUF_SIZE];
    let mut builder = RopeBuilder::new();

    let (encoding, has_bom, mut decoder, read) =
        read_and_detect_encoding(reader, encoding, &mut buf)?;

    let mut slice = &buf[..read];
    let mut is_empty = read == 0;

    // `RopeBuilder::append()` expects a `&str`, so this is the "real"
    // output buffer. When decoding, the number of bytes in the output
    // buffer will often exceed the number of bytes in the input buffer.
    // The `result` returned by `decode_to_str()` will state whether or
    // not that happened. The contents of `buf_str` is appended to
    // `builder` and it is reused for the next iteration of the decoding
    // loop.
    //
    // As it is possible to read less than the buffer's maximum from `read()`
    // even when the end of the reader has yet to be reached, the end of
    // the reader is determined only when a `read()` call returns `0`.
    //
    // SAFETY: `buf_out` is a zero-initialized array, thus it will always
    // contain valid UTF-8.
    let buf_str = unsafe { std::str::from_utf8_unchecked_mut(&mut buf_out[..]) };
    let mut total_written = 0usize;
    loop {
        let mut total_read = 0usize;

        // An inner loop is necessary as it is possible that the input buffer
        // may not be completely decoded on the first `decode_to_str()` call
        // which would happen in cases where the output buffer is filled to
        // capacity.
        loop {
            let (result, read, written, ..) = decoder.decode_to_str(
                &slice[total_read..],
                &mut buf_str[total_written..],
                is_empty,
            );

            // These variables act as the read and write cursors of `buf` and `buf_str` respectively.
            // They are necessary in case the output buffer fills before decoding of the entire input
            // loop is complete. Otherwise, the loop would endlessly iterate over the same `buf` and
            // the data inside the output buffer would be overwritten.
            total_read += read;
            total_written += written;
            match result {
                encoding::CoderResult::InputEmpty => {
                    debug_assert_eq!(slice.len(), total_read);
                    break;
                }
                encoding::CoderResult::OutputFull => {
                    debug_assert!(slice.len() > total_read);
                    builder.append(&buf_str[..total_written]);
                    total_written = 0;
                }
            }
        }
        // Once the end of the stream is reached, the output buffer is
        // flushed and the loop terminates.
        if is_empty {
            debug_assert_eq!(reader.read(&mut buf)?, 0);
            builder.append(&buf_str[..total_written]);
            break;
        }

        // Once the previous input has been processed and decoded, the next set of
        // data is fetched from the reader. The end of the reader is determined to
        // be when exactly `0` bytes were read from the reader, as per the invariants
        // of the `Read` trait.
        let read = reader.read(&mut buf)?;
        slice = &buf[..read];
        is_empty = read == 0;
    }
    let rope = builder.finish();
    Ok((rope, encoding, has_bom))
}

pub fn read_to_string<R: std::io::Read + ?Sized>(
    reader: &mut R,
    encoding: Option<&'static Encoding>,
) -> Result<(String, &'static Encoding, bool), Error> {
    let mut buf = [0u8; BUF_SIZE];

    let (encoding, has_bom, mut decoder, read) =
        read_and_detect_encoding(reader, encoding, &mut buf)?;

    let mut slice = &buf[..read];
    let mut is_empty = read == 0;
    let mut buf_string = String::with_capacity(buf.len());

    loop {
        let mut total_read = 0usize;

        loop {
            let (result, read, ..) =
                decoder.decode_to_string(&slice[total_read..], &mut buf_string, is_empty);

            total_read += read;

            match result {
                encoding::CoderResult::InputEmpty => {
                    debug_assert_eq!(slice.len(), total_read);
                    break;
                }
                encoding::CoderResult::OutputFull => {
                    debug_assert!(slice.len() > total_read);
                    buf_string.reserve(buf.len())
                }
            }
        }

        if is_empty {
            debug_assert_eq!(reader.read(&mut buf)?, 0);
            break;
        }

        let read = reader.read(&mut buf)?;
        slice = &buf[..read];
        is_empty = read == 0;
    }
    Ok((buf_string, encoding, has_bom))
}

/// Reads the first chunk from a Reader into the given buffer
/// and detects the encoding.
///
/// By default, the encoding of the text is auto-detected by
/// `encoding_rs` for_bom, and if it fails, from `chardetng`
/// crate which requires sample data from the reader.
/// As a manual override to this auto-detection is possible, the
/// same data is read into `buf` to ensure symmetry in the upcoming
/// loop.
fn read_and_detect_encoding<R: std::io::Read + ?Sized>(
    reader: &mut R,
    encoding: Option<&'static Encoding>,
    buf: &mut [u8],
) -> Result<(&'static Encoding, bool, encoding::Decoder, usize), io::Error> {
    let read = reader.read(buf)?;
    let is_empty = read == 0;
    let (encoding, has_bom) = encoding
        .map(|encoding| (encoding, false))
        .or_else(|| encoding::Encoding::for_bom(buf).map(|(encoding, _bom_size)| (encoding, true)))
        .unwrap_or_else(|| {
            let mut encoding_detector =
                chardetng::EncodingDetector::new(chardetng::Iso2022JpDetection::Allow);
            encoding_detector.feed(buf, is_empty);
            (
                encoding_detector.guess(None, chardetng::Utf8Detection::Allow),
                false,
            )
        });
    let decoder = encoding.new_decoder();

    Ok((encoding, has_bom, decoder, read))
}

// The documentation and implementation of this function should be up-to-date with
// its sibling function, `from_reader()`.
//
/// Encodes the text inside `rope` into the given `encoding` and writes the
/// encoded output into `writer.` As a `Rope` can only contain valid UTF-8,
/// replacement characters may appear in the encoded text.
pub async fn to_writer<'a, W: tokio::io::AsyncWriteExt + Unpin + ?Sized>(
    writer: &'a mut W,
    encoding_with_bom_info: (&'static Encoding, bool),
    rope: &'a Rope,
) -> Result<(), Error> {
    // Text inside a `Rope` is stored as non-contiguous blocks of data called
    // chunks. The absolute size of each chunk is unknown, thus it is impossible
    // to predict the end of the chunk iterator ahead of time. Instead, it is
    // determined by filtering the iterator to remove all empty chunks and then
    // appending an empty chunk to it. This is valuable for detecting when all
    // chunks in the `Rope` have been iterated over in the subsequent loop.
    let (encoding, has_bom) = encoding_with_bom_info;

    let iter = rope
        .chunks()
        .filter(|c| !c.is_empty())
        .chain(std::iter::once(""));
    let mut buf = [0u8; BUF_SIZE];

    let mut total_written = if has_bom {
        apply_bom(encoding, &mut buf)
    } else {
        0
    };

    let mut encoder = Encoder::from_encoding(encoding);

    for chunk in iter {
        let is_empty = chunk.is_empty();
        let mut total_read = 0usize;

        // An inner loop is necessary as it is possible that the input buffer
        // may not be completely encoded on the first `encode_from_utf8()` call
        // which would happen in cases where the output buffer is filled to
        // capacity.
        loop {
            let (result, read, written, ..) =
                encoder.encode_from_utf8(&chunk[total_read..], &mut buf[total_written..], is_empty);

            // These variables act as the read and write cursors of `chunk` and `buf` respectively.
            // They are necessary in case the output buffer fills before encoding of the entire input
            // loop is complete. Otherwise, the loop would endlessly iterate over the same `chunk` and
            // the data inside the output buffer would be overwritten.
            total_read += read;
            total_written += written;
            match result {
                encoding::CoderResult::InputEmpty => {
                    debug_assert_eq!(chunk.len(), total_read);
                    debug_assert!(buf.len() >= total_written);
                    break;
                }
                encoding::CoderResult::OutputFull => {
                    debug_assert!(chunk.len() > total_read);
                    writer.write_all(&buf[..total_written]).await?;
                    total_written = 0;
                }
            }
        }

        // Once the end of the iterator is reached, the output buffer is
        // flushed and the outer loop terminates.
        if is_empty {
            writer.write_all(&buf[..total_written]).await?;
            writer.flush().await?;
            break;
        }
    }

    Ok(())
}

async fn replace_file_atomically(
    path: &Path,
    write: impl AsyncFnOnce(&mut tokio::fs::File) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt;

    let path = path.to_owned();
    let parent = path.parent().expect("save paths are absolute").to_owned();
    let (file, temporary) = tokio::task::spawn_blocking(move || {
        tempfile::NamedTempFile::new_in(parent).map(tempfile::NamedTempFile::into_parts)
    })
    .await??;
    let mut file = tokio::fs::File::from_std(file);
    write(&mut file).await?;
    file.flush().await?;
    let file = file.into_std().await;
    tokio::task::spawn_blocking(move || {
        copy_metadata(&path, &temporary)?;
        file.sync_all()?;
        drop(file);
        temporary.persist(path).map_err(|error| error.error)
    })
    .await??;
    Ok(())
}

async fn write_file_in_place(
    path: &Path,
    encoding: (&'static Encoding, bool),
    text: &Rope,
    backup: bool,
) -> anyhow::Result<()> {
    use tokio::fs;

    let backup = if backup {
        let path = path.to_owned();
        Some(
            tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                let backup = tempfile::Builder::new()
                    .suffix(".bck")
                    .make_in(path.parent().expect("save paths are absolute"), |backup| {
                        std::fs::copy(&path, backup)
                    })?;
                Ok(backup.into_temp_path())
            })
            .await??,
        )
    } else {
        None
    };

    let result = async {
        let mut dst = fs::File::create(path).await?;
        to_writer(&mut dst, encoding, text).await?;
        match dst.sync_all().await {
            Ok(()) => (),
            // Some filesystems (such as SMB on macOS) and special files cannot fsync.
            Err(err) if err.kind() == io::ErrorKind::Unsupported => (),
            #[allow(unreachable_patterns)]
            #[cfg(unix)]
            Err(err) if matches!(err.raw_os_error(), Some(libc::ENOTSUP | libc::EOPNOTSUPP)) => (),
            Err(err) => return Err(err.into()),
        }
        Ok(())
    }
    .await;

    if let Some(backup) = backup.filter(|_| result.is_err()) {
        if let Err(error) = fs::copy(&backup, path).await {
            log::error!("Failed to restore backup on write failure: {error}");
            match backup.keep() {
                Ok(path) => log::error!("Backup retained at {}", path.display()),
                Err(error) => log::error!("Failed to keep backup: {error}"),
            }
        }
    }
    result
}

fn take_with<T, F>(mut_ref: &mut T, f: F)
where
    T: Default,
    F: FnOnce(T) -> T,
{
    *mut_ref = f(mem::take(mut_ref));
}

use helix_lsp::{lsp, Client, LanguageServerId, LanguageServerName};
use helix_stdx::Url;

impl Document {
    /// Transfer a freshly loaded preview without retaining configuration guards
    /// or editor state in the background result.
    pub fn into_preview(self) -> LoadedDocument {
        LoadedDocument {
            text: self.text,
            path: self.path,
            encoding: self.encoding,
            has_bom: self.has_bom,
            indent_style: self.indent_style,
            editor_config: self.editor_config,
            line_ending: self.line_ending,
            syntax: self.syntax,
            language: self.language,
            last_saved_time: self.last_saved_time,
            saved_file_times: self.saved_file_times,
            readonly: self.readonly,
        }
    }

    /// Attach a prepared preview to UI configuration without reading the file
    /// or repeating path, permission, encoding, or indentation detection.
    pub fn from_preview(
        loaded: LoadedDocument,
        config: Arc<dyn DynAccess<Config>>,
        syn_loader: Arc<ArcSwap<syntax::Loader>>,
    ) -> Self {
        let mut doc = Self::from(
            loaded.text,
            Some((loaded.encoding, loaded.has_bom)),
            config,
            syn_loader,
        );
        doc.path = loaded.path;
        doc.indent_style = loaded.indent_style;
        doc.editor_config = loaded.editor_config;
        doc.line_ending = loaded.line_ending;
        doc.syntax = loaded.syntax;
        doc.language = loaded.language;
        doc.last_saved_time = loaded.last_saved_time;
        doc.saved_file_times = loaded.saved_file_times;
        doc.readonly = loaded.readonly;
        doc
    }

    pub fn from(
        text: Rope,
        encoding_with_bom_info: Option<(&'static Encoding, bool)>,
        config: Arc<dyn DynAccess<Config>>,
        syn_loader: Arc<ArcSwap<syntax::Loader>>,
    ) -> Self {
        let (encoding, has_bom) = encoding_with_bom_info.unwrap_or((encoding::UTF_8, false));
        let line_ending = config.load().default_line_ending.into();
        let changes = ChangeSet::new(text.slice(..));
        let old_state = None;

        Self {
            id: DocumentId::default(),
            word_index: None,
            active_snippet: None,
            path: None,
            relative_path: OnceCell::new(),
            workspace_root: OnceCell::new(),
            encoding,
            has_bom,
            text,
            formatter_cache: Arc::new(FormatterCache::default()),
            grapheme_position_cache: helix_core::GraphemePositionCache::default(),
            selections: HashMap::default(),
            inlay_hints: HashMap::default(),
            inlay_hint_requests: HashMap::new(),
            view_data: Default::default(),
            indent_style: DEFAULT_INDENT,
            editor_config: EditorConfig::default(),
            line_ending,
            restore_cursor: false,
            syntax: None,
            language: None,
            changes,
            old_state,
            diagnostics: Vec::new(),
            diagnostic_snapshot: OnceCell::new(),
            diagnostic_counts: DiagnosticCounts::default(),
            diagnostic_max_end: 0,
            diagnostic_message_dimensions: Mutex::default(),
            diagnostics_generation: 0,
            diagnostics_layout_generation: 0,
            version: 0,
            selection_generation: 0,
            history: Cell::new(History::default()),
            savepoints: Vec::new(),
            last_saved_time: SystemTime::now(),
            saved_file_times: HashMap::default(),
            last_saved_revision: 0,
            modified_since_accessed: false,
            language_servers: HashMap::new(),
            diff_handle: None,
            config,
            version_control_head: None,
            vcs_controller: TaskController::new(),
            focused_at: std::time::Instant::now(),
            readonly: false,
            jump_labels: HashMap::new(),
            document_highlights: HashMap::new(),
            code_action_hints: HashSet::new(),
            color_swatches: None,
            document_links: Vec::new(),
            document_link_ranges: Arc::default(),
            color_swatch_controller: TaskController::new(),
            document_highlight_controllers: HashMap::new(),
            code_action_controllers: HashMap::new(),
            syn_loader,
            previous_diagnostic_ids: HashMap::new(),
            pull_diagnostic_controller: TaskController::new(),
            document_link_controller: TaskController::new(),
        }
    }

    pub fn default(
        config: Arc<dyn DynAccess<Config>>,
        syn_loader: Arc<ArcSwap<syntax::Loader>>,
    ) -> Self {
        let line_ending: LineEnding = config.load().default_line_ending.into();
        let text = Rope::from(line_ending.as_str());
        Self::from(text, None, config, syn_loader)
    }

    // TODO: async fn?
    /// Create a new document from `path`. Encoding is auto-detected, but it can be manually
    /// overwritten with the `encoding` parameter.
    pub fn open(
        path: &Path,
        mut encoding: Option<&'static Encoding>,
        detect_language: bool,
        config: Arc<dyn DynAccess<Config>>,
        syn_loader: Arc<ArcSwap<syntax::Loader>>,
    ) -> Result<Self, DocumentOpenError> {
        // If the path is not a regular file (e.g.: /dev/random) it should not be opened.
        if path.metadata().is_ok_and(|metadata| !metadata.is_file()) {
            return Err(DocumentOpenError::IrregularFile);
        }

        let editor_config = if config.load().editor_config {
            EditorConfig::find(path)
        } else {
            EditorConfig::default()
        };
        encoding = encoding.or(editor_config.encoding);

        // Open the file if it exists, otherwise assume it is a new file (and thus empty).
        let (rope, encoding, has_bom) = if path.exists() {
            let mut file = std::fs::File::open(path)?;
            from_reader(&mut file, encoding)?
        } else {
            let line_ending = editor_config
                .line_ending
                .unwrap_or_else(|| config.load().default_line_ending.into());
            let encoding = encoding.unwrap_or(encoding::UTF_8);
            (Rope::from(line_ending.as_str()), encoding, false)
        };

        let loader = syn_loader.load();
        let mut doc = Self::from(rope, Some((encoding, has_bom)), config, syn_loader);

        // set the path and try detecting the language
        doc.set_path(Some(path));
        if detect_language {
            doc.detect_language(&loader);
        }

        doc.editor_config = editor_config;
        doc.detect_indent_and_line_ending();

        Ok(doc)
    }

    /// The same as [`format`], but only returns formatting changes if auto-formatting
    /// is configured.
    pub fn auto_format(
        &self,
        editor: &Editor,
    ) -> Option<BoxFuture<'static, Result<Transaction, FormatterError>>> {
        if self.language_config()?.auto_format {
            self.format(editor)
        } else {
            None
        }
    }

    /// If supported, returns the changes that should be applied to this document in order
    /// to format it nicely.
    // We can't use anyhow::Result here since the output of the future has to be
    // clonable to be used as shared future. So use a custom error type.
    pub fn format(
        &self,
        editor: &Editor,
    ) -> Option<BoxFuture<'static, Result<Transaction, FormatterError>>> {
        if let Some((fmt_cmd, fmt_args)) = self
            .language_config()
            .and_then(|c| c.formatter.as_ref())
            .and_then(|formatter| {
                Some((
                    helix_stdx::env::which(&formatter.command).ok()?,
                    &formatter.args,
                ))
            })
        {
            log::debug!(
                "formatting '{}' with command '{}', args {fmt_args:?}",
                self.display_name(),
                fmt_cmd.display(),
            );
            use std::process::Stdio;
            let text = self.text().clone();

            let mut process = tokio::process::Command::new(&fmt_cmd);

            if let Some(doc_dir) = self.path.as_ref().and_then(|path| path.parent()) {
                process.current_dir(doc_dir);
            }

            let args = match fmt_args
                .iter()
                .map(|content| expansion::expand(editor, Token::expand(content)))
                .collect::<Result<Vec<_>, _>>()
            {
                Ok(args) => args,
                Err(err) => {
                    log::error!("Failed to expand formatter arguments: {err}");
                    return None;
                }
            };

            process
                .args(args.iter().map(AsRef::as_ref))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

            let formatting_future = async move {
                let mut process = process
                    .spawn()
                    .map_err(|e| FormatterError::SpawningFailed {
                        command: fmt_cmd.to_string_lossy().into(),
                        error: e.kind(),
                    })?;

                let mut stdin = process.stdin.take().ok_or(FormatterError::BrokenStdin)?;
                let input_text = text.clone();
                let input_task = tokio::spawn(async move {
                    to_writer(&mut stdin, (encoding::UTF_8, false), &input_text).await
                    // Note that `stdin` is dropped here, causing the pipe to close. This can
                    // avoid a deadlock with `wait_with_output` below if the process is waiting on
                    // stdin to close before exiting.
                });
                let (input_result, output_result) = tokio::join! {
                    input_task,
                    process.wait_with_output(),
                };
                let _ = input_result.map_err(|_| FormatterError::BrokenStdin)?;
                let output = output_result.map_err(|_| FormatterError::WaitForOutputFailed)?;

                if !output.status.success() {
                    if !output.stderr.is_empty() {
                        let err = String::from_utf8_lossy(&output.stderr).to_string();
                        log::error!("Formatter error: {}", err);
                        return Err(FormatterError::NonZeroExitStatus(Some(err)));
                    }

                    return Err(FormatterError::NonZeroExitStatus(None));
                } else if !output.stderr.is_empty() {
                    log::debug!(
                        "Formatter printed to stderr: {}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                }

                let str = std::str::from_utf8(&output.stdout)
                    .map_err(|_| FormatterError::InvalidUtf8Output)?;

                Ok(helix_core::diff::compare_ropes(&text, &Rope::from(str)))
            };
            return Some(formatting_future.boxed());
        };

        let text = self.text.clone();
        // finds first language server that supports formatting and then formats
        let language_server = self
            .language_servers_with_feature(LanguageServerFeature::Format)
            .next()?;
        let offset_encoding = language_server.offset_encoding();
        let request = language_server.text_document_formatting(
            self.identifier(),
            lsp::FormattingOptions {
                tab_size: self.tab_width() as u32,
                insert_spaces: matches!(self.indent_style, IndentStyle::Spaces(_)),
                ..Default::default()
            },
            None,
        )?;

        let fut = async move {
            let edits = request
                .await
                .unwrap_or_else(|e| {
                    log::warn!("LSP formatting failed: {}", e);
                    Default::default()
                })
                .unwrap_or_default();
            Ok(helix_lsp::util::generate_transaction_from_edits(
                &text,
                edits,
                offset_encoding,
            ))
        };
        Some(fut.boxed())
    }

    pub fn save<P: Into<PathBuf>>(
        &mut self,
        path: Option<P>,
        force: bool,
    ) -> Result<
        impl Future<Output = Result<DocumentSavedEvent, anyhow::Error>> + 'static + Send,
        anyhow::Error,
    > {
        let path = path.map(|path| path.into());
        self.save_impl(path, force)

        // futures_util::future::Ready<_>,
    }

    /// The `Document`'s text is encoded according to its encoding and written to the file located
    /// at its `path()`.
    fn save_impl(
        &mut self,
        path: Option<PathBuf>,
        force: bool,
    ) -> Result<
        impl Future<Output = Result<DocumentSavedEvent, anyhow::Error>> + 'static + Send,
        anyhow::Error,
    > {
        log::debug!(
            "submitting save of doc '{:?}'",
            self.path().map(|path| path.to_string_lossy())
        );

        // we clone and move text + path into the future so that we asynchronously save the current
        // state without blocking any further edits.
        let text = self.text().clone();

        let path = match path {
            Some(path) => helix_stdx::path::canonicalize(path),
            None => {
                if self.path.is_none() {
                    bail!("Can't save with no path set!");
                }
                self.path.as_ref().unwrap().clone()
            }
        };

        let identifier = self.path().map(|_| self.identifier());
        let language_servers: Vec<_> = self.language_servers.values().cloned().collect();

        // mark changes up to now as saved
        let current_rev = self.get_current_revision();
        let doc_id = self.id();
        let atomic_save = self.config.load().atomic_save;

        let encoding_with_bom_info = (self.encoding, self.has_bom);
        let last_saved_time = self.last_saved_time;
        let saved_file_time = self
            .saved_file_times
            .entry(path.clone())
            .or_insert_with(|| Arc::new(Mutex::new(last_saved_time)))
            .clone();

        // We encode the file according to the `Document`'s encoding.
        let future = async move {
            use tokio::fs;
            if let Some(parent) = path.parent() {
                // TODO: display a prompt asking the user if the directories should be created
                if !parent.exists() {
                    if force {
                        std::fs::DirBuilder::new().recursive(true).create(parent)?;
                    } else {
                        bail!("can't save file, parent directory does not exist (use :w! to create it)");
                    }
                }
            }

            // Protect against overwriting changes made externally
            if !force {
                if let Ok(metadata) = fs::metadata(&path).await {
                    if let Ok(mtime) = metadata.modified() {
                        let last_saved_time = *saved_file_time.lock();
                        if last_saved_time < mtime {
                            bail!("file modified by an external process, use :w! to overwrite");
                        }
                    }
                }
            }
            let write_path = tokio::fs::read_link(&path)
                .await
                .ok()
                .and_then(|p| {
                    if p.is_relative() {
                        path.parent().map(|parent| parent.join(p))
                    } else {
                        Some(p)
                    }
                })
                .unwrap_or_else(|| path.clone());

            if readonly(&write_path) {
                bail!(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Path is read only"
                ));
            }

            let metadata = match fs::symlink_metadata(&write_path).await {
                Ok(metadata) => Some(metadata),
                Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                Err(err) => return Err(err.into()),
            };
            let regular_file = metadata.as_ref().is_some_and(std::fs::Metadata::is_file);
            let replace = atomic_save && regular_file && {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    metadata
                        .as_ref()
                        .is_some_and(|metadata| metadata.nlink() == 1)
                }
                #[cfg(not(unix))]
                {
                    helix_stdx::faccess::hardlink_count(&write_path).is_ok_and(|count| count == 1)
                }
            };
            if replace {
                replace_file_atomically(&write_path, async |dst| {
                    to_writer(dst, encoding_with_bom_info, &text).await
                })
                .await?;
            } else {
                // Preserve inode identity for hard links and follow any remaining
                // symlink in place. Avoid reading special files to make backups.
                let backup = atomic_save
                    && (regular_file
                        || (metadata.is_some_and(|metadata| metadata.is_symlink())
                            && fs::metadata(&write_path)
                                .await
                                .is_ok_and(|target| target.is_file())));
                write_file_in_place(&write_path, encoding_with_bom_info, &text, backup).await?;
            }

            let save_time = match fs::metadata(&write_path).await {
                Ok(metadata) => metadata.modified().map_or(SystemTime::now(), |mtime| mtime),
                Err(_) => SystemTime::now(),
            };
            *saved_file_time.lock() = save_time;

            let event = DocumentSavedEvent {
                revision: current_rev,
                save_time,
                doc_id,
                path,
                text: text.clone(),
            };

            for language_server in language_servers {
                if !language_server.is_initialized() {
                    continue;
                }
                if let Some(id) = identifier.clone() {
                    language_server.text_document_did_save(id, &text);
                }
            }

            Ok(event)
        };

        Ok(future)
    }

    /// Detect the programming language based on the file type.
    pub fn detect_language(&mut self, loader: &syntax::Loader) {
        self.set_language(self.detect_language_config(loader), loader);
    }

    /// Detect the programming language based on the file type.
    pub fn detect_language_config(
        &self,
        loader: &syntax::Loader,
    ) -> Option<Arc<syntax::config::LanguageConfiguration>> {
        let language = loader
            .language_for_filename(self.path.as_ref()?)
            .or_else(|| loader.language_for_shebang(self.text().slice(..)))?;

        Some(loader.language(language).config().clone())
    }

    /// Detect the indentation used in the file, or otherwise defaults to the language indentation
    /// configured in `languages.toml`, with a fallback to tabs if it isn't specified. Line ending
    /// is likewise auto-detected, and will remain unchanged if no line endings were detected.
    pub fn detect_indent_and_line_ending(&mut self) {
        self.indent_style = if let Some(indent_style) = self.editor_config.indent_style {
            indent_style
        } else {
            auto_detect_indent_style(&self.text).unwrap_or_else(|| {
                self.language_config()
                    .and_then(|config| config.indent.as_ref())
                    .map_or(DEFAULT_INDENT, |config| IndentStyle::from_str(&config.unit))
            })
        };
        if let Some(line_ending) = self
            .editor_config
            .line_ending
            .or_else(|| auto_detect_line_ending(&self.text))
        {
            self.line_ending = line_ending;
        }
    }

    pub fn detect_editor_config(&mut self) {
        if self.config.load().editor_config {
            if let Some(path) = self.path.as_ref() {
                self.editor_config = EditorConfig::find(path);
            }
        }
    }

    pub fn pickup_last_saved_time(&mut self) {
        self.last_saved_time = match self.path() {
            Some(path) => match path.metadata() {
                Ok(metadata) => match metadata.modified() {
                    Ok(mtime) => mtime,
                    Err(err) => {
                        log::debug!("Could not fetch file system's mtime, falling back to current system time: {}", err);
                        SystemTime::now()
                    }
                },
                Err(err) => {
                    log::debug!("Could not fetch file system's mtime, falling back to current system time: {}", err);
                    SystemTime::now()
                }
            },
            None => SystemTime::now(),
        };
        if let Some(path) = self.path() {
            self.saved_file_times
                .insert(path.to_owned(), Arc::new(Mutex::new(self.last_saved_time)));
        }
    }

    // Detect if the file is readonly and change the readonly field if necessary (unix only)
    pub fn detect_readonly(&mut self) {
        // Allows setting the flag for files the user cannot modify, like root files
        self.readonly = match &self.path {
            None => false,
            Some(p) => readonly(p),
        };
    }

    /// Reload the document from its path.
    pub fn reload(
        &mut self,
        view: &mut View,
        provider_registry: &DiffProviderRegistry,
        trust_full: bool,
    ) -> Result<(), Error> {
        self.reload_text(view)?;
        let Some(path) = self.path().map(Path::to_owned) else {
            return Ok(());
        };
        match provider_registry.get_diff_base(&path, trust_full) {
            Some(diff_base) => self.set_diff_base(diff_base),
            None => self.diff_handle = None,
        }
        self.version_control_head = provider_registry.get_current_head_name(&path, trust_full);
        Ok(())
    }

    /// Reload text synchronously for commands that immediately consume it;
    /// the editor schedules VCS metadata separately in its bounded worker.
    pub fn reload_text(&mut self, view: &mut View) -> Result<(), Error> {
        self.vcs_controller.cancel();
        let encoding = self.encoding;
        let path = match self.path() {
            None => return Ok(()),
            Some(path) => match path.exists() {
                true => path.to_owned(),
                false => bail!("can't find file to reload from {:?}", self.display_name()),
            },
        };

        // Once we have a valid path we check if its readonly status has changed
        self.detect_readonly();

        let mut file = std::fs::File::open(&path)?;
        let (rope, ..) = from_reader(&mut file, Some(encoding))?;

        // Calculate the difference between the buffer and source text, and apply it.
        // This is not considered a modification of the contents of the file regardless
        // of the encoding.
        let transaction = helix_core::diff::compare_ropes(self.text(), &rope);
        self.apply(&transaction, view.id);
        self.append_changes_to_history(view);
        self.reset_modified();
        self.pickup_last_saved_time();
        self.detect_indent_and_line_ending();

        Ok(())
    }

    /// Sets the [`Document`]'s encoding with the encoding correspondent to `label`.
    pub fn set_encoding(&mut self, label: &str) -> Result<(), Error> {
        let encoding =
            Encoding::for_label(label.as_bytes()).ok_or_else(|| anyhow!("unknown encoding"))?;

        self.encoding = encoding;

        Ok(())
    }

    /// Returns the [`Document`]'s current encoding.
    pub fn encoding(&self) -> &'static Encoding {
        self.encoding
    }

    /// sets the document path without sending events to various
    /// observers (like LSP), in most cases `Editor::set_doc_path`
    /// should be used instead
    pub fn set_path(&mut self, path: Option<&Path>) {
        self.set_path_impl(path, false);
    }

    pub(crate) fn set_path_after_save(&mut self, path: &Path) {
        self.set_path_impl(Some(path), true);
    }

    fn set_path_impl(&mut self, path: Option<&Path>, after_save: bool) {
        let path = path.map(helix_stdx::path::canonicalize);

        if self.path != path {
            self.color_swatch_controller.cancel();
            self.color_swatches = None;
            self.vcs_controller.cancel();
            self.diff_handle = None;
            self.version_control_head = None;
        }

        // `take` to remove any prior relative path that may have existed.
        // This will get set in `relative_path()`.
        self.relative_path.take();
        // Same story: invalidate so the next workspace_root() recomputes against the new path.
        self.workspace_root.take();

        // if parent doesn't exist we still want to open the document
        // and error out when document is saved
        self.path = path;

        self.detect_readonly();
        if !after_save {
            self.pickup_last_saved_time();
        }
    }

    /// Set the programming language for the file and load associated data (e.g. highlighting)
    /// if it exists.
    pub fn set_language(
        &mut self,
        language_config: Option<Arc<syntax::config::LanguageConfiguration>>,
        loader: &syntax::Loader,
    ) {
        self.color_swatch_controller.cancel();
        self.color_swatches = None;
        self.language = language_config;
        if let Some(word_index) = &self.word_index {
            word_index.reconcile(self);
        }
        self.syntax = self.language.as_ref().and_then(|config| {
            Syntax::new(self.text.slice(..), config.language(), loader)
                .map_err(|err| {
                    // `NoRootConfig` means that there was an issue loading the language/syntax
                    // config for the root language of the document. An error must have already
                    // been logged by `LanguageData::syntax_config`.
                    if err != syntax::HighlighterError::NoRootConfig {
                        log::warn!("Error building syntax for '{}': {err}", self.display_name());
                    }
                })
                .ok()
        });
    }

    /// Set the programming language for the file if you know the language but don't have the
    /// [`syntax::config::LanguageConfiguration`] for it.
    pub fn set_language_by_language_id(
        &mut self,
        language_id: &str,
        loader: &syntax::Loader,
    ) -> anyhow::Result<()> {
        let language = loader
            .language_for_name(language_id)
            .ok_or_else(|| anyhow!("invalid language id: {}", language_id))?;
        let config = loader.language(language).config().clone();
        self.set_language(Some(config), loader);
        Ok(())
    }

    /// Select text within the [`Document`].
    pub fn set_selection(&mut self, view_id: ViewId, selection: Selection) {
        // TODO: use a transaction?
        self.bump_selection_generation(view_id);
        self.selections
            .insert(view_id, selection.ensure_invariants(self.text().slice(..)));
        helix_event::dispatch(SelectionDidChange {
            doc: self,
            view: view_id,
        })
    }

    fn bump_selection_generation(&mut self, view: ViewId) {
        self.selection_generation = self.selection_generation.wrapping_add(1);
        self.view_data_mut(view).selection_generation = self.selection_generation;
    }

    pub fn selection_generation(&self, view: ViewId) -> u64 {
        self.view_data(view).selection_generation
    }

    /// Find the origin selection of the text in a document, i.e. where
    /// a single cursor would go if it were on the first grapheme. If
    /// the text is empty, returns (0, 0).
    pub fn origin(&self) -> Range {
        if self.text().len_chars() == 0 {
            return Range::new(0, 0);
        }

        Range::new(0, 1).grapheme_aligned(self.text().slice(..))
    }

    /// Reset the view's selection on this document to the
    /// [origin](Document::origin) cursor.
    pub fn reset_selection(&mut self, view_id: ViewId) {
        let origin = self.origin();
        self.set_selection(view_id, Selection::single(origin.anchor, origin.head));
    }

    /// Initializes a new selection and view_data for the given view
    /// if it does not already have them.
    pub fn ensure_view_init(&mut self, view_id: ViewId) {
        if !self.selections.contains_key(&view_id) {
            self.reset_selection(view_id);
        }

        self.view_data_mut(view_id);
    }

    /// Mark document as recent used for MRU sorting
    pub fn mark_as_focused(&mut self) {
        self.focused_at = std::time::Instant::now();
    }

    /// Remove a view's selection and inlay hints from this document.
    pub fn remove_view(&mut self, view_id: ViewId) {
        self.selections.remove(&view_id);
        self.view_data.remove(&view_id);
        self.inlay_hints.remove(&view_id);
        self.inlay_hint_requests.remove(&view_id);
        self.jump_labels.remove(&view_id);
        self.document_highlights.remove(&view_id);
        self.document_highlight_controllers.remove(&view_id);
        self.code_action_hints.remove(&view_id);
        self.code_action_controllers.remove(&view_id);
    }

    /// Apply a [`Transaction`] to the [`Document`] to change its text.
    fn apply_impl(
        &mut self,
        transaction: &Transaction,
        view_id: ViewId,
        emit_lsp_notification: bool,
    ) -> bool {
        let old_doc = self.text.clone();
        let changes = transaction.changes();
        if !changes.apply(&mut self.text) {
            return false;
        }

        if !changes.is_empty() {
            let mut diagnostics = DiagnosticChanges::default();
            self.map_edit_state(&old_doc, changes, &mut diagnostics);
            self.finish_edit(
                &old_doc,
                changes,
                view_id,
                emit_lsp_notification,
                diagnostics,
            );
        }
        if let Some(selection) = transaction.selection() {
            self.restore_transaction_selection(view_id, selection, changes.is_empty());
            helix_event::dispatch(SelectionDidChange {
                doc: self,
                view: view_id,
            });
        }
        true
    }

    fn restore_transaction_selection(
        &mut self,
        view: ViewId,
        selection: &Selection,
        selection_only: bool,
    ) {
        if selection_only {
            self.bump_selection_generation(view);
        }
        self.selections.insert(
            view,
            selection.clone().ensure_invariants(self.text.slice(..)),
        );
    }

    fn first_changed_char(changes: &ChangeSet) -> usize {
        changes
            .changes()
            .iter()
            .take_while(|operation| matches!(operation, helix_core::Operation::Retain(_)))
            .map(helix_core::Operation::len_chars)
            .sum()
    }

    /// Keep mappings that depend on the exact sequence of edits in step with the rope.
    fn map_edit_state(
        &mut self,
        old_doc: &Rope,
        changes: &ChangeSet,
        diagnostics: &mut DiagnosticChanges,
    ) {
        for selection in self.selections.values_mut() {
            *selection = selection
                .clone()
                // Map through changes
                .map(changes)
                // Ensure all selections across all views still adhere to invariants.
                .ensure_invariants(self.text.slice(..));
        }

        for view_data in self.view_data.values_mut() {
            view_data.view_position.anchor =
                changes.map_pos(view_data.view_position.anchor, Assoc::Before);
        }

        // A removed diagnostic stays removed even if a subsequent history step
        // puts back the text it referred to.
        diagnostics.annotation_start = diagnostics
            .annotation_start
            .map(|start| changes.map_pos(start, Assoc::Before));
        let first_change = Self::first_changed_char(changes);
        if !self.diagnostics.is_empty() && first_change <= self.diagnostic_max_end {
            self.map_diagnostics(old_doc, changes, first_change, diagnostics);
        }

        // Update the inlay hint annotations' positions, helping ensure they are displayed in the proper place
        let apply_inlay_hint_changes = |annotations: &mut Vec<InlineAnnotation>| {
            changes.update_positions(
                annotations
                    .iter_mut()
                    .map(|annotation| (&mut annotation.char_idx, Assoc::After)),
            );
        };

        for text_annotation in self.inlay_hints.values_mut() {
            let DocumentInlayHints {
                id: _,
                type_inlay_hints,
                parameter_inlay_hints,
                other_inlay_hints,
                padding_before_inlay_hints,
                padding_after_inlay_hints,
                ..
            } = text_annotation;

            apply_inlay_hint_changes(padding_before_inlay_hints);
            apply_inlay_hint_changes(type_inlay_hints);
            apply_inlay_hint_changes(parameter_inlay_hints);
            apply_inlay_hint_changes(other_inlay_hints);
            apply_inlay_hint_changes(padding_after_inlay_hints);
        }

        for highlights in self.document_highlights.values_mut() {
            let text_len = self.text.len_chars();
            // Server ranges are sorted and merged. Map their endpoints together
            // so multicursor edits traverse the changeset once per view.
            let ranges = Arc::make_mut(&mut highlights.ranges);
            changes.update_positions(ranges.iter_mut().flat_map(|range| {
                [
                    (&mut range.start, Assoc::After),
                    (&mut range.end, Assoc::After),
                ]
            }));
            ranges.retain_mut(|range| {
                if range.start >= text_len {
                    return false;
                }
                range.end = range.end.min(text_len);
                range.start < range.end
            });
        }
    }

    /// Publish the final document and run document-wide work once.
    fn finish_edit(
        &mut self,
        old_doc: &Rope,
        changes: &ChangeSet,
        view_id: ViewId,
        emit_lsp_notification: bool,
        diagnostics: DiagnosticChanges,
    ) {
        self.modified_since_accessed = true;
        self.version += 1;

        if !changes.is_empty() {
            self.formatter_cache.invalidate_after_change(
                old_doc.slice(..),
                self.text.slice(..),
                changes,
            );
            self.grapheme_position_cache.invalidate_after_change(
                old_doc.slice(..),
                Self::first_changed_char(changes),
                self.text.len_chars(),
            );

            // generate revert to savepoint
            if !self.savepoints.is_empty() {
                let revert = Transaction::from(changes.invert(old_doc));
                self.savepoints
                    .retain_mut(|save_point| match save_point.upgrade() {
                        Some(savepoint) => {
                            let mut revert_to_savepoint = savepoint.revert.lock();
                            *revert_to_savepoint =
                                revert.clone().compose(mem::take(&mut revert_to_savepoint));
                            true
                        }
                        None => false,
                    })
            }

            // update tree-sitter syntax tree
            if let Some(syntax) = &mut self.syntax {
                let loader = self.syn_loader.load();
                if let Err(err) =
                    syntax.update(old_doc.slice(..), self.text.slice(..), changes, &loader)
                {
                    log::error!("TS parser failed, disabling TS for the current buffer: {err}");
                    self.syntax = None;
                }
            }

            // TODO: all of that should likely just be hooks
            // start computing the diff in parallel
            if let Some(diff_handle) = &self.diff_handle {
                diff_handle.update_document(self.text.clone(), false);
            }
        }

        if diagnostics.removed {
            self.refresh_diagnostic_snapshot();
        } else if diagnostics.changed {
            self.diagnostics_generation = self.diagnostics_generation.wrapping_add(1);
            self.diagnostic_snapshot.take();
        }
        if let Some(start) = diagnostics.annotation_start {
            self.formatter_cache
                .invalidate_annotations_from(self.text.slice(..), start);
        }
        for request in self.inlay_hint_requests.values_mut() {
            request.controller.cancel();
        }
        for hints in self.inlay_hints.values_mut() {
            hints.refresh_layout_keys();
        }

        helix_event::dispatch(DocumentDidChange {
            doc: self,
            view: view_id,
            old_text: old_doc,
            changes,
            ghost_transaction: !emit_lsp_notification,
        });
    }

    fn apply_inner(
        &mut self,
        transaction: &Transaction,
        view_id: ViewId,
        emit_lsp_notification: bool,
    ) -> bool {
        // store the state just before any changes are made. This allows us to undo to the
        // state just before a transaction was applied.
        if self.changes.is_empty() && !transaction.changes().is_empty() {
            self.old_state = Some(State {
                doc: self.text.clone(),
                selection: self.selection(view_id).clone(),
            });
        }

        let success = self.apply_impl(transaction, view_id, emit_lsp_notification);

        if !transaction.changes().is_empty() {
            // Compose this transaction with the previous one
            take_with(&mut self.changes, |changes| {
                changes.compose(transaction.changes().clone())
            });
        }
        success
    }
    /// Apply a [`Transaction`] to the [`Document`] to change its text.
    pub fn apply(&mut self, transaction: &Transaction, view_id: ViewId) -> bool {
        self.apply_inner(transaction, view_id, true)
    }

    /// Apply a [`Transaction`] to the [`Document`] to change its text
    /// without notifying the language servers. This is useful for temporary transactions
    /// that must not influence the server.
    pub fn apply_temporary(&mut self, transaction: &Transaction, view_id: ViewId) -> bool {
        self.apply_inner(transaction, view_id, false)
    }

    fn undo_redo_impl(&mut self, view: &mut View, count: usize, undo: bool) -> bool {
        if count == 0 {
            return true;
        }
        if undo {
            self.append_changes_to_history(view);
        } else if !self.changes.is_empty() {
            return false;
        }
        view.sync_changes(self);
        let history = self.history.get_mut();
        let initial_revision = history.current_revision();
        let mut transactions = Vec::new();
        for _ in 0..count {
            let Some(transaction) = (if undo { history.undo() } else { history.redo() }) else {
                break;
            };
            transactions.push(transaction.clone());
        }
        let complete = transactions.len() == count;
        self.apply_history_steps(view, &transactions, initial_revision) && complete
    }

    /// Undo the last modification to the [`Document`]. Returns whether the undo was successful.
    pub fn undo(&mut self, view: &mut View) -> bool {
        self.undo_steps(view, 1)
    }

    /// Redo the last modification to the [`Document`]. Returns whether the redo was successful.
    pub fn redo(&mut self, view: &mut View) -> bool {
        self.redo_steps(view, 1)
    }

    /// Undo up to `count` revisions. Returns whether the full count was reached.
    pub fn undo_steps(&mut self, view: &mut View, count: usize) -> bool {
        self.undo_redo_impl(view, count, true)
    }

    /// Redo up to `count` revisions. Returns whether the full count was reached.
    pub fn redo_steps(&mut self, view: &mut View, count: usize) -> bool {
        self.undo_redo_impl(view, count, false)
    }

    /// Creates a reference counted snapshot (called savpepoint) of the document.
    ///
    /// The snapshot will remain valid (and updated) idenfinitly as long as ereferences to it exist.
    /// Restoring the snapshot will restore the selection and the contents of the document to
    /// the state it had when this function was called.
    pub fn savepoint(&mut self, view: &View) -> Arc<SavePoint> {
        let revert = Transaction::new(self.text()).with_selection(self.selection(view.id).clone());
        // check if there is already an existing (identical) savepoint around
        if let Some(savepoint) = self
            .savepoints
            .iter()
            .rev()
            .find_map(|savepoint| savepoint.upgrade())
        {
            let transaction = savepoint.revert.lock();
            if savepoint.view == view.id
                && transaction.changes().is_empty()
                && transaction.selection() == revert.selection()
            {
                drop(transaction);
                return savepoint;
            }
        }
        let savepoint = Arc::new(SavePoint {
            view: view.id,
            revert: Mutex::new(revert),
        });
        self.savepoints.push(Arc::downgrade(&savepoint));
        savepoint
    }

    pub fn restore(&mut self, view: &mut View, savepoint: &SavePoint, emit_lsp_notification: bool) {
        assert_eq!(
            savepoint.view, view.id,
            "Savepoint must not be used with a different view!"
        );
        // search and remove savepoint using a ptr comparison
        // this avoids a deadlock as we need to lock the mutex
        let savepoint_idx = self
            .savepoints
            .iter()
            .position(|savepoint_ref| std::ptr::eq(savepoint_ref.as_ptr(), savepoint))
            .expect("Savepoint must belong to this document");

        let savepoint_ref = self.savepoints.remove(savepoint_idx);
        let mut revert = savepoint.revert.lock();
        self.apply_inner(&revert, view.id, emit_lsp_notification);
        *revert = Transaction::new(self.text()).with_selection(self.selection(view.id).clone());
        self.savepoints.push(savepoint_ref)
    }

    fn earlier_later_impl(&mut self, view: &mut View, uk: UndoKind, earlier: bool) -> bool {
        if earlier {
            self.append_changes_to_history(view);
        } else if !self.changes.is_empty() {
            return false;
        }
        view.sync_changes(self);
        let history = self.history.get_mut();
        let initial_revision = history.current_revision();
        let transactions = if earlier {
            history.earlier(uk)
        } else {
            history.later(uk)
        };
        self.apply_history_steps(view, &transactions, initial_revision)
    }

    fn apply_history_steps(
        &mut self,
        view: &mut View,
        transactions: &[Transaction],
        initial_revision: usize,
    ) -> bool {
        if transactions.is_empty() {
            return false;
        }

        let original = self.text.clone();
        let mut combined: Option<Cow<'_, ChangeSet>> = None;
        let mut diagnostics = DiagnosticChanges::default();
        let mut selection_changed = false;
        let mut colors = (transactions.len() > 1)
            .then(|| self.color_swatches.as_ref().map(HistoryColorRanges::new))
            .flatten();
        for transaction in transactions {
            let before = self.text.clone();
            let changes = transaction.changes();
            if !changes.is_empty() {
                if !changes.apply(&mut self.text) {
                    // History steps are contiguous. A length mismatch can only
                    // occur at entry, before any text has been mapped.
                    debug_assert!(combined.is_none());
                    let history = self.history.get_mut();
                    let current = history.current_revision();
                    if current > initial_revision {
                        history.earlier(UndoKind::Steps(current - initial_revision));
                    } else {
                        history.later(UndoKind::Steps(initial_revision - current));
                    }
                    return false;
                }
                self.map_edit_state(&before, changes, &mut diagnostics);
                if let Some(colors) = &mut colors {
                    colors.map(changes);
                }
                combined = Some(match combined {
                    Some(previous) => Cow::Owned(previous.into_owned().compose(changes.clone())),
                    None => Cow::Borrowed(changes),
                });
            }
            if let Some(selection) = transaction.selection() {
                self.restore_transaction_selection(view.id, selection, changes.is_empty());
                selection_changed = true;
            }
            // Jump-list anchors also have affinities and must see each rope.
            view.apply(transaction, self);
        }
        self.changes = ChangeSet::new(self.text.slice(..));
        if let Some(changes) = combined {
            if let (Some(tracked), Some(colors)) = (colors, &mut self.color_swatches) {
                tracked.retain_survivors(colors);
            }
            self.finish_edit(&original, &changes, view.id, true, diagnostics);
        }
        if selection_changed {
            helix_event::dispatch(SelectionDidChange {
                doc: self,
                view: view.id,
            });
        }
        true
    }

    /// Undo modifications to the [`Document`] according to `uk`.
    pub fn earlier(&mut self, view: &mut View, uk: UndoKind) -> bool {
        self.earlier_later_impl(view, uk, true)
    }

    /// Redo modifications to the [`Document`] according to `uk`.
    pub fn later(&mut self, view: &mut View, uk: UndoKind) -> bool {
        self.earlier_later_impl(view, uk, false)
    }

    /// Commit pending changes to history
    pub fn append_changes_to_history(&mut self, view: &mut View) {
        if self.changes.is_empty() {
            return;
        }

        let new_changeset = ChangeSet::new(self.text().slice(..));
        let changes = std::mem::replace(&mut self.changes, new_changeset);
        // Instead of doing this messy merge we could always commit, and based on transaction
        // annotations either add a new layer or compose into the previous one.
        let transaction =
            Transaction::from(changes).with_selection(self.selection(view.id).clone());

        // HAXX: we need to reconstruct the state as it was before the changes..
        let old_state = self.old_state.take().expect("no old_state available");

        let mut history = self.history.take();
        history.commit_revision(&transaction, &old_state);
        self.history.set(history);

        // Update jumplist entries in the view.
        view.apply(&transaction, self);
    }

    pub fn id(&self) -> DocumentId {
        self.id
    }

    /// If there are unsaved modifications.
    pub fn is_modified(&self) -> bool {
        let history = self.history.take();
        let current_revision = history.current_revision();
        self.history.set(history);
        log::debug!(
            "id {} modified - last saved: {}, current: {}",
            self.id,
            self.last_saved_revision,
            current_revision
        );
        current_revision != self.last_saved_revision || !self.changes.is_empty()
    }

    /// Save modifications to history, and so [`Self::is_modified`] will return false.
    pub fn reset_modified(&mut self) {
        let history = self.history.take();
        let current_revision = history.current_revision();
        self.history.set(history);
        self.last_saved_revision = current_revision;
    }

    /// Set the document's latest saved revision to the given one.
    pub fn set_last_saved_revision(&mut self, rev: usize, save_time: SystemTime) {
        log::debug!(
            "doc {} revision updated {} -> {}",
            self.id,
            self.last_saved_revision,
            rev
        );
        self.last_saved_revision = rev;
        self.last_saved_time = save_time;
    }

    /// Get the document's latest saved revision.
    pub fn get_last_saved_revision(&mut self) -> usize {
        self.last_saved_revision
    }

    /// Get the current revision number
    pub fn get_current_revision(&mut self) -> usize {
        self.history.get_mut().current_revision()
    }

    /// Corresponding language scope name. Usually `source.<lang>`.
    pub fn language_scope(&self) -> Option<&str> {
        self.language
            .as_ref()
            .map(|language| language.scope.as_str())
    }

    /// Language name for the document. Corresponds to the `name` key in
    /// `languages.toml` configuration.
    pub fn language_name(&self) -> Option<&str> {
        self.language
            .as_ref()
            .map(|language| language.language_id.as_str())
    }

    /// Language ID for the document. Either the `language-id`,
    /// or the document language name if no `language-id` has been specified.
    pub fn language_id(&self) -> Option<&str> {
        self.language_config()?
            .language_server_language_id
            .as_deref()
            .or_else(|| self.language_name())
    }

    /// Corresponding [`LanguageConfiguration`].
    pub fn language_config(&self) -> Option<&LanguageConfiguration> {
        self.language.as_deref()
    }

    /// The language configuration of the injection layer at `byte_pos`,
    /// so language-specific behavior follows embedded languages. Falls back to the
    /// document's root language config when there is no syntax tree.
    pub fn language_config_at<'a>(
        &'a self,
        loader: &'a syntax::Loader,
        byte_pos: usize,
    ) -> Option<&'a LanguageConfiguration> {
        match self.syntax() {
            Some(syntax) => {
                let layer = syntax.layer_for_byte_range(byte_pos as u32, byte_pos as u32);
                Some(&**loader.language(syntax.layer(layer).language).config())
            }
            None => self.language_config(),
        }
    }

    /// Current document version, incremented at each change.
    pub fn version(&self) -> i32 {
        self.version
    }

    pub fn word_completion_enabled(&self) -> bool {
        self.language_config()
            .and_then(|lang_config| lang_config.word_completion.and_then(|c| c.enable))
            .unwrap_or_else(|| self.config.load().word_completion.enable)
    }

    pub fn path_completion_enabled(&self) -> bool {
        self.language_config()
            .and_then(|lang_config| lang_config.path_completion)
            .unwrap_or_else(|| self.config.load().path_completion)
    }

    /// maintains the order as configured in the language_servers TOML array
    pub fn language_servers(&self) -> impl Iterator<Item = &helix_lsp::Client> {
        self.language_config().into_iter().flat_map(move |config| {
            config.language_servers.iter().filter_map(move |features| {
                let ls = &**self.language_servers.get(&features.name)?;
                if ls.is_initialized() {
                    Some(ls)
                } else {
                    None
                }
            })
        })
    }

    pub fn remove_language_server_by_name(&mut self, name: &str) -> Option<Arc<Client>> {
        self.language_servers.remove(name)
    }

    pub fn language_servers_with_feature(
        &self,
        feature: LanguageServerFeature,
    ) -> impl Iterator<Item = &helix_lsp::Client> {
        self.language_config().into_iter().flat_map(move |config| {
            config.language_servers.iter().filter_map(move |features| {
                let ls = &**self.language_servers.get(&features.name)?;
                if ls.is_initialized()
                    && ls.supports_feature(feature)
                    && features.has_feature(feature)
                {
                    Some(ls)
                } else {
                    None
                }
            })
        })
    }

    pub fn supports_language_server(&self, id: LanguageServerId) -> bool {
        self.language_servers().any(|l| l.id() == id)
    }

    pub fn servers_to_load(&self) -> bool {
        self.language_config()
            .map(|lang| !lang.language_servers.is_empty() || lang.debugger.is_some())
            .unwrap_or(false)
    }

    pub fn diff_handle(&self) -> Option<&DiffHandle> {
        self.diff_handle.as_ref()
    }

    /// Intialize/updates the differ for this document with a new base.
    pub fn set_diff_base(&mut self, diff_base: Vec<u8>) {
        if let Ok((diff_base, ..)) = from_reader(&mut diff_base.as_slice(), Some(self.encoding)) {
            self.set_diff_base_rope(Some(diff_base));
        } else {
            self.diff_handle = None;
        }
    }

    pub(crate) fn set_diff_base_rope(&mut self, diff_base: Option<Rope>) {
        match (diff_base, &self.diff_handle) {
            (Some(diff_base), Some(differ)) => {
                differ.update_diff_base(diff_base);
            }
            (Some(diff_base), None) => {
                self.diff_handle = Some(DiffHandle::new(diff_base, self.text.clone()));
            }
            (None, _) => self.diff_handle = None,
        }
    }

    pub(crate) fn decode_diff_base(
        diff_base: Vec<u8>,
        encoding: &'static Encoding,
        cancel: &helix_event::TaskHandle,
    ) -> Option<Rope> {
        struct Reader<'a> {
            bytes: &'a [u8],
            cancel: &'a helix_event::TaskHandle,
        }
        impl std::io::Read for Reader<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                if self.cancel.is_canceled() {
                    return Err(std::io::Error::other("VCS preparation canceled"));
                }
                let len = buffer.len().min(64 * 1024);
                self.bytes.read(&mut buffer[..len])
            }
        }
        from_reader(
            &mut Reader {
                bytes: &diff_base,
                cancel,
            },
            Some(encoding),
        )
        .ok()
        .map(|(rope, ..)| rope)
    }

    pub fn version_control_head(&self) -> Option<Arc<Box<str>>> {
        self.version_control_head.as_ref().map(|a| a.load_full())
    }

    pub fn set_version_control_head(
        &mut self,
        version_control_head: Option<Arc<ArcSwap<Box<str>>>>,
    ) {
        self.version_control_head = version_control_head;
    }

    #[inline]
    /// Tree-sitter AST tree
    pub fn syntax(&self) -> Option<&Syntax> {
        self.syntax.as_ref()
    }

    /// The width that the tab character is rendered at
    pub fn tab_width(&self) -> usize {
        self.editor_config
            .tab_width
            .map(|n| n.get() as usize)
            .unwrap_or_else(|| {
                self.language_config()
                    .and_then(|config| config.indent.as_ref())
                    .map_or(DEFAULT_TAB_WIDTH, |config| config.tab_width)
            })
    }

    // The width (in spaces) of a level of indentation.
    pub fn indent_width(&self) -> usize {
        self.indent_style.indent_width(self.tab_width())
    }

    /// Whether the document should have a trailing line ending appended on save.
    pub fn insert_final_newline(&self) -> bool {
        self.editor_config
            .insert_final_newline
            .unwrap_or_else(|| self.config.load().insert_final_newline)
    }

    /// Whether the document should trim whitespace preceding line endings on save.
    pub fn trim_trailing_whitespace(&self) -> bool {
        self.editor_config
            .trim_trailing_whitespace
            .unwrap_or_else(|| self.config.load().trim_trailing_whitespace)
    }

    pub fn changes(&self) -> &ChangeSet {
        &self.changes
    }

    #[inline]
    /// File path on disk.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// File path as a URL.
    pub fn url(&self) -> Option<Url> {
        Url::from_file_path(self.path()?).ok()
    }

    pub fn uri(&self) -> Option<helix_core::Uri> {
        Some(self.path()?.into())
    }

    #[inline]
    pub fn text(&self) -> &Rope {
        &self.text
    }

    /// Raw document coordinates, with reusable grapheme-column checkpoints.
    pub fn coords_at_pos(&self, pos: usize) -> helix_core::Position {
        self.grapheme_position_cache
            .coords_at_pos(self.text.slice(..), pos)
    }

    #[inline]
    pub fn selection(&self, view_id: ViewId) -> &Selection {
        &self.selections[&view_id]
    }

    #[inline]
    pub fn selections(&self) -> &HashMap<ViewId, Selection> {
        &self.selections
    }

    fn view_data(&self, view_id: ViewId) -> &ViewData {
        self.view_data
            .get(&view_id)
            .expect("This should only be called after ensure_view_init")
    }

    fn view_data_mut(&mut self, view_id: ViewId) -> &mut ViewData {
        self.view_data.entry(view_id).or_default()
    }

    pub(crate) fn get_view_offset(&self, view_id: ViewId) -> Option<ViewPosition> {
        Some(self.view_data.get(&view_id)?.view_position)
    }

    pub fn view_offset(&self, view_id: ViewId) -> ViewPosition {
        self.view_data(view_id).view_position
    }

    pub fn set_view_offset(&mut self, view_id: ViewId, new_offset: ViewPosition) {
        self.view_data_mut(view_id).view_position = new_offset;
    }

    pub fn relative_path(&self) -> Option<&Path> {
        self.relative_path
            .get_or_init(|| {
                self.path
                    .as_ref()
                    .map(|path| helix_stdx::path::get_relative_path(path).to_path_buf())
            })
            .as_deref()
    }

    /// The workspace root for this document — the nearest ancestor that contains a `.git`, `.svn`,
    /// `.jj`, or `.helix`. Falls back to the current working directory's workspace when the
    /// document has no path (scratch buffers). Lazily memoised on first call.
    pub fn workspace_root(&self) -> &Path {
        self.workspace_root
            .get_or_init(|| match self.path.as_deref() {
                Some(p) => p
                    .parent()
                    .map(|dir| helix_loader::find_workspace_in(dir).0)
                    .unwrap_or_else(|| helix_loader::find_workspace().0),
                None => helix_loader::find_workspace().0,
            })
    }

    pub fn display_name(&self) -> Cow<'_, str> {
        self.relative_path()
            .map_or_else(|| SCRATCH_BUFFER_NAME.into(), |path| path.to_string_lossy())
    }

    // transact(Fn) ?

    // -- LSP methods

    #[inline]
    pub fn identifier(&self) -> lsp::TextDocumentIdentifier {
        lsp::TextDocumentIdentifier::new(self.url().unwrap())
    }

    pub fn versioned_identifier(&self) -> lsp::VersionedTextDocumentIdentifier {
        lsp::VersionedTextDocumentIdentifier::new(self.url().unwrap(), self.version)
    }

    pub fn position(
        &self,
        view_id: ViewId,
        offset_encoding: helix_lsp::OffsetEncoding,
    ) -> lsp::Position {
        let text = self.text();

        helix_lsp::util::pos_to_lsp_pos(
            text,
            self.selection(view_id).primary().cursor(text.slice(..)),
            offset_encoding,
        )
    }

    pub fn lsp_diagnostic_to_diagnostic(
        text: &Rope,
        language_config: Option<&LanguageConfiguration>,
        diagnostic: &helix_lsp::lsp::Diagnostic,
        provider: DiagnosticProvider,
        offset_encoding: helix_lsp::OffsetEncoding,
    ) -> Option<Diagnostic> {
        use helix_core::diagnostic::{Range, Severity::*};

        // TODO: convert inside server
        let start =
            if let Some(start) = lsp_pos_to_pos(text, diagnostic.range.start, offset_encoding) {
                start
            } else {
                log::warn!("lsp position out of bounds - {:?}", diagnostic);
                return None;
            };

        let end = if let Some(end) = lsp_pos_to_pos(text, diagnostic.range.end, offset_encoding) {
            end
        } else {
            log::warn!("lsp position out of bounds - {:?}", diagnostic);
            return None;
        };

        let severity = diagnostic.severity.and_then(|severity| match severity {
            lsp::DiagnosticSeverity::ERROR => Some(Error),
            lsp::DiagnosticSeverity::WARNING => Some(Warning),
            lsp::DiagnosticSeverity::INFORMATION => Some(Info),
            lsp::DiagnosticSeverity::HINT => Some(Hint),
            severity => {
                log::error!("unrecognized diagnostic severity: {:?}", severity);
                None
            }
        });

        if let Some(lang_conf) = language_config {
            if let Some(severity) = severity {
                if severity < lang_conf.diagnostic_severity {
                    return None;
                }
            }
        };
        use helix_core::diagnostic::{DiagnosticTag, NumberOrString};

        let code = match diagnostic.code.clone() {
            Some(x) => match x {
                lsp::NumberOrString::Number(x) => Some(NumberOrString::Number(x)),
                lsp::NumberOrString::String(x) => Some(NumberOrString::String(x)),
            },
            None => None,
        };

        let tags = if let Some(tags) = &diagnostic.tags {
            let new_tags = tags
                .iter()
                .filter_map(|tag| match *tag {
                    lsp::DiagnosticTag::DEPRECATED => Some(DiagnosticTag::Deprecated),
                    lsp::DiagnosticTag::UNNECESSARY => Some(DiagnosticTag::Unnecessary),
                    _ => None,
                })
                .collect();

            new_tags
        } else {
            Vec::new()
        };

        let ends_at_word =
            start != end && end != 0 && text.get_char(end - 1).is_some_and(char_is_word);
        let starts_at_word = start != end && text.get_char(start).is_some_and(char_is_word);

        Some(Diagnostic {
            range: Range { start, end },
            ends_at_word,
            starts_at_word,
            zero_width: start == end,
            line: diagnostic.range.start.line as usize,
            message: diagnostic.message.clone(),
            severity,
            code,
            tags,
            source: diagnostic.source.clone(),
            data: diagnostic.data.clone(),
            provider,
        })
    }

    #[inline]
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    /// Reuse message dimensions across redraws and harmless diagnostic remaps.
    /// Keys own the complete message, so replacements cannot reuse stale layouts.
    /// Retention is limited to 128 messages, 2 MiB of text, and four layouts each.
    pub fn diagnostic_message_dimensions(
        &self,
        message: &str,
        format: &TextFormat,
    ) -> (usize, u16) {
        self.diagnostic_message_dimensions
            .lock()
            .get(message, format)
    }

    pub fn diagnostic_snapshot(&self) -> &DiagnosticSnapshot {
        self.diagnostic_snapshot
            .get_or_init(|| self.build_diagnostic_snapshot())
    }

    pub fn diagnostics_generation(&self) -> u64 {
        self.diagnostics_generation
    }

    pub(crate) fn diagnostics_layout_generation(&self) -> u64 {
        self.diagnostics_layout_generation
    }

    fn map_diagnostics(
        &mut self,
        old_doc: &Rope,
        changes: &ChangeSet,
        first_change: usize,
        result: &mut DiagnosticChanges,
    ) {
        let trailing = match changes.changes().last() {
            Some(helix_core::Operation::Retain(n)) => *n,
            _ => 0,
        };
        let new_suffix = self.text.len_chars() - trailing;
        let line_delta = self.text.len_lines() as isize - old_doc.len_lines() as isize;
        if self
            .diagnostics
            .first()
            .is_some_and(|d| d.range.start > old_doc.len_chars() - trailing)
        {
            // All endpoints are strictly inside the final retain. Their order,
            // affinities and relative line numbers are unchanged.
            let char_delta = self.text.len_chars() as isize - old_doc.len_chars() as isize;
            if char_delta != 0 || line_delta != 0 {
                for diagnostic in &mut self.diagnostics {
                    diagnostic.range.start =
                        diagnostic.range.start.saturating_add_signed(char_delta);
                    diagnostic.range.end = diagnostic.range.end.saturating_add_signed(char_delta);
                    diagnostic.line = diagnostic.line.saturating_add_signed(line_delta);
                }
                self.diagnostic_max_end = self.diagnostic_max_end.saturating_add_signed(char_delta);
                result.changed = true;
            }
            return;
        }
        // map diagnostics over changes too
        changes.update_positions(self.diagnostics.iter_mut().map(|diagnostic| {
            let assoc = if diagnostic.starts_at_word {
                Assoc::BeforeWord
            } else {
                Assoc::After
            };
            (&mut diagnostic.range.start, assoc)
        }));
        changes.update_positions(self.diagnostics.iter_mut().filter_map(|diagnostic| {
            if diagnostic.zero_width {
                // for zero width diagnostics treat the diagnostic as a point
                // rather than a range
                return None;
            }
            let assoc = if diagnostic.ends_at_word {
                Assoc::AfterWord
            } else {
                Assoc::Before
            };
            Some((&mut diagnostic.range.end, assoc))
        }));
        self.diagnostic_max_end = 0;
        let mut removed_diagnostic_start = usize::MAX;
        self.diagnostics.retain_mut(|diagnostic| {
            if diagnostic.zero_width {
                diagnostic.range.end = diagnostic.range.start
            } else if diagnostic.range.start >= diagnostic.range.end {
                removed_diagnostic_start = removed_diagnostic_start.min(diagnostic.range.start);
                return false;
            }
            if diagnostic.range.start > new_suffix {
                diagnostic.line = diagnostic.line.saturating_add_signed(line_delta);
            } else if diagnostic.range.start >= first_change {
                diagnostic.line = self.text.char_to_line(diagnostic.range.start);
            }
            self.diagnostic_max_end = self.diagnostic_max_end.max(diagnostic.range.end);
            true
        });

        let removed = removed_diagnostic_start != usize::MAX;
        let mut reordered = false;
        for pair in self.diagnostics.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            if (a.range, a.severity, &a.provider) > (b.range, b.severity, &b.provider) {
                reordered = true;
                removed_diagnostic_start =
                    removed_diagnostic_start.min(a.range.start.min(b.range.start));
            }
        }
        if reordered {
            self.diagnostics.sort_by(|a, b| {
                (a.range, a.severity, &a.provider).cmp(&(b.range, b.severity, &b.provider))
            });
        }

        result.changed = true;
        result.removed |= removed;
        if removed_diagnostic_start != usize::MAX {
            result.annotation_start = Some(
                result
                    .annotation_start
                    .map_or(removed_diagnostic_start, |start| {
                        start.min(removed_diagnostic_start)
                    }),
            );
        }
    }

    fn refresh_diagnostic_snapshot(&mut self) {
        use helix_core::diagnostic::Severity;
        self.diagnostics_generation = self.diagnostics_generation.wrapping_add(1);
        self.diagnostic_snapshot.take();
        self.diagnostic_counts = DiagnosticCounts::default();
        self.diagnostic_max_end = 0;
        for diagnostic in &self.diagnostics {
            self.diagnostic_max_end = self.diagnostic_max_end.max(diagnostic.range.end);
            match diagnostic.severity {
                Some(Severity::Error) => self.diagnostic_counts.errors += 1,
                Some(Severity::Warning) => self.diagnostic_counts.warnings += 1,
                Some(Severity::Info) => self.diagnostic_counts.info += 1,
                Some(Severity::Hint) | None => self.diagnostic_counts.hints += 1,
            }
        }
    }

    pub fn diagnostic_counts(&self) -> DiagnosticCounts {
        self.diagnostic_counts
    }

    fn build_diagnostic_snapshot(&self) -> DiagnosticSnapshot {
        use helix_core::diagnostic::{DiagnosticTag, Severity};
        let mut ranges: [Vec<std::ops::Range<usize>>; 7] = std::array::from_fn(|_| Vec::new());
        let push = |ranges: &mut Vec<std::ops::Range<usize>>, diagnostic: &Diagnostic| match ranges
            .last_mut()
        {
            Some(previous) if diagnostic.range.start <= previous.end => {
                previous.end = previous.end.max(diagnostic.range.end);
            }
            _ => ranges.push(diagnostic.range.start..diagnostic.range.end),
        };
        for diagnostic in &self.diagnostics {
            let kind = match diagnostic.severity {
                Some(Severity::Hint) => DiagnosticHighlightKind::Hint,
                Some(Severity::Info) => DiagnosticHighlightKind::Info,
                Some(Severity::Warning) => DiagnosticHighlightKind::Warning,
                Some(Severity::Error) => DiagnosticHighlightKind::Error,
                None => DiagnosticHighlightKind::Default,
            };
            if diagnostic.tags.is_empty()
                || matches!(
                    diagnostic.severity,
                    Some(Severity::Warning | Severity::Error)
                )
            {
                push(&mut ranges[kind as usize], diagnostic);
            }
            for tag in &diagnostic.tags {
                let kind = match tag {
                    DiagnosticTag::Unnecessary => DiagnosticHighlightKind::Unnecessary,
                    DiagnosticTag::Deprecated => DiagnosticHighlightKind::Deprecated,
                };
                push(&mut ranges[kind as usize], diagnostic);
            }
        }
        DiagnosticSnapshot {
            counts: self.diagnostic_counts,
            ranges: ranges.map(Arc::new),
        }
    }

    pub fn replace_diagnostics(
        &mut self,
        diagnostics: impl IntoIterator<Item = Diagnostic>,
        unchanged_sources: &[String],
        provider: Option<&DiagnosticProvider>,
    ) {
        if unchanged_sources.is_empty() {
            if let Some(provider) = provider {
                self.diagnostics
                    .retain(|diagnostic| &diagnostic.provider != provider);
            } else {
                self.diagnostics.clear();
            }
        } else {
            self.diagnostics.retain(|d| {
                if provider.is_some_and(|provider| provider != &d.provider) {
                    return true;
                }

                if let Some(source) = &d.source {
                    unchanged_sources.contains(source)
                } else {
                    false
                }
            });
        }
        self.diagnostics.extend(diagnostics);
        self.diagnostics.sort_by(|a, b| {
            (a.range, a.severity, &a.provider).cmp(&(b.range, b.severity, &b.provider))
        });
        self.diagnostics_layout_generation = self.diagnostics_layout_generation.wrapping_add(1);
        self.refresh_diagnostic_snapshot();
    }

    /// clears diagnostics for a given language server id if set, otherwise all diagnostics are cleared
    pub fn clear_diagnostics_for_language_server(&mut self, id: LanguageServerId) {
        self.diagnostics
            .retain(|d| d.provider.language_server_id() != Some(id));
        self.diagnostics_layout_generation = self.diagnostics_layout_generation.wrapping_add(1);
        self.refresh_diagnostic_snapshot();
    }

    /// Get the document's auto pairs. If the document has a recognized
    /// language config with auto pairs configured, returns that;
    /// otherwise, falls back to the global auto pairs config. If the global
    /// config is false, then ignore language settings.
    pub fn auto_pairs<'a>(
        &'a self,
        editor: &'a Editor,
        loader: &'a syntax::Loader,
        view: &View,
    ) -> Option<&'a AutoPairs> {
        let global_config = (editor.auto_pairs).as_ref();

        // NOTE: If the user specifies the global auto pairs config as false, then
        //       we want to disable it globally regardless of language settings
        #[allow(clippy::question_mark)]
        {
            if global_config.is_none() {
                return None;
            }
        }

        self.syntax
            .as_ref()
            .and_then(|syntax| {
                let selection = self.selection(view.id).primary();
                let (start, end) = selection.into_byte_range(self.text().slice(..));
                let layer = syntax.layer_for_byte_range(start as u32, end as u32);

                let lang_config = loader.language(syntax.layer(layer).language).config();
                lang_config.auto_pairs.as_ref()
            })
            .or(global_config)
    }

    pub fn snippet_ctx(&self) -> SnippetRenderCtx {
        SnippetRenderCtx {
            // TODO snippet variable resolution
            resolve_var: Box::new(|_| None),
            tab_width: self.tab_width(),
            indent_style: self.indent_style,
            line_ending: self.line_ending.as_str(),
        }
    }

    pub fn text_width(&self) -> usize {
        self.editor_config
            .max_line_length
            .map(|n| n.get() as usize)
            .or_else(|| self.language_config().and_then(|config| config.text_width))
            .unwrap_or_else(|| self.config.load().text_width)
    }

    pub fn text_format(&self, mut viewport_width: u16, theme: Option<&Theme>) -> TextFormat {
        let config = self.config.load();
        let text_width = self.text_width();
        let mut soft_wrap_at_text_width = self
            .language_config()
            .and_then(|config| {
                config
                    .soft_wrap
                    .as_ref()
                    .and_then(|soft_wrap| soft_wrap.wrap_at_text_width)
            })
            .or(config.soft_wrap.wrap_at_text_width)
            .unwrap_or(false);
        if soft_wrap_at_text_width {
            // if the viewport is smaller than the specified
            // width then this setting has no effcet
            if text_width >= viewport_width as usize {
                soft_wrap_at_text_width = false;
            } else {
                viewport_width = text_width as u16;
            }
        }
        let config = self.config.load();
        let editor_soft_wrap = &config.soft_wrap;
        let language_soft_wrap = self
            .language
            .as_ref()
            .and_then(|config| config.soft_wrap.as_ref());
        let enable_soft_wrap = language_soft_wrap
            .and_then(|soft_wrap| soft_wrap.enable)
            .or(editor_soft_wrap.enable)
            .unwrap_or(false);
        let max_wrap = language_soft_wrap
            .and_then(|soft_wrap| soft_wrap.max_wrap)
            .or(config.soft_wrap.max_wrap)
            .unwrap_or(20);
        let max_indent_retain = language_soft_wrap
            .and_then(|soft_wrap| soft_wrap.max_indent_retain)
            .or(editor_soft_wrap.max_indent_retain)
            .unwrap_or(40);
        let wrap_indicator = language_soft_wrap
            .and_then(|soft_wrap| soft_wrap.wrap_indicator.clone())
            .or_else(|| config.soft_wrap.wrap_indicator.clone())
            .unwrap_or_else(|| "↪ ".into());
        let tab_width = self.tab_width() as u16;
        TextFormat {
            soft_wrap: enable_soft_wrap && viewport_width > 10,
            tab_width,
            max_wrap: max_wrap.min(viewport_width / 4),
            max_indent_retain: max_indent_retain.min(viewport_width * 2 / 5),
            // avoid spinning forever when the window manager
            // sets the size to something tiny
            viewport_width,
            wrap_indicator: wrap_indicator.into_boxed_str(),
            wrap_indicator_highlight: theme
                .and_then(|theme| theme.find_highlight("ui.virtual.wrap")),
            soft_wrap_at_text_width,
            checkpoint_cache: Some(self.formatter_cache.clone()),
        }
    }

    /// Starts a request unless cached or pending hints already cover the viewport.
    pub fn request_inlay_hints(
        &mut self,
        view: ViewId,
        id: DocumentInlayHintsId,
        visible: DocumentInlayHintsId,
    ) -> Option<TaskHandle> {
        if self
            .inlay_hints(view)
            .is_some_and(|hints| hints.id.covers(&visible))
        {
            if let Some(pending) = self.inlay_hint_requests.get_mut(&view) {
                if !pending.id.covers(&visible) {
                    pending.controller.cancel();
                }
            }
            return None;
        }
        let pending = self
            .inlay_hint_requests
            .entry(view)
            .or_insert_with(|| InlayHintRequest {
                id,
                controller: TaskController::new(),
            });
        if pending.controller.is_running() && pending.id.covers(&visible) {
            return None;
        }
        pending.id = id;
        Some(pending.controller.restart())
    }

    /// Set the inlay hints for this document and `view_id`.
    pub fn set_inlay_hints(&mut self, view_id: ViewId, mut inlay_hints: DocumentInlayHints) {
        inlay_hints.refresh_layout_keys();
        self.inlay_hints.insert(view_id, inlay_hints);
    }

    pub fn set_jump_labels(&mut self, view_id: ViewId, labels: Vec<Overlay>) {
        self.jump_labels.insert(view_id, labels);
    }

    pub fn remove_jump_labels(&mut self, view_id: ViewId) {
        self.jump_labels.remove(&view_id);
    }

    pub fn set_document_highlights(
        &mut self,
        view_id: ViewId,
        mut ranges: Vec<std::ops::Range<usize>>,
    ) {
        // Shared overlays use binary search, so normalize at the publication
        // boundary even for callers other than the LSP handler.
        if !ranges.is_sorted_by_key(|range| (range.start, range.end)) {
            ranges.sort_unstable_by_key(|range| (range.start, range.end));
        }
        let mut written = 0;
        for read in 0..ranges.len() {
            let range = ranges[read].clone();
            if range.start >= range.end {
                continue;
            }
            if written != 0 && range.start <= ranges[written - 1].end {
                ranges[written - 1].end = ranges[written - 1].end.max(range.end);
            } else {
                ranges[written] = range;
                written += 1;
            }
        }
        ranges.truncate(written);
        if ranges.is_empty() {
            self.document_highlights.remove(&view_id);
        } else {
            self.document_highlights.insert(
                view_id,
                DocumentHighlights {
                    ranges: Arc::new(ranges),
                },
            );
        }
    }

    pub fn clear_document_highlights(&mut self, view_id: ViewId) {
        self.document_highlights.remove(&view_id);
    }

    pub fn clear_all_document_highlights(&mut self) {
        self.document_highlights.clear();
        self.document_highlight_controllers.clear();
    }

    pub fn document_highlights(&self, view_id: ViewId) -> Option<&[std::ops::Range<usize>]> {
        self.document_highlights
            .get(&view_id)
            .map(|highlights| highlights.ranges.as_slice())
    }

    pub fn document_highlight_ranges(
        &self,
        view_id: ViewId,
    ) -> Option<&Arc<Vec<std::ops::Range<usize>>>> {
        self.document_highlights
            .get(&view_id)
            .map(|highlights| &highlights.ranges)
    }

    pub fn document_links(&self) -> &[DocumentLink] {
        &self.document_links
    }

    pub fn document_link_ranges(&self) -> &Arc<Vec<std::ops::Range<usize>>> {
        &self.document_link_ranges
    }

    pub fn set_document_links(&mut self, mut links: Vec<DocumentLink>) {
        links.sort_by_key(|link| (link.start, link.end));
        self.document_links = links;
        self.refresh_document_link_ranges();
    }

    pub fn map_document_links(&mut self, changes: &ChangeSet) {
        if self.document_links.is_empty() {
            return;
        }
        changes.update_positions(self.document_links.iter_mut().flat_map(|link| {
            [
                (&mut link.start, Assoc::After),
                (&mut link.end, Assoc::After),
            ]
        }));
        self.refresh_document_link_ranges();
    }

    fn refresh_document_link_ranges(&mut self) {
        let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
        for link in &self.document_links {
            if link.start >= link.end {
                continue;
            }
            match ranges.last_mut() {
                Some(previous) if link.start <= previous.end => {
                    previous.end = previous.end.max(link.end)
                }
                _ => ranges.push(link.start..link.end),
            }
        }
        self.document_link_ranges = Arc::new(ranges);
    }

    pub fn document_highlight_controller(&mut self, view_id: ViewId) -> &mut TaskController {
        self.document_highlight_controllers
            .entry(view_id)
            .or_default()
    }

    pub fn set_code_action_hints(&mut self, view_id: ViewId) {
        self.code_action_hints.insert(view_id);
    }

    pub fn clear_code_action_hints(&mut self, view_id: ViewId) {
        self.code_action_hints.remove(&view_id);
    }

    pub fn clear_all_code_action_hints(&mut self) {
        self.code_action_hints.clear();
        self.code_action_controllers.clear();
    }

    pub fn code_action_hints(&self, view_id: ViewId) -> bool {
        self.code_action_hints.contains(&view_id)
    }

    pub fn code_action_controller(&mut self, view_id: ViewId) -> &mut TaskController {
        self.code_action_controllers.entry(view_id).or_default()
    }

    /// Get the inlay hints for this document and `view_id`.
    pub fn inlay_hints(&self, view_id: ViewId) -> Option<&DocumentInlayHints> {
        self.inlay_hints.get(&view_id)
    }

    /// Completely removes all the inlay hints saved for the document, dropping them to free memory
    /// (since it often means inlay hints have been fully deactivated).
    pub fn reset_all_inlay_hints(&mut self) {
        self.inlay_hints = Default::default();
        self.inlay_hint_requests.clear();
    }

    pub fn has_language_server_with_feature(&self, feature: LanguageServerFeature) -> bool {
        self.language_servers_with_feature(feature).next().is_some()
    }
}

#[derive(Debug, Default)]
pub struct ViewData {
    view_position: ViewPosition,
    selection_generation: u64,
}

#[derive(Clone, Debug)]
pub enum FormatterError {
    SpawningFailed {
        command: String,
        error: std::io::ErrorKind,
    },
    BrokenStdin,
    WaitForOutputFailed,
    InvalidUtf8Output,
    NonZeroExitStatus(Option<String>),
}

impl std::error::Error for FormatterError {}

impl Display for FormatterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SpawningFailed { command, error } => {
                write!(f, "Failed to spawn formatter {}: {:?}", command, error)
            }
            Self::BrokenStdin => write!(f, "Could not write to formatter stdin"),
            Self::WaitForOutputFailed => write!(f, "Waiting for formatter output failed"),
            Self::InvalidUtf8Output => write!(f, "Invalid UTF-8 formatter output"),
            Self::NonZeroExitStatus(Some(output)) => write!(f, "Formatter error: {}", output),
            Self::NonZeroExitStatus(None) => {
                write!(f, "Formatter exited with non zero exit status")
            }
        }
    }
}

#[cfg(test)]
mod test {
    use arc_swap::ArcSwap;

    use super::*;

    fn document_for_save(path: &Path) -> Document {
        let mut doc = Document::from(
            Rope::from_str("first\n"),
            None,
            Arc::new(ArcSwap::from_pointee(Config::default())),
            Arc::new(ArcSwap::from_pointee(syntax::Loader::default())),
        );
        doc.set_path(Some(path));
        doc
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn atomic_save_replaces_the_file_and_preserves_permissions() {
        use std::io::Read;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, "original\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let mut original = std::fs::File::open(&path).unwrap();
        let mut doc = document_for_save(&path);
        doc.save::<&Path>(None, true).unwrap().await.unwrap();

        let mut contents = String::new();
        original.read_to_string(&mut contents).unwrap();
        assert_eq!(contents, "original\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first\n");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    #[cfg(all(unix, not(target_os = "android")))]
    #[tokio::test]
    async fn atomic_save_keeps_hard_link_identity() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let link = dir.path().join("link");
        std::fs::write(&path, "original\n").unwrap();
        std::fs::hard_link(&path, &link).unwrap();
        let inode = std::fs::metadata(&path).unwrap().ino();

        let mut doc = document_for_save(&link);
        doc.save::<&Path>(None, true).unwrap().await.unwrap();

        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(std::fs::metadata(&link).unwrap().ino(), inode);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first\n");
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "first\n");
    }

    #[tokio::test]
    async fn atomic_save_leaves_the_destination_untouched_on_write_failure() {
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, "original\n").unwrap();
        let error = replace_file_atomically(&path, async |temporary| {
            temporary.write_all(b"partial output").await?;
            temporary.flush().await?;
            assert_eq!(std::fs::read_to_string(&path)?, "original\n");
            bail!("injected write failure")
        })
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "injected write failure");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "original\n");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn history_batches_match_single_steps_and_publish_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let batched_id = DocumentId::new(73_021);
        let publications = Arc::new(AtomicUsize::new(0));
        let count = publications.clone();
        helix_event::register_event::<DocumentDidChange>();
        helix_event::register_hook!(move |event: &mut DocumentDidChange<'_>| {
            if event.doc.id() == batched_id {
                let mut replay = event.old_text.clone();
                assert!(event.changes.apply(&mut replay));
                assert_eq!(&replay, event.doc.text());
                count.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        });

        let loader = Arc::new(ArcSwap::from_pointee(
            helix_core::config::default_lang_loader(),
        ));
        let mut ids = slotmap::SlotMap::<ViewId, ()>::with_key();
        let active = ids.insert(());
        let other = ids.insert(());
        let fixture = |id| {
            let mut doc = Document::from(
                Rope::from_str("fn main() {\n    let base = 1;\n}\n"),
                None,
                Arc::new(ArcSwap::from_pointee(Config::default())),
                loader.clone(),
            );
            doc.id = id;
            doc.set_language_by_language_id("rust", &loader.load())
                .unwrap();
            let mut view = View::new(id, Default::default());
            view.id = active;
            doc.ensure_view_init(active);
            doc.ensure_view_init(other);
            for step in 0..20 {
                let pos = doc.text().line_to_char(1);
                let change = if step % 4 == 1 {
                    (pos, doc.text().line_to_char(2), None)
                } else {
                    (
                        pos,
                        pos,
                        Some(format!("    let step_{step} = {step};\n").into()),
                    )
                };
                let edit = Transaction::change(doc.text(), std::iter::once(change))
                    .with_selection(Selection::point(pos));
                assert!(doc.apply(&edit, active));
                doc.append_changes_to_history(&mut view);
            }
            doc.set_selection(other, Selection::single(12, 21));
            doc.set_view_offset(
                other,
                ViewPosition {
                    anchor: 20,
                    ..Default::default()
                },
            );
            view.push_jump(&mut doc, (id, Selection::single(12, 20)));
            (doc, view)
        };
        let diagnose = |doc: &mut Document| {
            let pos = doc.text().line_to_char(doc.text().len_lines() - 3);
            let diagnostics = [12, pos].map(|start| Diagnostic {
                range: helix_core::diagnostic::Range {
                    start,
                    end: start + 5,
                },
                ends_at_word: false,
                starts_at_word: false,
                zero_width: false,
                line: doc.text().char_to_line(start),
                message: String::new(),
                severity: None,
                code: None,
                source: None,
                data: None,
                tags: Vec::new(),
                provider: DiagnosticProvider::Lsp {
                    server_id: LanguageServerId::default(),
                    identifier: None,
                },
            });
            doc.replace_diagnostics(diagnostics, &[], None);
        };
        let (mut batched, mut batch_view) = fixture(batched_id);
        let (mut stepped, mut step_view) = fixture(DocumentId::new(73_022));
        let saved_text = batched.text().clone();
        let savepoint = batched.savepoint(&batch_view);
        for operation in 0..4 {
            diagnose(&mut batched);
            diagnose(&mut stepped);
            publications.store(0, Ordering::Relaxed);
            let version = batched.version();
            let diagnostics_generation = batched.diagnostics_generation();
            for _ in 0..20 {
                assert!(match operation {
                    0 => stepped.undo(&mut step_view),
                    1 => stepped.redo(&mut step_view),
                    2 => stepped.earlier(&mut step_view, UndoKind::Steps(1)),
                    _ => stepped.later(&mut step_view, UndoKind::Steps(1)),
                });
            }
            assert!(match operation {
                0 => batched.undo_steps(&mut batch_view, 20),
                1 => batched.redo_steps(&mut batch_view, 20),
                2 => batched.earlier(&mut batch_view, UndoKind::Steps(20)),
                _ => batched.later(&mut batch_view, UndoKind::Steps(20)),
            });

            assert_eq!(batched.version(), version + 1);
            assert_eq!(batched.diagnostics_generation(), diagnostics_generation + 1);
            assert_eq!(publications.load(Ordering::Relaxed), 1);
            assert_eq!(
                batched.get_current_revision(),
                stepped.get_current_revision()
            );
            assert_eq!(batched.text(), stepped.text());
            assert_eq!(batched.selections(), stepped.selections());
            assert_eq!(batched.view_offset(other), stepped.view_offset(other));
            assert!(batch_view
                .jumps
                .iter()
                .map(|(_, selection)| selection)
                .eq(step_view.jumps.iter().map(|(_, selection)| selection)));
            let positions = |doc: &Document| {
                doc.diagnostics()
                    .iter()
                    .map(|d| (d.range, d.line))
                    .collect::<Vec<_>>()
            };
            assert_eq!(positions(&batched), positions(&stepped));
            let tree = |doc: &Document| {
                let mut shape = String::new();
                let root = doc.syntax().unwrap().tree().root_node();
                let bytes = root.byte_range();
                syntax::pretty_print_tree(&mut shape, root).unwrap();
                (bytes, shape)
            };
            assert_eq!(tree(&batched), tree(&stepped));
            let mut restored = batched.text().clone();
            assert!(savepoint.revert.lock().apply(&mut restored));
            assert_eq!(restored, saved_text);
        }
    }

    #[tokio::test]
    async fn cancelling_history_edits_still_invalidate_affected_colors() {
        let mut doc = Document::from(
            Rope::from_str("alpha beta\n"),
            None,
            Arc::new(ArcSwap::from_pointee(Config::default())),
            Arc::new(ArcSwap::from_pointee(syntax::Loader::default())),
        );
        let mut view = View::new(doc.id(), Default::default());
        doc.ensure_view_init(view.id);
        for change in [(2, 2, Some("x".into())), (2, 3, None)] {
            let edit = Transaction::change(doc.text(), std::iter::once(change));
            assert!(doc.apply(&edit, view.id));
            doc.append_changes_to_history(&mut view);
        }
        let red = Theme::rgb_highlight(255, 0, 0);
        doc.color_swatches = Some(DocumentColorSwatches {
            swatch_ranges: vec![0..5, 6..10],
            colors: vec![red, red],
            swatch_rgba: vec![[1., 0., 0., 1.]; 2],
            color_ranges: Arc::new(vec![(red, 0..5), (red, 6..10)]),
            range_rgba: vec![[1., 0., 0., 1.]; 2],
            ..Default::default()
        });
        let version = doc.version();
        assert!(doc.undo_steps(&mut view, 2));
        assert_eq!(doc.text(), &Rope::from_str("alpha beta\n"));
        assert_eq!(doc.version(), version + 1);
        let colors = doc.color_swatches.as_ref().unwrap();
        assert_eq!(
            colors.swatch_ranges,
            vec![std::ops::Range { start: 6, end: 10 }]
        );
        assert_eq!(&*colors.color_ranges, &[(red, 6..10)]);
        assert_eq!(colors.swatch_rgba.len(), 1);
        assert_eq!(colors.range_rgba.len(), 1);
        assert!(!doc.redo_steps(&mut view, 3));
        assert_eq!(doc.get_current_revision(), 2);
        assert_eq!(doc.version(), version + 2);
        assert!(doc.undo_steps(&mut view, 0));
        assert_eq!(doc.version(), version + 2);
    }

    #[test]
    fn canceled_git_baseline_decoding_returns_no_rope() {
        let mut controller = TaskController::new();
        let cancel = controller.restart();
        assert_eq!(
            Document::decode_diff_base(
                "😀 baseline\n".as_bytes().to_vec(),
                encoding::UTF_8,
                &cancel
            )
            .unwrap()
            .to_string(),
            "😀 baseline\n"
        );
        controller.cancel();
        assert!(
            Document::decode_diff_base(vec![b'x'; 128 * 1024], encoding::UTF_8, &cancel).is_none()
        );
    }

    #[test]
    fn edits_invalidate_raw_coordinates_even_when_length_is_unchanged() {
        let mut doc = Document::from(
            Rope::from_str(&"a".repeat(5000)),
            None,
            Arc::new(ArcSwap::from_pointee(Config::default())),
            Arc::new(ArcSwap::from_pointee(syntax::Loader::default())),
        );
        let view = ViewId::default();
        doc.ensure_view_init(view);
        assert_eq!(doc.coords_at_pos(5000), helix_core::Position::new(0, 5000));
        let replacement = Transaction::change(
            doc.text(),
            [(4096, 4097, Some("\u{301}".into()))].into_iter(),
        );
        assert!(doc.apply(&replacement, view));
        assert_eq!(doc.coords_at_pos(5000), helix_core::Position::new(0, 4999));
        let newline =
            Transaction::change(doc.text(), [(4000, 4000, Some("\n".into()))].into_iter());
        assert!(doc.apply(&newline, view));
        assert_eq!(doc.coords_at_pos(5001), helix_core::Position::new(1, 999));
        for pos in [0, 3999, 4000, 4001, 4096, 4097, 4098, 5001] {
            assert_eq!(
                doc.coords_at_pos(pos),
                helix_core::coords_at_pos(doc.text().slice(..), pos)
            );
        }
    }

    #[test]
    fn document_highlights_batch_multicursor_edits_and_drop_deleted_ranges() {
        let mut doc = Document::from(
            Rope::from_str("αβ γδ 😀x\nend"),
            None,
            Arc::new(ArcSwap::from_pointee(Config::default())),
            Arc::new(ArcSwap::from_pointee(syntax::Loader::default())),
        );
        let view = ViewId::default();
        doc.ensure_view_init(view);
        doc.set_document_highlights(view, vec![0..2, 3..5, 6..8, 9..12]);
        let transaction = Transaction::change(
            doc.text(),
            [
                (0, 0, Some("界".into())),
                (3, 5, None),
                (7, 8, Some("e\u{301}".into())),
                (9, 12, None),
            ]
            .into_iter(),
        );
        assert!(doc.apply(&transaction, view));
        assert_eq!(doc.document_highlights(view), Some([1..3, 5..8].as_slice()));
    }

    #[test]
    fn edits_invalidate_visual_layout_checkpoints_even_when_length_is_unchanged() {
        use helix_core::doc_formatter::DocumentFormatter;
        use helix_core::text_annotations::TextAnnotations;
        let mut doc = Document::from(
            Rope::from_str(&"word ".repeat(1500)),
            None,
            Arc::new(ArcSwap::from_pointee(Config::default())),
            Arc::new(ArcSwap::from_pointee(syntax::Loader::default())),
        );
        let view = ViewId::default();
        doc.ensure_view_init(view);
        let annotations = TextAnnotations::default();
        let format = doc.text_format(80, None);
        DocumentFormatter::new_at_prev_checkpoint(doc.text.slice(..), &format, &annotations, 0)
            .for_each(drop);
        assert!(
            DocumentFormatter::new_at_prev_checkpoint(
                doc.text.slice(..),
                &format,
                &annotations,
                6000
            )
            .next_char_pos()
                > 0
        );
        let transaction =
            Transaction::change(&doc.text, [(100, 101, Some("\t".into()))].into_iter());
        assert!(doc.apply(&transaction, view));
        assert_eq!(
            DocumentFormatter::new_at_prev_checkpoint(
                doc.text.slice(..),
                &doc.text_format(80, None),
                &annotations,
                6000
            )
            .next_char_pos(),
            0
        );
    }

    #[test]
    fn prepared_preview_keeps_loaded_contents_and_metadata_without_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preview.txt");
        std::fs::write(&path, "\u{feff}  preview 😀\r\n").unwrap();
        let worker_path = path.clone();
        let loaded = std::thread::spawn(move || {
            let config = Arc::new(ArcSwap::from_pointee(Config {
                editor_config: false,
                ..Config::default()
            }));
            Document::open(
                &worker_path,
                None,
                false,
                config,
                Arc::new(ArcSwap::from_pointee(syntax::Loader::default())),
            )
            .unwrap()
            .into_preview()
        })
        .join()
        .unwrap();
        let loaded_time = loaded.last_saved_time;
        std::fs::remove_file(&path).unwrap();
        let doc = Document::from_preview(
            loaded,
            Arc::new(ArcSwap::from_pointee(Config::default())),
            Arc::new(ArcSwap::from_pointee(syntax::Loader::default())),
        );
        assert_eq!(doc.text().to_string(), "  preview 😀\r\n");
        assert!(doc.has_bom);
        assert_eq!(doc.line_ending, LineEnding::Crlf);
        assert_eq!(doc.path(), Some(path.as_path()));
        assert_eq!(doc.last_saved_time, loaded_time);
        assert!(!doc.is_modified());
    }

    fn set_file_modified(path: &Path, modified: SystemTime) {
        std::fs::File::open(path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
    }

    #[tokio::test]
    async fn queued_saves_use_latest_file_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        std::fs::write(&path, "initial\n").unwrap();
        set_file_modified(&path, SystemTime::UNIX_EPOCH);
        let mut doc = document_for_save(&path);

        let first = doc.save(None::<PathBuf>, false).unwrap();
        doc.text = Rope::from_str("second\n");
        let second = doc.save(None::<PathBuf>, false).unwrap();
        first.await.unwrap();
        second.await.unwrap();

        assert_eq!(std::fs::read_to_string(path).unwrap(), "second\n");
    }

    #[tokio::test]
    async fn queued_save_detects_external_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        std::fs::write(&path, "initial\n").unwrap();
        let mut doc = document_for_save(&path);

        let first = doc.save(None::<PathBuf>, false).unwrap();
        let second = doc.save(None::<PathBuf>, false).unwrap();
        let saved = first.await.unwrap();
        std::fs::write(&path, "external\n").unwrap();
        set_file_modified(&path, saved.save_time + std::time::Duration::from_secs(60));

        assert!(second
            .await
            .unwrap_err()
            .to_string()
            .contains("external process"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "external\n");
    }

    #[tokio::test]
    async fn refreshed_baseline_does_not_allow_an_older_queued_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        std::fs::write(&path, "initial\n").unwrap();
        set_file_modified(&path, SystemTime::UNIX_EPOCH);
        let mut doc = document_for_save(&path);
        let old_save = doc.save(None::<PathBuf>, false).unwrap();

        std::fs::write(&path, "external\n").unwrap();
        set_file_modified(
            &path,
            SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(60),
        );
        // Reload refreshes both the document contents and its disk baseline.
        doc.text = Rope::from_str("external\n");
        doc.pickup_last_saved_time();
        let new_save = doc.save(None::<PathBuf>, false).unwrap();

        assert!(old_save
            .await
            .unwrap_err()
            .to_string()
            .contains("external process"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "external\n");
        new_save.await.unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), "external\n");
    }

    #[tokio::test]
    async fn forced_save_updates_the_baseline_for_following_queued_saves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        std::fs::write(&path, "initial\n").unwrap();
        set_file_modified(&path, SystemTime::UNIX_EPOCH);
        let mut doc = document_for_save(&path);
        std::fs::write(&path, "external\n").unwrap();
        set_file_modified(
            &path,
            SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(60),
        );

        let forced_save = doc.save(None::<PathBuf>, true).unwrap();
        doc.text = Rope::from_str("second\n");
        let next_save = doc.save(None::<PathBuf>, false).unwrap();
        forced_save.await.unwrap();
        next_save.await.unwrap();

        assert_eq!(std::fs::read_to_string(path).unwrap(), "second\n");
    }

    #[tokio::test]
    async fn saving_another_path_does_not_hide_external_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("original.txt");
        let other = dir.path().join("other.txt");
        std::fs::write(&path, "initial\n").unwrap();
        set_file_modified(&path, SystemTime::UNIX_EPOCH);
        let mut doc = document_for_save(&path);

        let other_save = doc.save(Some(other.clone()), false).unwrap();
        let original_save = doc.save(None::<PathBuf>, false).unwrap();
        std::fs::write(&path, "external\n").unwrap();
        set_file_modified(
            &path,
            SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(60),
        );
        other_save.await.unwrap();

        assert!(original_save.await.is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "external\n");
        assert_eq!(std::fs::read_to_string(other).unwrap(), "first\n");
    }

    #[test]
    fn changeset_to_changes_ignore_line_endings() {
        use helix_lsp::{lsp, Client, OffsetEncoding};
        let text = Rope::from("hello\r\nworld");
        let mut doc = Document::from(
            text,
            None,
            Arc::new(ArcSwap::new(Arc::new(Config::default()))),
            Arc::new(ArcSwap::from_pointee(syntax::Loader::default())),
        );
        let view = ViewId::default();
        doc.set_selection(view, Selection::single(0, 0));

        let transaction =
            Transaction::change(doc.text(), vec![(5, 7, Some("\n".into()))].into_iter());
        let old_doc = doc.text().clone();
        doc.apply(&transaction, view);
        let changes = Client::changeset_to_changes(
            &old_doc,
            doc.text(),
            transaction.changes(),
            OffsetEncoding::Utf8,
        );

        assert_eq!(doc.text(), "hello\nworld");

        assert_eq!(
            changes,
            &[lsp::TextDocumentContentChangeEvent {
                range: Some(lsp::Range::new(
                    lsp::Position::new(0, 5),
                    lsp::Position::new(1, 0)
                )),
                text: "\n".into(),
                range_length: None,
            }]
        );
    }

    #[test]
    fn changeset_to_changes() {
        use helix_lsp::{lsp, Client, OffsetEncoding};
        let text = Rope::from("hello");
        let mut doc = Document::from(
            text,
            None,
            Arc::new(ArcSwap::new(Arc::new(Config::default()))),
            Arc::new(ArcSwap::from_pointee(syntax::Loader::default())),
        );
        let view = ViewId::default();
        doc.set_selection(view, Selection::single(5, 5));

        // insert

        let transaction = Transaction::insert(doc.text(), doc.selection(view), " world".into());
        let old_doc = doc.text().clone();
        doc.apply(&transaction, view);
        let changes = Client::changeset_to_changes(
            &old_doc,
            doc.text(),
            transaction.changes(),
            OffsetEncoding::Utf8,
        );

        assert_eq!(
            changes,
            &[lsp::TextDocumentContentChangeEvent {
                range: Some(lsp::Range::new(
                    lsp::Position::new(0, 5),
                    lsp::Position::new(0, 5)
                )),
                text: " world".into(),
                range_length: None,
            }]
        );

        // delete

        let transaction = transaction.invert(&old_doc);
        let old_doc = doc.text().clone();
        doc.apply(&transaction, view);
        let changes = Client::changeset_to_changes(
            &old_doc,
            doc.text(),
            transaction.changes(),
            OffsetEncoding::Utf8,
        );

        // line: 0-based.
        // col: 0-based, gaps between chars.
        // 0 1 2 3 4 5 6 7 8 9 0 1
        // |h|e|l|l|o| |w|o|r|l|d|
        //           -------------
        // (0, 5)-(0, 11)
        assert_eq!(
            changes,
            &[lsp::TextDocumentContentChangeEvent {
                range: Some(lsp::Range::new(
                    lsp::Position::new(0, 5),
                    lsp::Position::new(0, 11)
                )),
                text: "".into(),
                range_length: None,
            }]
        );

        // replace

        // also tests that changes are layered, positions depend on previous changes.

        doc.set_selection(view, Selection::single(0, 5));
        let transaction = Transaction::change(
            doc.text(),
            vec![(0, 2, Some("aei".into())), (3, 5, Some("ou".into()))].into_iter(),
        );
        // aeilou
        let old_doc = doc.text().clone();
        doc.apply(&transaction, view);
        let changes = Client::changeset_to_changes(
            &old_doc,
            doc.text(),
            transaction.changes(),
            OffsetEncoding::Utf8,
        );

        assert_eq!(
            changes,
            &[
                // 0 1 2 3 4 5
                // |h|e|l|l|o|
                // ----
                //
                // aeillo
                lsp::TextDocumentContentChangeEvent {
                    range: Some(lsp::Range::new(
                        lsp::Position::new(0, 0),
                        lsp::Position::new(0, 2)
                    )),
                    text: "aei".into(),
                    range_length: None,
                },
                // 0 1 2 3 4 5 6
                // |a|e|i|l|l|o|
                //         -----
                //
                // aeilou
                lsp::TextDocumentContentChangeEvent {
                    range: Some(lsp::Range::new(
                        lsp::Position::new(0, 4),
                        lsp::Position::new(0, 6)
                    )),
                    text: "ou".into(),
                    range_length: None,
                }
            ]
        );
    }

    #[test]
    fn test_line_ending() {
        assert_eq!(
            Document::default(
                Arc::new(ArcSwap::new(Arc::new(Config::default()))),
                Arc::new(ArcSwap::from_pointee(syntax::Loader::default()))
            )
            .text()
            .to_string(),
            helix_core::NATIVE_LINE_ENDING.as_str()
        );
    }

    macro_rules! decode {
        ($name:ident, $label:expr, $label_override:expr) => {
            #[test]
            fn $name() {
                let encoding = encoding::Encoding::for_label($label_override.as_bytes()).unwrap();
                let base_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/encoding");
                let path = base_path.join(format!("{}_in.txt", $label));
                let ref_path = base_path.join(format!("{}_in_ref.txt", $label));
                assert!(path.exists());
                assert!(ref_path.exists());

                let mut file = std::fs::File::open(path).unwrap();
                let text = from_reader(&mut file, Some(encoding.into()))
                    .unwrap()
                    .0
                    .to_string();
                let expectation = std::fs::read_to_string(ref_path).unwrap();
                assert_eq!(text[..], expectation[..]);
            }
        };
        ($name:ident, $label:expr) => {
            decode!($name, $label, $label);
        };
    }

    macro_rules! encode {
        ($name:ident, $label:expr, $label_override:expr) => {
            #[test]
            fn $name() {
                let encoding = encoding::Encoding::for_label($label_override.as_bytes()).unwrap();
                let base_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/encoding");
                let path = base_path.join(format!("{}_out.txt", $label));
                let ref_path = base_path.join(format!("{}_out_ref.txt", $label));
                assert!(path.exists());
                assert!(ref_path.exists());

                let text = Rope::from_str(&std::fs::read_to_string(path).unwrap());
                let mut buf: Vec<u8> = Vec::new();
                helix_lsp::block_on(to_writer(&mut buf, (encoding, false), &text)).unwrap();

                let expectation = std::fs::read(ref_path).unwrap();
                assert_eq!(buf, expectation);
            }
        };
        ($name:ident, $label:expr) => {
            encode!($name, $label, $label);
        };
    }

    decode!(big5_decode, "big5");
    encode!(big5_encode, "big5");
    decode!(euc_kr_decode, "euc_kr", "EUC-KR");
    encode!(euc_kr_encode, "euc_kr", "EUC-KR");
    decode!(gb18030_decode, "gb18030");
    encode!(gb18030_encode, "gb18030");
    decode!(iso_2022_jp_decode, "iso_2022_jp", "ISO-2022-JP");
    encode!(iso_2022_jp_encode, "iso_2022_jp", "ISO-2022-JP");
    decode!(jis0208_decode, "jis0208", "EUC-JP");
    encode!(jis0208_encode, "jis0208", "EUC-JP");
    decode!(jis0212_decode, "jis0212", "EUC-JP");
    decode!(shift_jis_decode, "shift_jis");
    encode!(shift_jis_encode, "shift_jis");
}

#[cfg(test)]
mod diagnostic_message_dimension_tests {
    use super::*;

    #[test]
    fn message_dimensions_reuse_and_invalidate_width_text_and_tab_settings() {
        let mut cache = DiagnosticMessageDimensionsCache::default();
        let mut format = TextFormat {
            soft_wrap: true,
            viewport_width: 12,
            wrap_indicator: "".into(),
            ..TextFormat::default()
        };
        let message = "界\tseveral words\nnext";
        let expected = helix_core::softwrapped_dimensions(message.into(), &format);
        assert_eq!(cache.get(message, &format), expected);
        assert_eq!(cache.get(message, &format), expected);
        assert_eq!(cache.entries[message].layouts.len(), 1);
        format.viewport_width = 6;
        assert_eq!(
            cache.get(message, &format),
            helix_core::softwrapped_dimensions(message.into(), &format)
        );
        format.tab_width = 8;
        assert_eq!(
            cache.get(message, &format),
            helix_core::softwrapped_dimensions(message.into(), &format)
        );
        assert_eq!(cache.entries[message].layouts.len(), 3);
        let replacement = "replacement text";
        assert_eq!(
            cache.get(replacement, &format),
            helix_core::softwrapped_dimensions(replacement.into(), &format)
        );
        assert_eq!(cache.entries.len(), 2);
    }

    #[test]
    fn dimensions_retention_is_bounded_for_messages_and_layouts() {
        let mut cache = DiagnosticMessageDimensionsCache::default();
        let mut format = TextFormat::default();
        for index in 0..MAX_DIAGNOSTIC_MESSAGES + 1 {
            cache.get(&format!("message {index}"), &format);
        }
        assert_eq!(cache.entries.len(), MAX_DIAGNOSTIC_MESSAGES);
        assert!(!cache.entries.contains_key("message 0"));
        for width in 1..10 {
            format.viewport_width = width;
            cache.get("message 1", &format);
        }
        assert_eq!(cache.entries["message 1"].layouts.len(), 4);
        assert!(cache.bytes <= MAX_DIAGNOSTIC_MESSAGE_BYTES);
    }
}
