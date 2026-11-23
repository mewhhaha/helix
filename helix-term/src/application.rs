mod diagnostic_batch;
mod event_batch;

use event_batch::next_ready;

use arc_swap::{access::Map, ArcSwap};
use futures_util::Stream;
use helix_core::{diagnostic::Severity, pos_at_coords, syntax, Range, Selection};
use helix_lsp::{
    lsp::{self, notification::Notification},
    util::lsp_range_to_range,
    LanguageServerId, LspProgressMap,
};
use helix_stdx::path::get_relative_path;
use helix_view::{
    align_view,
    document::{DocumentOpenError, DocumentSavedEventResult},
    editor::{ConfigEvent, EditorEvent},
    graphics::{Color, CursorKind, Rect},
    theme,
    tree::Layout,
    view::ViewPosition,
    Align, DocumentId, Editor, ViewId,
};
use serde_json::json;
use tui::backend::{Backend, CellSize, CursorGraphicsUpdate, WindowMetrics};
use tui::buffer::Cell;

use crate::{
    args::Args,
    compositor::{Compositor, Event},
    config::Config,
    handlers,
    job::Jobs,
    keymap::Keymaps,
    ui::{self, overlay::overlaid},
};

use log::{debug, error, info, warn};
use std::{
    io::{stdin, IsTerminal},
    path::Path,
    sync::Arc,
    time::Duration,
};

type CursorSmearIdentity = (ViewId, DocumentId, ViewPosition, helix_view::document::Mode);
type CursorSmearEditorIdentity = (ViewId, DocumentId, helix_view::document::Mode);

#[derive(Clone, Copy, PartialEq, Eq)]
enum CursorLocation {
    Source(usize),
    Deleted { line: usize, column: usize },
    Comment { id: u64, head: usize, forward: bool },
}

const CURSOR_SMEAR_FRAME_INTERVAL: Duration = Duration::from_micros(16_667);

struct CursorSmearFrame {
    area: Rect,
    cell_size: CellSize,
    identity: CursorSmearIdentity,
    bounds: Rect,
    color: Color,
    next_frame: tokio::time::Instant,
}

#[cfg_attr(windows, allow(unused_imports))]
use anyhow::{Context, Error};

#[cfg(not(windows))]
use {signal_hook::consts::signal, signal_hook_tokio::Signals};
#[cfg(windows)]
type Signals = futures_util::stream::Empty<()>;

#[cfg(all(not(windows), not(feature = "integration")))]
use tui::backend::TerminaBackend;

#[cfg(all(windows, not(feature = "integration")))]
use tui::backend::CrosstermBackend;

#[cfg(feature = "integration")]
use tui::backend::TestBackend;

#[cfg(all(not(windows), not(feature = "integration")))]
type TerminalBackend = TerminaBackend;
#[cfg(all(windows, not(feature = "integration")))]
type TerminalBackend = CrosstermBackend<std::io::Stdout>;
#[cfg(feature = "integration")]
type TerminalBackend = TestBackend;

#[cfg(not(windows))]
type TerminalEvent = termina::Event;
#[cfg(windows)]
type TerminalEvent = crossterm::event::Event;

type Terminal = tui::terminal::Terminal<TerminalBackend>;

#[cfg(all(test, feature = "integration"))]
#[path = "application/cursor_smear_tests.rs"]
mod cursor_smear_tests;

pub struct Application {
    compositor: Compositor,
    terminal: Terminal,
    pub editor: Editor,

    config: Arc<ArcSwap<Config>>,

    signals: Signals,
    jobs: Jobs,
    lsp_progress: LspProgressMap,

    theme_mode: Option<theme::Mode>,
    cursor_smear: ui::cursor_graphics::CursorGraphics<CursorSmearEditorIdentity>,
    cursor_smear_last_position: Option<(CursorSmearIdentity, CursorLocation)>,
    cursor_smear_frame: Option<CursorSmearFrame>,
    cursor_smear_terminal_color: Option<Color>,
    pending_lsp_messages: std::collections::VecDeque<diagnostic_batch::PreparedMessage>,
    lsp_preparation: Option<tokio::task::JoinHandle<Vec<diagnostic_batch::PreparedMessage>>>,
}

#[cfg(feature = "integration")]
fn setup_integration_logging() {
    let level = std::env::var("HELIX_LOG_LEVEL")
        .map(|lvl| lvl.parse().unwrap())
        .unwrap_or(log::LevelFilter::Info);

    crate::logging::init_stdout(level);
}

impl Application {
    pub fn new(
        args: Args,
        config: Config,
        lang_loader: syntax::Loader,
        workspace_trust: helix_loader::workspace_trust::WorkspaceTrust,
    ) -> Result<Self, Error> {
        #[cfg(feature = "integration")]
        setup_integration_logging();

        use helix_view::editor::Action;

        let mut theme_parent_dirs = vec![helix_loader::config_dir()];
        theme_parent_dirs.extend(helix_loader::runtime_dirs().iter().cloned());
        let theme_loader = theme::Loader::new(&theme_parent_dirs);

        #[cfg(all(not(windows), not(feature = "integration")))]
        let backend = TerminaBackend::new((&config.editor).into())
            .context("failed to create terminal backend")?;
        #[cfg(all(windows, not(feature = "integration")))]
        let backend = CrosstermBackend::new(std::io::stdout(), (&config.editor).into());

        #[cfg(feature = "integration")]
        let backend = TestBackend::new(120, 150);

        let theme_mode = backend.get_theme_mode();
        let mut terminal = Terminal::new(backend)?;
        let area = terminal.size();
        let mut compositor = Compositor::new(area);
        let config = Arc::new(ArcSwap::from_pointee(config));
        let handlers = handlers::setup(config.clone());
        let mut editor = Editor::new(
            area,
            Arc::new(theme_loader),
            Arc::new(ArcSwap::from_pointee(lang_loader)),
            Arc::new(Map::new(Arc::clone(&config), |config: &Config| {
                &config.editor
            })),
            handlers,
            workspace_trust,
        );
        Self::load_configured_theme(&mut editor, &config.load(), &mut terminal, theme_mode);

        let keys = Box::new(Map::new(Arc::clone(&config), |config: &Config| {
            &config.keys
        }));
        let editor_view = Box::new(ui::EditorView::new(Keymaps::new(keys)));
        compositor.push(editor_view);

        let jobs = Jobs::new();

        if args.load_tutor {
            let path = helix_loader::runtime_file(Path::new("tutor"));
            editor.open(&path, Action::VerticalSplit)?;
            // Unset path to prevent accidentally saving to the original tutor file.
            doc_mut!(editor).set_path(None);
        } else if !args.files.is_empty() {
            let mut files_it = args.files.into_iter().peekable();

            // If the first file is a directory, skip it and open a picker
            if let Some((first, _)) = files_it.next_if(|(p, _)| p.is_dir()) {
                let picker = ui::file_picker(&editor, first);
                compositor.push(Box::new(overlaid(picker)));
            }

            // If there are any more files specified, open them
            if files_it.peek().is_some() {
                let mut nr_of_files = 0;
                for (file, pos) in files_it {
                    nr_of_files += 1;
                    if file.is_dir() {
                        return Err(anyhow::anyhow!(
                            "expected a path to file, but found a directory: {file:?}. (to open a directory pass it as first argument)"
                        ));
                    } else {
                        // If the user passes in either `--vsplit` or
                        // `--hsplit` as a command line argument, all the given
                        // files will be opened according to the selected
                        // option. If neither of those two arguments are passed
                        // in, just load the files normally.
                        let action = match args.split {
                            _ if nr_of_files == 1 => Action::VerticalSplit,
                            Some(Layout::Vertical) => Action::VerticalSplit,
                            Some(Layout::Horizontal) => Action::HorizontalSplit,
                            None => Action::Load,
                        };
                        let old_id = editor.document_id_by_path(&file);
                        let doc_id = match editor.open(&file, action) {
                            // Ignore irregular files during application init.
                            Err(DocumentOpenError::IrregularFile) => {
                                nr_of_files -= 1;
                                continue;
                            }
                            Err(err) => return Err(anyhow::anyhow!(err)),
                            // We can't open more than 1 buffer for 1 file, in this case we already have opened this file previously
                            Ok(doc_id) if old_id == Some(doc_id) => {
                                nr_of_files -= 1;
                                doc_id
                            }
                            Ok(doc_id) => doc_id,
                        };
                        // with Action::Load all documents have the same view
                        // NOTE: this isn't necessarily true anymore. If
                        // `--vsplit` or `--hsplit` are used, the file which is
                        // opened last is focused on.
                        let view_id = editor.tree.focus;
                        let doc = doc_mut!(editor, &doc_id);
                        let selection = pos
                            .into_iter()
                            .map(|coords| {
                                Range::point(pos_at_coords(doc.text().slice(..), coords, true))
                            })
                            .collect();
                        doc.set_selection(view_id, selection);
                    }
                }

                // if all files were invalid, replace with empty buffer
                if nr_of_files == 0 {
                    editor.new_file(Action::VerticalSplit);
                } else {
                    editor.set_status(format!(
                        "Loaded {} file{}.",
                        nr_of_files,
                        if nr_of_files == 1 { "" } else { "s" } // avoid "Loaded 1 files." grammo
                    ));
                    // align the view to center after all files are loaded,
                    // does not affect views without pos since it is at the top
                    let (view, doc) = current!(editor);
                    align_view(doc, view, Align::Center);
                }
            } else {
                editor.new_file(Action::VerticalSplit);
            }
        } else if stdin().is_terminal() || cfg!(feature = "integration") {
            editor.new_file(Action::VerticalSplit);
        } else {
            editor
                .new_file_from_stdin(Action::VerticalSplit)
                .unwrap_or_else(|_| editor.new_file(Action::VerticalSplit));
        }

        #[cfg(windows)]
        let signals = futures_util::stream::empty();
        #[cfg(not(windows))]
        let signals = Signals::new([
            signal::SIGTSTP,
            signal::SIGCONT,
            signal::SIGUSR1,
            signal::SIGTERM,
            signal::SIGINT,
        ])
        .context("build signal handler")?;

        let app = Self {
            compositor,
            terminal,
            editor,
            config,
            signals,
            jobs,
            lsp_progress: LspProgressMap::new(),
            theme_mode,
            cursor_smear: Default::default(),
            cursor_smear_last_position: None,
            cursor_smear_frame: None,
            cursor_smear_terminal_color: None,
            pending_lsp_messages: Default::default(),
            lsp_preparation: None,
        };

        Ok(app)
    }

    async fn render(&mut self) {
        if self.compositor.full_redraw {
            self.terminal.clear().expect("Cannot clear the terminal");
            self.compositor.full_redraw = false;
        }

        helix_event::start_frame();
        self.editor.needs_redraw = false;
        let metrics = self
            .terminal
            .autoresize_with_metrics()
            .expect("Unable to determine terminal size");
        let area = metrics.area;
        let cell_size = metrics.cell_size;
        let graphics_context = cell_size.and_then(|cell_size| {
            self.cursor_smear_context()
                .map(|(identity, bounds)| (identity, bounds, cell_size))
        });
        let graphics_enabled = graphics_context.is_some()
            && !(self.editor.config().auto_info && self.editor.autoinfo.is_some());
        self.compositor
            .find::<ui::EditorView>()
            .unwrap()
            .set_graphics_cursor(graphics_enabled);
        self.compositor.render(
            area,
            self.terminal.current_buffer_mut(),
            &mut crate::compositor::Context {
                editor: &mut self.editor,
                jobs: &mut self.jobs,
                scroll: None,
            },
        );
        // Rendering can resize the editor tree (for example when bufferline
        // visibility changes), so observe the final viewport and scroll offset.
        let graphics_context = if graphics_context.is_some() {
            cell_size.and_then(|cell_size| {
                self.cursor_smear_context()
                    .map(|(identity, bounds)| (identity, bounds, cell_size))
            })
        } else {
            None
        };
        let (pos, kind) = self.compositor.cursor(area, &self.editor);
        let cursor = pos.map(|pos| (pos.col as u16, pos.row as u16));
        let now = tokio::time::Instant::now();
        let mut graphics_drawn = false;
        if let Some((identity, bounds, cell_size)) = graphics_context {
            let shape = self
                .editor
                .config()
                .cursor_shape
                .from_mode(self.editor.mode());
            let visible_pos = pos.filter(|pos| {
                pos.col >= bounds.left() as usize
                    && pos.col < bounds.right() as usize
                    && pos.row >= bounds.top() as usize
                    && pos.row < bounds.bottom() as usize
            });
            let width_cells = visible_pos
                .map(|pos| {
                    self.terminal
                        .current_buffer_mut()
                        .get(pos.col as u16, pos.row as u16)
                        .map_or(1, |cell| cell.width().max(1) as u16)
                })
                .unwrap_or(1);
            let view = self.editor.tree.get(identity.0).review_view();
            let doc = &self.editor.documents[&view.doc];
            let location = if let Some(cursor) = view.diff_mode.comment_cursor(doc, view.id) {
                CursorLocation::Comment {
                    id: cursor.id,
                    head: cursor.range.head,
                    forward: cursor.range.head > cursor.range.anchor,
                }
            } else if let Some(cursor) = view.diff_mode.cursor(doc, view.id) {
                CursorLocation::Deleted {
                    line: cursor.before.start as usize + cursor.row,
                    column: cursor.column,
                }
            } else {
                CursorLocation::Source(
                    doc.selection(view.id)
                        .primary()
                        .cursor(doc.text().slice(..)),
                )
            };
            if self
                .cursor_smear_last_position
                .is_some_and(|(previous, cursor)| previous.2 != identity.2 && cursor == location)
            {
                // Scrolling alone moves the text underneath a stationary document
                // cursor. Cursor jumps may scroll too, and still animate on screen.
                self.cursor_smear.clear();
                self.cursor_smear_last_position = None;
            }
            self.cursor_smear_last_position = Some((identity, location));
            let changed = self.cursor_smear.update(
                pos,
                bounds,
                (identity.0, identity.1, identity.3),
                &self.editor.config().cursor_smear,
                cell_size,
                shape,
                width_cells,
                now.into_std(),
            );
            if graphics_enabled {
                let cursor_cell = visible_pos.and_then(|pos| {
                    self.terminal
                        .current_buffer_mut()
                        .get(pos.col as u16, pos.row as u16)
                        .cloned()
                });
                let (color, foreground) = self.cursor_smear_colors(cursor_cell.as_ref());
                if shape == CursorKind::Block {
                    if let Some(pos) = visible_pos {
                        let surface = self.terminal.current_buffer_mut();
                        for col in pos.col as u16
                            ..(pos.col as u16)
                                .saturating_add(width_cells)
                                .min(bounds.right())
                        {
                            let Some(cell) = surface.get_mut(col, pos.row as u16) else {
                                continue;
                            };
                            // Kitty z=-1 draws above cell backgrounds but below glyphs.
                            // Keep the cursor's contrast color without its cell background.
                            if cell
                                .modifier
                                .contains(helix_view::graphics::Modifier::REVERSED)
                            {
                                cell.bg = foreground;
                            } else {
                                cell.fg = foreground;
                            }
                        }
                    }
                }
                let terminal_playback = self.terminal.backend().supports_cursor_animation();
                if terminal_playback
                    && !changed
                    && self.cursor_smear_terminal_color == Some(color)
                    && !self.terminal.cursor_graphics_invalidated()
                {
                    self.terminal
                        .draw_with_cursor_update_and_metrics(
                            cursor,
                            CursorKind::Hidden,
                            CursorGraphicsUpdate::Unchanged,
                            metrics,
                        )
                        .unwrap();
                    graphics_drawn = true;
                } else if let Some(clip) = terminal_playback
                    .then(|| self.cursor_smear.animation_clip(color, now.into_std()))
                    .flatten()
                {
                    self.terminal
                        .draw_with_cursor_update_and_metrics(
                            cursor,
                            CursorKind::Hidden,
                            CursorGraphicsUpdate::Animation(&clip),
                            metrics,
                        )
                        .unwrap();
                    self.cursor_smear
                        .start_terminal_playback(tokio::time::Instant::now().into_std());
                    graphics_drawn = true;
                } else if let Some(image) = self.cursor_smear.frame(color, now.into_std()) {
                    self.terminal
                        .draw_with_cursor_graphics_and_metrics(
                            cursor,
                            CursorKind::Hidden,
                            Some(&image),
                            metrics,
                        )
                        .unwrap();
                    graphics_drawn = true;
                }
                self.cursor_smear_terminal_color =
                    (terminal_playback && graphics_drawn).then_some(color);
                self.cursor_smear_frame = (!terminal_playback
                    && self.cursor_smear.is_active(now.into_std()))
                .then_some(CursorSmearFrame {
                    area,
                    cell_size,
                    identity,
                    bounds,
                    color,
                    next_frame: now + CURSOR_SMEAR_FRAME_INTERVAL,
                });
            } else {
                // Prefix help temporarily owns the screen. Keep the current
                // logical cursor as the origin for the completed movement.
                self.cursor_smear.pause();
            }
        }
        if !graphics_drawn {
            self.cursor_smear_terminal_color = None;
            if graphics_context.is_none() || graphics_enabled {
                self.cursor_smear.clear();
                self.cursor_smear_last_position = None;
            }
            self.cursor_smear_frame = None;
            if graphics_enabled {
                // Invalid or clipped image geometry must leave an ordinary cursor.
                self.compositor
                    .find::<ui::EditorView>()
                    .unwrap()
                    .set_graphics_cursor(false);
                self.compositor.render(
                    area,
                    self.terminal.current_buffer_mut(),
                    &mut crate::compositor::Context {
                        editor: &mut self.editor,
                        jobs: &mut self.jobs,
                        scroll: None,
                    },
                );
                let (pos, kind) = self.compositor.cursor(area, &self.editor);
                self.terminal
                    .draw(pos.map(|pos| (pos.col as u16, pos.row as u16)), kind)
                    .unwrap();
            } else {
                self.terminal.draw(cursor, kind).unwrap();
            }
        }
        self.editor.cursor_cache.reset();
    }

    fn cursor_smear_context(&mut self) -> Option<(CursorSmearIdentity, Rect)> {
        let config = self.editor.config();
        if !config.cursor_smear.enabled
            || self.compositor.layer_count() != 1
            || !self
                .compositor
                .find::<ui::EditorView>()
                .is_some_and(|view| view.cursor_smear_allowed())
        {
            return None;
        }
        let view = self.editor.tree.get(self.editor.tree.focus).review_view();
        let doc = &self.editor.documents[&view.doc];
        Some((
            (
                view.id,
                doc.id(),
                doc.view_offset(view.id),
                self.editor.mode(),
            ),
            view.inner_area(doc),
        ))
    }

    fn cursor_smear_colors(&self, cell: Option<&Cell>) -> (Color, Color) {
        use helix_view::{document::Mode, graphics::Modifier};
        let theme = &self.editor.theme;
        let scope = match self.editor.mode() {
            Mode::Normal => "ui.cursor.primary.normal",
            Mode::Insert => "ui.cursor.primary.insert",
            Mode::Select => "ui.cursor.primary.select",
        };
        let style = theme
            .try_get_exact(scope)
            .or_else(|| theme.try_get("ui.cursor.primary"))
            .unwrap_or_else(|| theme.get("ui.selection"));
        // Cursor styles may inherit a syntax foreground or selection background.
        // Resolve both before reversing, just as the ordinary cell cursor does.
        let mut cell = cell.cloned().unwrap_or_default();
        cell.set_style(style);
        let usable = |color: Option<Color>| color.filter(|color| *color != Color::Reset);
        let fg = usable(Some(cell.fg))
            .or_else(|| usable(theme.get("ui.text").fg))
            .unwrap_or(Color::White);
        let bg = usable(Some(cell.bg))
            .or_else(|| usable(theme.get("ui.background").bg))
            .unwrap_or(Color::Black);
        let (background, foreground) = if cell.modifier.contains(Modifier::REVERSED) {
            (fg, bg)
        } else {
            (bg, fg)
        };
        let color = theme
            .try_get_exact("ui.cursor.smear")
            .and_then(|style| usable(style.bg).or_else(|| usable(style.fg)))
            .unwrap_or(background);
        (color, foreground)
    }

    async fn render_cursor_smear(&mut self) {
        let Some(frame) = &self.cursor_smear_frame else {
            return;
        };
        let expected_context = (frame.identity, frame.bounds);
        let area = frame.area;
        let cell_size = frame.cell_size;
        // A pending resize or UI transition needs a fresh compositor frame.
        let metrics = self.terminal.backend().window_metrics().ok();
        if metrics
            .is_none_or(|metrics| metrics.area != area || metrics.cell_size != Some(cell_size))
            || self.cursor_smear_context() != Some(expected_context)
            || (self.editor.config().auto_info && self.editor.autoinfo.is_some())
        {
            self.render().await;
            return;
        }
        self.paint_cursor_smear(tokio::time::Instant::now(), metrics.unwrap());
    }

    fn paint_cursor_smear(&mut self, now: tokio::time::Instant, metrics: WindowMetrics) {
        let Some(frame) = &mut self.cursor_smear_frame else {
            return;
        };
        if let Some(image) = self.cursor_smear.frame(frame.color, now.into_std()) {
            // Only pixels change between animation frames. Leave text, redraw
            // notifications, and the editor's idle deadline untouched.
            self.terminal
                .draw_cursor_graphics_with_metrics(Some(&image), metrics)
                .unwrap();
        } else {
            self.terminal
                .draw_cursor_graphics_with_metrics(None, metrics)
                .unwrap();
            helix_event::request_redraw();
        }
        if self.cursor_smear.is_active(now.into_std()) {
            frame.next_frame = now + CURSOR_SMEAR_FRAME_INTERVAL;
        } else {
            // The settled cursor remains visible, with no animation timer.
            self.cursor_smear_frame = None;
        }
    }

    pub async fn event_loop<S>(&mut self, input_stream: &mut S)
    where
        S: Stream<Item = std::io::Result<TerminalEvent>> + Unpin,
    {
        self.render().await;

        loop {
            if !self.event_loop_until_idle(input_stream).await {
                break;
            }
        }
    }

    pub async fn event_loop_until_idle<S>(&mut self, input_stream: &mut S) -> bool
    where
        S: Stream<Item = std::io::Result<TerminalEvent>> + Unpin,
    {
        loop {
            if self.editor.should_close() {
                return false;
            }

            use futures_util::StreamExt;
            let next_cursor_frame = self
                .cursor_smear_frame
                .as_ref()
                .map(|frame| frame.next_frame);
            let poll_lsp = self.lsp_preparation.is_none() && self.pending_lsp_messages.is_empty();

            tokio::select! {
                biased;

                Some(signal) = self.signals.next() => {
                    if !self.handle_signals(signal).await {
                        return false;
                    };
                }
                Some(event) = input_stream.next() => {
                    self.handle_terminal_event_batch(event, input_stream).await;
                }
                Some(callback) = Jobs::next_callback(
                    &mut self.jobs.callbacks,
                    &mut self.jobs.wait_futures,
                    &mut self.jobs.poll_wait_futures_first,
                ) => {
                    self.jobs.handle_callback_batch(&mut self.editor, &mut self.compositor, callback);
                    self.render().await;
                }
                Some(msg) = self.jobs.status_messages.recv() => {
                    let severity = match msg.severity{
                        helix_event::status::Severity::Hint => Severity::Hint,
                        helix_event::status::Severity::Info => Severity::Info,
                        helix_event::status::Severity::Warning => Severity::Warning,
                        helix_event::status::Severity::Error => Severity::Error,
                    };
                    // TODO: show multiple status messages at once to avoid clobbering
                    self.editor.status_msg = Some((msg.message, severity));
                    helix_event::request_redraw();
                }
                Some(message) = async { self.pending_lsp_messages.pop_front() }, if !self.pending_lsp_messages.is_empty() => {
                    self.handle_prepared_language_server_message(message).await;
                    helix_event::request_redraw();
                }
                prepared = async { self.lsp_preparation.as_mut().unwrap().await }, if self.lsp_preparation.is_some() => {
                    self.lsp_preparation = None;
                    match prepared {
                        Ok(messages) => self.pending_lsp_messages.extend(messages),
                        Err(error) => log::error!("LSP batch preparation failed: {error}"),
                    }
                }
                event = self.editor.wait_event_with_lsp(poll_lsp) => {
                    let _idle_handled = self.handle_editor_event(event).await;

                    #[cfg(feature = "integration")]
                    {
                        // Don't report idle while a save is still in flight, or an assertion on the post-save document state (e.g. its path,
                        // set in `handle_document_write`) can run before the `DocumentSavedEvent` is processed. Slow file I/O on Windows
                        // (atomic_save's rename/fsync dance over the still-open temp file) makes this race observable.
                        // Errors produce an event too, so it cannot hang.
                        if _idle_handled && self.editor.write_count == 0 && self.lsp_preparation.is_none() && self.pending_lsp_messages.is_empty() {
                            return true;
                        }
                    }
                }
                _ = async {
                    if let Some(deadline) = next_cursor_frame {
                        tokio::time::sleep_until(deadline).await;
                    }
                }, if next_cursor_frame.is_some() => {
                    self.render_cursor_smear().await;
                    // Animation frames must not trigger completion/LSP idle work,
                    // reset input idle timers, or drain pending redraw notifications.
                    continue;
                }
            }

            // for integration tests only, reset the idle timer after every
            // event to signal when test events are done processing
            #[cfg(feature = "integration")]
            {
                self.editor.reset_idle_timer();
            }
        }
    }

    pub fn handle_config_events(&mut self, config_event: ConfigEvent) {
        self.cursor_smear.clear();
        self.cursor_smear_last_position = None;
        let old_editor_config = self.editor.config();

        match config_event {
            ConfigEvent::Refresh => self.refresh_config(),

            // Since only the Application can make changes to Editor's config,
            // the Editor must send up a new copy of a modified config so that
            // the Application can apply it.
            ConfigEvent::Update(editor_config) => {
                let mut app_config = (*self.config.load().clone()).clone();
                app_config.editor = *editor_config;
                if old_editor_config.workspace_trust != app_config.editor.workspace_trust {
                    self.refresh_workspace_trust(&app_config.editor.workspace_trust);
                }
                if let Err(err) = self.terminal.reconfigure((&app_config.editor).into()) {
                    self.editor.set_error(err.to_string());
                };
                self.config.store(Arc::new(app_config));
            }
            ConfigEvent::ThemeChanged => {
                let _ = self.terminal.backend_mut().set_background_color(
                    self.editor
                        .theme
                        .try_get_exact("ui.background")
                        .and_then(|style| style.bg),
                );
                return;
            }
        }

        // Update all the relevant members in the editor after updating
        // the configuration.
        self.editor.refresh_config(&old_editor_config);

        // reset view position in case softwrap was enabled/disabled
        let scrolloff = self.editor.config().scrolloff;
        for (view, _) in self.editor.tree.views() {
            let doc = doc_mut!(self.editor, &view.doc);
            view.ensure_cursor_in_view(doc, scrolloff);
        }
    }

    fn refresh_workspace_trust(&mut self, config: &helix_view::editor::WorkspaceTrustConfig) {
        // Trust policy clones held by pending Git status scans are snapshots.
        // Stop the scan before applying a changed policy or explicit revocation.
        if let Some(picker) =
            self.compositor.find::<ui::overlay::Overlay<
                ui::Picker<helix_vcs::FileChange, crate::commands::FileChangeData>,
            >>()
        {
            picker.content.cancel_background_task();
        }
        self.editor.workspace_trust.set_config(config.into());
        let documents: Vec<_> = self.editor.documents().map(|doc| doc.id()).collect();
        for document in documents {
            self.editor.request_vcs_refresh(document);
        }
    }

    fn refresh_config(&mut self) {
        let mut refresh_config = || -> Result<(), Error> {
            let default_config = Config::load_default()
                .map_err(|err| anyhow::anyhow!("Failed to load config: {}", err))?;
            // Apply any change to editor.workspace_trust before reading local language config.
            self.refresh_workspace_trust(&default_config.editor.workspace_trust);

            // Update the syntax language loader before setting the theme. Setting the theme will
            // call `Loader::set_scopes` which must be done before the documents are re-parsed for
            // the sake of locals highlighting.
            let lang_loader = helix_core::config::user_lang_loader(&self.editor.workspace_trust)?;
            self.editor.syn_loader.store(Arc::new(lang_loader));
            Self::load_configured_theme(
                &mut self.editor,
                &default_config,
                &mut self.terminal,
                self.theme_mode,
            );

            // Re-parse any open documents with the new language config.
            let lang_loader = self.editor.syn_loader.load();
            for document in self.editor.documents.values_mut() {
                // Re-detect .editorconfig
                document.detect_editor_config();
                document.detect_language(&lang_loader);
                let diagnostics = Editor::doc_diagnostics(
                    &self.editor.language_servers,
                    &self.editor.diagnostics,
                    document,
                );
                document.replace_diagnostics(diagnostics, &[], None);
            }

            self.terminal.reconfigure((&default_config.editor).into())?;
            // Store new config
            self.config.store(Arc::new(default_config));
            Ok(())
        };

        match refresh_config() {
            Ok(_) => {
                self.editor.set_status("Config refreshed");
            }
            Err(err) => {
                self.editor.set_error(err.to_string());
            }
        }
    }

    /// Load the theme set in configuration
    fn load_configured_theme(
        editor: &mut Editor,
        config: &Config,
        terminal: &mut Terminal,
        mode: Option<theme::Mode>,
    ) {
        let true_color = terminal.backend().supports_true_color()
            || config.editor.true_color
            || crate::true_color();
        let theme = config
            .theme
            .as_ref()
            .and_then(|theme_config| {
                let theme = theme_config.choose(mode);
                editor
                    .theme_loader
                    .load(theme)
                    .map_err(|e| {
                        log::warn!("failed to load theme `{}` - {}", theme, e);
                        e
                    })
                    .ok()
                    .filter(|theme| {
                        let colors_ok = true_color || theme.is_16_color();
                        if !colors_ok {
                            log::warn!(
                                "loaded theme `{}` but cannot use it because true color \
                                support is not enabled",
                                theme.name()
                            );
                        }
                        colors_ok
                    })
            })
            .unwrap_or_else(|| editor.theme_loader.default_theme(true_color));
        let _ = editor.set_theme(theme);
    }

    #[cfg(windows)]
    // no signal handling available on windows
    pub async fn handle_signals(&mut self, _signal: ()) -> bool {
        true
    }

    #[cfg(not(windows))]
    pub async fn handle_signals(&mut self, signal: i32) -> bool {
        match signal {
            signal::SIGTSTP => {
                self.restore_term().unwrap();

                // SAFETY:
                //
                // - helix must have permissions to send signals to all processes in its signal
                //   group, either by already having the requisite permission, or by having the
                //   user's UID / EUID / SUID match that of the receiving process(es).
                let res = unsafe {
                    // A pid of 0 sends the signal to the entire process group, allowing the user to
                    // regain control of their terminal if the editor was spawned under another process
                    // (e.g. when running `git commit`).
                    //
                    // We have to send SIGSTOP (not SIGTSTP) to the entire process group, because,
                    // as mentioned above, the terminal will get stuck if `helix` was spawned from
                    // an external process and that process waits for `helix` to complete. This may
                    // be an issue with signal-hook-tokio, but the author of signal-hook believes it
                    // could be a tokio issue instead:
                    // https://github.com/vorner/signal-hook/issues/132
                    libc::kill(0, signal::SIGSTOP)
                };

                if res != 0 {
                    let err = std::io::Error::last_os_error();
                    eprintln!("{}", err);
                    let res = err.raw_os_error().unwrap_or(1);
                    std::process::exit(res);
                }
            }
            signal::SIGCONT => {
                // Copy/Paste from same issue from neovim:
                // https://github.com/neovim/neovim/issues/12322
                // https://github.com/neovim/neovim/pull/13084
                for retries in 1..=10 {
                    match self.terminal.claim() {
                        Ok(()) => break,
                        Err(err) if retries == 10 => panic!("Failed to claim terminal: {}", err),
                        Err(_) => continue,
                    }
                }

                // redraw the terminal
                let area = self.terminal.size();
                self.compositor.resize(area);
                self.terminal.clear().expect("couldn't clear terminal");

                self.render().await;
            }
            signal::SIGUSR1 => {
                self.refresh_config();
                self.render().await;
            }
            signal::SIGTERM | signal::SIGINT => {
                self.restore_term().unwrap();
                return false;
            }
            _ => unreachable!(),
        }

        true
    }

    pub async fn handle_idle_timeout(&mut self) {
        let mut cx = crate::compositor::Context {
            editor: &mut self.editor,
            jobs: &mut self.jobs,
            scroll: None,
        };
        let should_render = self.compositor.handle_event(&Event::IdleTimeout, &mut cx);
        if should_render || self.editor.needs_redraw {
            self.render().await;
        }
    }

    pub fn handle_document_write(&mut self, doc_save_event: DocumentSavedEventResult) {
        let doc_save_event = match doc_save_event {
            Ok(event) => event,
            Err(err) => {
                self.editor.set_error(err.to_string());
                return;
            }
        };

        let doc = match self.editor.document_mut(doc_save_event.doc_id) {
            None => {
                warn!(
                    "received document saved event for non-existent doc id: {}",
                    doc_save_event.doc_id
                );

                return;
            }
            Some(doc) => doc,
        };

        debug!(
            "document {:?} saved with revision {}",
            doc.path(),
            doc_save_event.revision
        );

        doc.set_last_saved_revision(doc_save_event.revision, doc_save_event.save_time);
        let review_error = doc
            .save_review_comments_after_source_write(&doc_save_event.text, &doc_save_event.path)
            .err()
            .map(|error| format!("Source saved, but cannot save review anchors: {error:#}"));

        let lines = doc_save_event.text.len_lines();
        let size = doc_save_event.text.len_bytes();

        enum Size {
            Bytes(u16),
            HumanReadable(f32, &'static str),
        }

        impl std::fmt::Display for Size {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                match self {
                    Self::Bytes(bytes) => write!(f, "{bytes}B"),
                    Self::HumanReadable(size, suffix) => write!(f, "{size:.1}{suffix}"),
                }
            }
        }

        let size = if size < 1024 {
            Size::Bytes(size as u16)
        } else {
            const SUFFIX: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
            let mut size = size as f32;
            let mut i = 0;
            while i < SUFFIX.len() - 1 && size >= 1024.0 {
                size /= 1024.0;
                i += 1;
            }
            Size::HumanReadable(size, SUFFIX[i])
        };

        self.editor
            .set_doc_path_after_save(doc_save_event.doc_id, &doc_save_event.path);
        // TODO: fix being overwritten by lsp
        self.editor.set_status(format!(
            "'{}' written, {lines}L {size}",
            get_relative_path(&doc_save_event.path).to_string_lossy(),
        ));
        if let Some(error) = review_error {
            self.editor.set_error(error);
        }
    }

    #[inline(always)]
    pub async fn handle_editor_event(&mut self, event: EditorEvent) -> bool {
        log::debug!("received editor event: {:?}", event);

        match event {
            EditorEvent::DocumentSaved(event) => {
                self.handle_document_write(event);
                self.render().await;
            }
            EditorEvent::ConfigEvent(event) => {
                self.handle_config_events(event);
                self.render().await;
            }
            EditorEvent::LanguageServerMessage((id, call)) => {
                self.handle_language_server_batch((id, call)).await;
                // limit render calls for fast language server messages
                helix_event::request_redraw();
            }
            EditorEvent::DebuggerEvent((id, payload)) => {
                let needs_render = self.editor.handle_debugger_message(id, payload).await;
                if needs_render {
                    self.render().await;
                }
            }
            EditorEvent::Redraw => {
                self.render().await;
            }
            EditorEvent::ReviewComments => {
                if self.editor.reload_review_comments() {
                    self.render().await;
                }
            }
            EditorEvent::IdleTimer => {
                self.editor.clear_idle_timer();
                self.handle_idle_timeout().await;

                #[cfg(feature = "integration")]
                {
                    return true;
                }
            }
        }

        false
    }

    async fn handle_terminal_event_batch<S>(
        &mut self,
        first: std::io::Result<TerminalEvent>,
        input: &mut S,
    ) where
        S: Stream<Item = std::io::Result<TerminalEvent>> + Unpin,
    {
        if !matches!(&first, Ok(TerminalEvent::Key(_))) || !self.can_batch_terminal_keys() {
            self.handle_terminal_events(first).await;
            return;
        }
        let started = std::time::Instant::now();
        let mut redraw = self.handle_terminal_event(first);
        for _ in 1..64 {
            if self.editor.should_close()
                || !self.can_batch_terminal_keys()
                || started.elapsed() >= std::time::Duration::from_millis(2)
            {
                break;
            }
            let Some(event) = next_ready(input).await else {
                break;
            };
            // Resize, paste and focus changes form a presentation boundary.
            if !matches!(&event, Ok(TerminalEvent::Key(_))) {
                if redraw && !self.editor.should_close() {
                    self.render().await;
                }
                self.handle_terminal_events(event).await;
                return;
            }
            redraw |= self.handle_terminal_event(event);
        }
        if redraw && !self.editor.should_close() {
            self.render().await;
        }
        // Let background hooks drain their bounded queues before the next
        // input batch, including on a single-thread runtime.
        tokio::task::yield_now().await;
    }

    fn can_batch_terminal_keys(&mut self) -> bool {
        // Menus, prompts and completion popups can initialize or refresh their
        // matches during rendering. Preserve that presentation between keys.
        self.compositor.is_single_layer::<ui::EditorView>()
            && self
                .compositor
                .find::<ui::EditorView>()
                .is_some_and(|view| view.completion.is_none())
    }

    pub async fn handle_terminal_events(&mut self, event: std::io::Result<TerminalEvent>) {
        let redraw = self.handle_terminal_event(event);
        if redraw && !self.editor.should_close() {
            self.render().await;
        }
    }

    fn handle_terminal_event(&mut self, event: std::io::Result<TerminalEvent>) -> bool {
        #[cfg(not(windows))]
        use termina::escape::csi;

        let mut cx = crate::compositor::Context {
            editor: &mut self.editor,
            jobs: &mut self.jobs,
            scroll: None,
        };
        // Handle key events
        let should_redraw = match event.unwrap() {
            #[cfg(not(windows))]
            termina::Event::WindowResized(termina::WindowSize { rows, cols, .. }) => {
                self.terminal
                    .resize(Rect::new(0, 0, cols, rows))
                    .expect("Unable to resize terminal");

                let area = self.terminal.size();

                self.compositor.resize(area);

                self.compositor
                    .handle_event(&Event::Resize(cols, rows), &mut cx)
            }
            #[cfg(not(windows))]
            // Ignore keyboard release events.
            termina::Event::Key(termina::event::KeyEvent {
                kind: termina::event::KeyEventKind::Release,
                ..
            }) => false,
            #[cfg(not(windows))]
            termina::Event::Csi(csi::Csi::Mode(csi::Mode::ReportTheme(mode))) => {
                let config = self.config.load();
                let mode = mode.into();
                let mode_changed = self.theme_mode.as_ref().is_none_or(|m| m != &mode);
                if mode_changed && config.theme.as_ref().is_some_and(|t| t.is_adaptive()) {
                    self.theme_mode = Some(mode);
                    Self::load_configured_theme(
                        &mut self.editor,
                        &config,
                        &mut self.terminal,
                        self.theme_mode,
                    );
                    true
                } else {
                    false
                }
            }
            #[cfg(windows)]
            TerminalEvent::Resize(width, height) => {
                self.terminal
                    .resize(Rect::new(0, 0, width, height))
                    .expect("Unable to resize terminal");

                let area = self.terminal.size();

                self.compositor.resize(area);

                self.compositor
                    .handle_event(&Event::Resize(width, height), &mut cx)
            }
            #[cfg(windows)]
            // Ignore keyboard release events.
            crossterm::event::Event::Key(crossterm::event::KeyEvent {
                kind: crossterm::event::KeyEventKind::Release,
                ..
            }) => false,
            #[cfg(not(windows))]
            event if event.is_escape() => false,
            event => self.compositor.handle_event(&event.into(), &mut cx),
        };

        should_redraw
    }

    async fn handle_language_server_batch(&mut self, first: (LanguageServerId, helix_lsp::Call)) {
        let mut messages = vec![first];
        for _ in 1..64 {
            let Some(message) = next_ready(&mut self.editor.language_servers.incoming).await else {
                break;
            };
            messages.push(message);
        }
        let bytes: usize = messages
            .iter()
            .map(|(_, call)| match call {
                helix_lsp::Call::Notification(call) => call.params.raw_len(),
                helix_lsp::Call::MethodCall(call) => call.params.raw_len(),
                helix_lsp::Call::Invalid { .. } => 0,
            })
            .sum();
        if bytes >= 64 * 1024 {
            self.lsp_preparation = Some(tokio::spawn(helix_event::spawn_cpu(move || {
                diagnostic_batch::coalesce(messages)
            })));
            return;
        }
        self.pending_lsp_messages
            .extend(diagnostic_batch::coalesce(messages));
        if let Some(message) = self.pending_lsp_messages.pop_front() {
            self.handle_prepared_language_server_message(message).await;
        }
    }

    async fn handle_prepared_language_server_message(
        &mut self,
        message: diagnostic_batch::PreparedMessage,
    ) {
        match message {
            diagnostic_batch::PreparedMessage::Diagnostics(server, params) => {
                self.handle_publish_diagnostics(server, params)
            }
            diagnostic_batch::PreparedMessage::Call(server, call) => {
                self.handle_language_server_message(call, server).await
            }
            diagnostic_batch::PreparedMessage::Malformed(error) => {
                log::error!("failed to parse publishDiagnostics: {error}")
            }
        }
    }

    fn handle_publish_diagnostics(
        &mut self,
        server_id: LanguageServerId,
        params: lsp::PublishDiagnosticsParams,
    ) {
        let uri = match params.uri.try_into() {
            Ok(uri) => uri,
            Err(error) => {
                log::error!("{error}");
                return;
            }
        };
        let Some(server) = self.editor.language_server_by_id(server_id) else {
            return;
        };
        if !server.is_initialized() {
            log::error!(
                "Discarding publishDiagnostic notification sent by an uninitialized server: {}",
                server.name()
            );
            return;
        }
        let provider = helix_core::diagnostic::DiagnosticProvider::Lsp {
            server_id,
            identifier: None,
        };
        self.editor
            .handle_lsp_diagnostics(&provider, uri, params.version, params.diagnostics);
    }

    pub async fn handle_language_server_message(
        &mut self,
        call: helix_lsp::Call,
        server_id: LanguageServerId,
    ) {
        use helix_lsp::{Call, MethodCall, Notification};

        macro_rules! language_server {
            () => {
                match self.editor.language_server_by_id(server_id) {
                    Some(language_server) => language_server,
                    None => {
                        warn!("can't find language server with id `{}`", server_id);
                        return;
                    }
                }
            };
        }

        match call {
            Call::Notification(helix_lsp::jsonrpc::Notification { method, params, .. }) => {
                let notification = match Notification::parse(&method, params) {
                    Ok(notification) => notification,
                    Err(helix_lsp::Error::Unhandled) => {
                        info!("Ignoring Unhandled notification from Language Server");
                        return;
                    }
                    Err(err) => {
                        error!(
                            "Ignoring unknown notification from Language Server: {}",
                            err
                        );
                        return;
                    }
                };

                match notification {
                    Notification::Initialized => {
                        let language_server = language_server!();

                        // Trigger a workspace/didChangeConfiguration notification after initialization.
                        // This might not be required by the spec but Neovim does this as well, so it's
                        // probably a good idea for compatibility.
                        if let Some(config) = language_server.config() {
                            language_server.did_change_configuration(config.clone());
                        }

                        helix_event::dispatch(helix_view::events::LanguageServerInitialized {
                            editor: &mut self.editor,
                            server_id,
                        });
                    }
                    Notification::PublishDiagnostics(params) => {
                        self.handle_publish_diagnostics(server_id, params)
                    }
                    Notification::ShowMessage(params) => {
                        self.handle_show_message(params.typ, params.message);
                    }
                    Notification::LogMessage(params) => {
                        log::info!("window/logMessage: {:?}", params);
                    }
                    Notification::ProgressMessage(params)
                        if !self
                            .compositor
                            .has_component(std::any::type_name::<ui::Prompt>()) =>
                    {
                        let editor_view = self
                            .compositor
                            .find::<ui::EditorView>()
                            .expect("expected at least one EditorView");
                        let lsp::ProgressParams {
                            token,
                            value: lsp::ProgressParamsValue::WorkDone(work),
                        } = params;
                        let (title, message, percentage) = match &work {
                            lsp::WorkDoneProgress::Begin(lsp::WorkDoneProgressBegin {
                                title,
                                message,
                                percentage,
                                ..
                            }) => (Some(title), message, percentage),
                            lsp::WorkDoneProgress::Report(lsp::WorkDoneProgressReport {
                                message,
                                percentage,
                                ..
                            }) => (None, message, percentage),
                            lsp::WorkDoneProgress::End(lsp::WorkDoneProgressEnd { message }) => {
                                if message.is_some() {
                                    (None, message, &None)
                                } else {
                                    self.lsp_progress.end_progress(server_id, &token);
                                    if !self.lsp_progress.is_progressing(server_id) {
                                        editor_view.spinners_mut().get_or_create(server_id).stop();
                                        handlers::diagnostics::request_all_document_diagnostics_for_language_server(
                                            &mut self.editor,
                                            server_id,
                                        );
                                    }
                                    self.editor.clear_status();

                                    // we want to render to clear any leftover spinners or messages
                                    return;
                                }
                            }
                        };

                        if self.editor.config().lsp.display_progress_messages {
                            let title =
                                title.or_else(|| self.lsp_progress.title(server_id, &token));
                            if title.is_some() || percentage.is_some() || message.is_some() {
                                use std::fmt::Write as _;
                                let mut status = format!("{}: ", language_server!().name());
                                if let Some(percentage) = percentage {
                                    write!(status, "{percentage:>2}% ").unwrap();
                                }
                                if let Some(title) = title {
                                    status.push_str(title);
                                }
                                if title.is_some() && message.is_some() {
                                    status.push_str(" ⋅ ");
                                }
                                if let Some(message) = message {
                                    status.push_str(message);
                                }
                                self.editor.set_status(status);
                            }
                        }

                        match work {
                            lsp::WorkDoneProgress::Begin(begin_status) => {
                                self.lsp_progress
                                    .begin(server_id, token.clone(), begin_status);
                            }
                            lsp::WorkDoneProgress::Report(report_status) => {
                                self.lsp_progress
                                    .update(server_id, token.clone(), report_status);
                            }
                            lsp::WorkDoneProgress::End(_) => {
                                self.lsp_progress.end_progress(server_id, &token);
                                if !self.lsp_progress.is_progressing(server_id) {
                                    editor_view.spinners_mut().get_or_create(server_id).stop();
                                    handlers::diagnostics::request_all_document_diagnostics_for_language_server(
                                        &mut self.editor,
                                        server_id,
                                    );
                                };
                            }
                        }
                    }
                    Notification::ProgressMessage(_params) => {
                        // do nothing
                    }
                    Notification::Exit => {
                        let status =
                            format!("Language server exited: {}", language_server!().name());
                        self.editor.set_status(status);

                        // LSPs may produce diagnostics for files that haven't been opened in helix,
                        // we need to clear those and remove the entries from the list if this leads to
                        // an empty diagnostic list for said files
                        for diags in self.editor.diagnostics.values_mut() {
                            diags.retain(|(_, provider)| {
                                provider.language_server_id() != Some(server_id)
                            });
                        }

                        self.editor.diagnostics.retain(|_, diags| !diags.is_empty());

                        // Clear any diagnostics for documents with this server open.
                        for doc in self.editor.documents_mut() {
                            doc.clear_diagnostics_for_language_server(server_id);
                        }

                        helix_event::dispatch(helix_view::events::LanguageServerExited {
                            editor: &mut self.editor,
                            server_id,
                        });

                        // Remove the language server from the registry.
                        self.editor.language_servers.remove_by_id(server_id);
                    }
                }
            }
            Call::MethodCall(helix_lsp::jsonrpc::MethodCall {
                method, params, id, ..
            }) => {
                let reply = match MethodCall::parse(&method, params) {
                    Err(helix_lsp::Error::Unhandled) => {
                        error!(
                            "Language Server: Method {} not found in request {}",
                            method, id
                        );
                        Err(helix_lsp::jsonrpc::Error {
                            code: helix_lsp::jsonrpc::ErrorCode::MethodNotFound,
                            message: format!("Method not found: {}", method),
                            data: None,
                        })
                    }
                    Err(err) => {
                        log::error!(
                            "Language Server: Received malformed method call {} in request {}: {}",
                            method,
                            id,
                            err
                        );
                        Err(helix_lsp::jsonrpc::Error {
                            code: helix_lsp::jsonrpc::ErrorCode::ParseError,
                            message: format!("Malformed method call: {}", method),
                            data: None,
                        })
                    }
                    Ok(MethodCall::WorkDoneProgressCreate(params)) => {
                        self.lsp_progress.create(server_id, params.token);

                        let editor_view = self
                            .compositor
                            .find::<ui::EditorView>()
                            .expect("expected at least one EditorView");
                        let spinner = editor_view.spinners_mut().get_or_create(server_id);
                        if spinner.is_stopped() {
                            spinner.start();
                        }

                        Ok(serde_json::Value::Null)
                    }
                    Ok(MethodCall::ApplyWorkspaceEdit(params)) => {
                        let language_server = language_server!();
                        if language_server.is_initialized() {
                            let offset_encoding = language_server.offset_encoding();
                            let res = self
                                .editor
                                .apply_workspace_edit(offset_encoding, &params.edit);

                            Ok(json!(lsp::ApplyWorkspaceEditResponse {
                                applied: res.is_ok(),
                                failure_reason: res.as_ref().err().map(|err| err.kind.to_string()),
                                failed_change: res
                                    .as_ref()
                                    .err()
                                    .map(|err| err.failed_change_idx as u32),
                            }))
                        } else {
                            Err(helix_lsp::jsonrpc::Error {
                                code: helix_lsp::jsonrpc::ErrorCode::InvalidRequest,
                                message: "Server must be initialized to request workspace edits"
                                    .to_string(),
                                data: None,
                            })
                        }
                    }
                    Ok(MethodCall::WorkspaceFolders) => {
                        Ok(json!(&*language_server!().workspace_folders().await))
                    }
                    Ok(MethodCall::WorkspaceConfiguration(params)) => {
                        let language_server = language_server!();
                        let result: Vec<_> = params
                            .items
                            .iter()
                            .map(|item| {
                                let mut config = language_server.config()?;
                                if let Some(section) = item.section.as_ref() {
                                    // for some reason some lsps send an empty string (observed in 'vscode-eslint-language-server')
                                    if !section.is_empty() {
                                        for part in section.split('.') {
                                            config = config.get(part)?;
                                        }
                                    }
                                }
                                Some(config)
                            })
                            .collect();
                        Ok(json!(result))
                    }
                    Ok(MethodCall::RegisterCapability(params)) => {
                        if let Some(client) = self.editor.language_servers.get_by_id(server_id) {
                            for reg in params.registrations {
                                match reg.method.as_str() {
                                    lsp::notification::DidChangeWatchedFiles::METHOD => {
                                        let Some(options) = reg.register_options else {
                                            continue;
                                        };
                                        let ops: lsp::DidChangeWatchedFilesRegistrationOptions =
                                            match serde_json::from_value(options) {
                                                Ok(ops) => ops,
                                                Err(err) => {
                                                    log::warn!("Failed to deserialize DidChangeWatchedFilesRegistrationOptions: {err}");
                                                    continue;
                                                }
                                            };
                                        self.editor.language_servers.file_event_handler.register(
                                            client.id(),
                                            Arc::downgrade(client),
                                            reg.id,
                                            ops,
                                        )
                                    }
                                    _ => {
                                        // Language Servers based on the `vscode-languageserver-node` library often send
                                        // client/registerCapability even though we do not enable dynamic registration
                                        // for most capabilities. We should send a MethodNotFound JSONRPC error in this
                                        // case but that rejects the registration promise in the server which causes an
                                        // exit. So we work around this by ignoring the request and sending back an OK
                                        // response.
                                        log::warn!("Ignoring a client/registerCapability request because dynamic capability registration is not enabled. Please report this upstream to the language server");
                                    }
                                }
                            }
                        }

                        Ok(serde_json::Value::Null)
                    }
                    Ok(MethodCall::UnregisterCapability(params)) => {
                        for unreg in params.unregisterations {
                            match unreg.method.as_str() {
                                lsp::notification::DidChangeWatchedFiles::METHOD => {
                                    self.editor
                                        .language_servers
                                        .file_event_handler
                                        .unregister(server_id, unreg.id);
                                }
                                _ => {
                                    log::warn!("Received unregistration request for unsupported method: {}", unreg.method);
                                }
                            }
                        }
                        Ok(serde_json::Value::Null)
                    }
                    Ok(MethodCall::ShowDocument(params)) => {
                        let language_server = language_server!();
                        let offset_encoding = language_server.offset_encoding();

                        let result = self.handle_show_document(params, offset_encoding);
                        Ok(json!(result))
                    }
                    Ok(MethodCall::WorkspaceDiagnosticRefresh) => {
                        let server_id = language_server!().id();
                        handlers::diagnostics::request_all_document_diagnostics_for_language_server(
                            &mut self.editor,
                            server_id,
                        );

                        Ok(serde_json::Value::Null)
                    }
                    Ok(MethodCall::ShowMessageRequest(params)) => {
                        if let Some(actions) = params.actions.filter(|a| !a.is_empty()) {
                            let id = id.clone();
                            let select = ui::Select::new(
                                params.message,
                                actions,
                                (),
                                move |editor, action, event| {
                                    let reply = match event {
                                        ui::PromptEvent::Update => return,
                                        ui::PromptEvent::Validate => Some(action.clone()),
                                        ui::PromptEvent::Abort => None,
                                    };
                                    if let Some(language_server) =
                                        editor.language_server_by_id(server_id)
                                    {
                                        if let Err(err) =
                                            language_server.reply(id.clone(), Ok(json!(reply)))
                                        {
                                            log::error!(
                                                "Failed to send reply to server '{}' request {id}: {err}",
                                                language_server.name()
                                            );
                                        }
                                    }
                                },
                            );
                            self.compositor
                                .replace_or_push("lsp-show-message-request", select);
                            // Avoid sending a reply. The `Select` callback above sends the reply.
                            return;
                        } else {
                            self.handle_show_message(params.typ, params.message);
                            Ok(serde_json::Value::Null)
                        }
                    }
                };

                let language_server = language_server!();
                if let Err(err) = language_server.reply(id.clone(), reply) {
                    log::error!(
                        "Failed to send reply to server '{}' request {id}: {err}",
                        language_server.name()
                    );
                }
            }
            Call::Invalid { id } => log::error!("LSP invalid method call id={:?}", id),
        }
    }

    fn handle_show_message(&mut self, message_type: lsp::MessageType, message: String) {
        if self.config.load().editor.lsp.display_messages {
            match message_type {
                lsp::MessageType::ERROR => self.editor.set_error(message),
                lsp::MessageType::WARNING => self.editor.set_warning(message),
                _ => self.editor.set_status(message),
            }
        }
    }

    fn handle_show_document(
        &mut self,
        params: lsp::ShowDocumentParams,
        offset_encoding: helix_lsp::OffsetEncoding,
    ) -> lsp::ShowDocumentResult {
        if let lsp::ShowDocumentParams {
            external: Some(true),
            uri,
            ..
        } = params
        {
            self.jobs.callback(crate::open_external_url_callback(uri));
            return lsp::ShowDocumentResult { success: true };
        };

        let lsp::ShowDocumentParams {
            uri,
            selection,
            take_focus,
            ..
        } = params;

        let uri = match helix_core::Uri::try_from(uri) {
            Ok(uri) => uri,
            Err(err) => {
                log::error!("{err}");
                return lsp::ShowDocumentResult { success: false };
            }
        };
        // If `Uri` gets another variant other than `Path` this may not be valid.
        let path = uri.as_path().expect("URIs are valid paths");

        // Determine the focus strategy based on the current UI state and LSP request:
        // 1. If there is no pop-up overlay, jump directly (Replace).
        // 2. If there is a pop-up overlay, unless the LSP forces take_focus, only load in the background (Load) to prevent interruption of input.
        // Note: We assume layer_count() == 1 means only the EditorView is present (no popups/overlays).
        let action = if self.compositor.layer_count() == 1 {
            helix_view::editor::Action::Replace
        } else {
            match take_focus {
                Some(true) => helix_view::editor::Action::Replace,
                _ => helix_view::editor::Action::Load,
            }
        };

        let doc_id = match self.editor.open(path, action) {
            Ok(id) => id,
            Err(err) => {
                log::error!("failed to open path: {:?}: {:?}", uri, err);
                return lsp::ShowDocumentResult { success: false };
            }
        };

        let doc = doc_mut!(self.editor, &doc_id);
        if let Some(range) = selection {
            // TODO: convert inside server
            if let Some(new_range) = lsp_range_to_range(doc.text(), range, offset_encoding) {
                let view = view_mut!(self.editor);

                // we flip the range so that the cursor sits on the start of the symbol
                // (for example start of the function).
                doc.set_selection(view.id, Selection::single(new_range.head, new_range.anchor));
                if action.align_view(view, doc.id()) {
                    align_view(doc, view, Align::Center);
                }
            } else {
                log::warn!("lsp position out of bounds - {:?}", range);
            };
        };
        lsp::ShowDocumentResult { success: true }
    }

    fn restore_term(&mut self) -> std::io::Result<()> {
        use helix_view::graphics::CursorKind;
        self.cursor_smear.clear();
        self.cursor_smear_last_position = None;
        self.cursor_smear_frame = None;
        self.terminal
            .backend_mut()
            .show_cursor(CursorKind::Block)
            .ok();
        self.terminal.restore()
    }

    #[cfg(all(not(feature = "integration"), not(windows)))]
    pub fn event_stream(&self) -> impl Stream<Item = std::io::Result<TerminalEvent>> + Unpin {
        use termina::{escape::csi, Terminal as _};
        let reader = self.terminal.backend().terminal().event_reader();
        termina::EventStream::new(reader, |event| {
            // Accept either non-escape sequences or theme mode updates.
            !event.is_escape()
                || matches!(
                    event,
                    termina::Event::Csi(csi::Csi::Mode(csi::Mode::ReportTheme(_)))
                )
        })
    }

    #[cfg(all(not(feature = "integration"), windows))]
    pub fn event_stream(&self) -> impl Stream<Item = std::io::Result<TerminalEvent>> + Unpin {
        crossterm::event::EventStream::new()
    }

    #[cfg(feature = "integration")]
    pub fn event_stream(&self) -> impl Stream<Item = std::io::Result<TerminalEvent>> + Unpin {
        use std::{
            pin::Pin,
            task::{Context, Poll},
        };

        /// A dummy stream that never polls as ready.
        pub struct DummyEventStream;

        impl Stream for DummyEventStream {
            type Item = std::io::Result<TerminalEvent>;

            fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
                Poll::Pending
            }
        }

        DummyEventStream
    }

    pub async fn run<S>(&mut self, input_stream: &mut S) -> Result<i32, Error>
    where
        S: Stream<Item = std::io::Result<TerminalEvent>> + Unpin,
    {
        self.terminal.claim()?;

        self.event_loop(input_stream).await;

        let close_errs = self.close().await;

        self.restore_term()?;

        for err in close_errs {
            self.editor.exit_code = 1;
            eprintln!("Error: {}", err);
        }

        Ok(self.editor.exit_code)
    }

    pub async fn close(&mut self) -> Vec<anyhow::Error> {
        // [NOTE] we intentionally do not return early for errors because we
        //        want to try to run as much cleanup as we can, regardless of
        //        errors along the way
        let mut errs = Vec::new();

        if let Err(err) = self
            .jobs
            .finish(&mut self.editor, Some(&mut self.compositor))
            .await
        {
            log::error!("Error executing job: {}", err);
            errs.push(err);
        };

        if let Err(err) = self.editor.flush_writes().await {
            log::error!("Error writing: {}", err);
            errs.push(err);
        }

        self.editor.close_language_servers(None).await;

        errs
    }
}

impl ui::menu::Item for lsp::MessageActionItem {
    type Data = ();
    fn format(&self, _data: &Self::Data) -> tui::widgets::Row<'_> {
        self.title.as_str().into()
    }
}
