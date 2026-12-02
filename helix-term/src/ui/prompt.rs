use crate::compositor::{Component, Compositor, Context, Event, EventResult};
use crate::{alt, ctrl, key, shift, ui};
use arc_swap::ArcSwap;
use helix_core::syntax;
use helix_view::document::Mode;
use helix_view::input::KeyEvent;
use helix_view::keyboard::KeyCode;
use std::sync::Arc;
use std::{
    borrow::Cow,
    ops::{Range, RangeFrom},
};
use tui::buffer::Buffer as Surface;
use tui::text::Span;
use tui::widgets::{Block, Widget};

use helix_core::{
    unicode::segmentation::{GraphemeCursor, UnicodeSegmentation},
    unicode::width::UnicodeWidthStr,
    Position, RopeSlice, Syntax,
};
use helix_view::{
    graphics::{CursorKind, Margin, Rect},
    theme::Theme,
    Editor,
};

type PromptCharHandler = Box<dyn Fn(&mut Prompt, char, &Context)>;

pub type Completion = (RangeFrom<usize>, Span<'static>);
type CompletionFn = Box<dyn FnMut(&Editor, &str) -> Vec<Completion>>;
type CallbackFn = Box<dyn FnMut(&mut Context, &str, PromptEvent)>;
pub type DocFn = Box<dyn Fn(&str) -> Option<Cow<str>>>;

pub struct Prompt {
    prompt: Cow<'static, str>,
    line: String,
    cursor: usize,
    rendered_area: Option<Rect>,
    completion: Vec<Completion>,
    selection: Option<usize>,
    history_register: Option<char>,
    history_pos: Option<usize>,
    completion_fn: CompletionFn,
    callback_fn: CallbackFn,
    pub doc_fn: DocFn,
    next_char_handler: Option<PromptCharHandler>,
    language: Option<(&'static str, Arc<ArcSwap<syntax::Loader>>)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PromptEvent {
    /// The prompt input has been updated.
    Update,
    /// Validate and finalize the change.
    Validate,
    /// Abort the change, reverting to the initial state.
    Abort,
}

pub enum CompletionDirection {
    Forward,
    Backward,
}

#[derive(Debug, Clone, Copy)]
pub enum Movement {
    BackwardChar(usize),
    BackwardWord(usize),
    ForwardChar(usize),
    ForwardWord(usize),
    StartOfLine,
    EndOfLine,
    None,
}

fn is_word_sep(c: char) -> bool {
    c == std::path::MAIN_SEPARATOR || c.is_whitespace()
}

struct InputWindow {
    bytes: Range<usize>,
    cursor_col: usize,
    elide_left: bool,
    elide_right: bool,
}

fn display_grapheme(grapheme: &str) -> &str {
    match grapheme {
        "\t" => "    ",
        "\r" | "\n" | "\r\n" => "↵",
        _ if grapheme.chars().any(char::is_control) => "�",
        _ => grapheme,
    }
}

impl Prompt {
    pub fn new(
        prompt: Cow<'static, str>,
        history_register: Option<char>,
        completion_fn: impl FnMut(&Editor, &str) -> Vec<Completion> + 'static,
        callback_fn: impl FnMut(&mut Context, &str, PromptEvent) + 'static,
    ) -> Self {
        Self {
            prompt,
            line: String::new(),
            cursor: 0,
            rendered_area: None,
            completion: Vec::new(),
            selection: None,
            history_register,
            history_pos: None,
            completion_fn: Box::new(completion_fn),
            callback_fn: Box::new(callback_fn),
            doc_fn: Box::new(|_| None),
            next_char_handler: None,
            language: None,
        }
    }

    /// Gets the byte index in the input representing the current cursor location.
    #[inline]
    pub(crate) fn position(&self) -> usize {
        self.cursor
    }

    pub fn with_line(mut self, line: String, editor: &Editor) -> Self {
        self.set_line(line, editor);
        self
    }

    pub fn set_line(&mut self, line: String, editor: &Editor) {
        let cursor = line.len();
        self.line = line;
        self.cursor = cursor;
        self.recalculate_completion(editor);
    }

    pub fn with_language(
        mut self,
        language: &'static str,
        loader: Arc<ArcSwap<syntax::Loader>>,
    ) -> Self {
        self.language = Some((language, loader));
        self
    }

    pub fn line(&self) -> &String {
        &self.line
    }

    pub fn with_history_register(&mut self, history_register: Option<char>) -> &mut Self {
        self.history_register = history_register;
        self
    }

    pub(crate) fn history_register(&self) -> Option<char> {
        self.history_register
    }

    pub(crate) fn first_history_completion<'a>(
        &'a self,
        editor: &'a Editor,
    ) -> Option<Cow<'a, str>> {
        self.history_register
            .and_then(|reg| editor.registers.first(reg, editor))
    }

    pub fn recalculate_completion(&mut self, editor: &Editor) {
        self.exit_selection();
        self.completion = (self.completion_fn)(editor, &self.line);
    }

    fn notify_update(&mut self, cx: &mut Context) {
        (self.callback_fn)(cx, &self.line, PromptEvent::Update);
    }

    /// Compute the cursor position after applying movement
    /// Taken from: <https://github.com/wez/wezterm/blob/e0b62d07ca9bf8ce69a61e30a3c20e7abc48ce7e/termwiz/src/lineedit/mod.rs#L516-L611>
    fn eval_movement(&self, movement: Movement) -> usize {
        match movement {
            Movement::BackwardChar(rep) => {
                let mut position = self.cursor;
                for _ in 0..rep {
                    let mut cursor = GraphemeCursor::new(position, self.line.len(), false);
                    if let Ok(Some(pos)) = cursor.prev_boundary(&self.line, 0) {
                        position = pos;
                    } else {
                        break;
                    }
                }
                position
            }
            Movement::BackwardWord(rep) => {
                let char_indices: Vec<(usize, char)> = self.line.char_indices().collect();
                if char_indices.is_empty() {
                    return self.cursor;
                }
                let mut char_position = char_indices
                    .iter()
                    .position(|(idx, _)| *idx == self.cursor)
                    .unwrap_or(char_indices.len() - 1);

                for _ in 0..rep {
                    if char_position == 0 {
                        break;
                    }

                    let mut found = None;
                    for prev in (0..char_position - 1).rev() {
                        if is_word_sep(char_indices[prev].1) {
                            found = Some(prev + 1);
                            break;
                        }
                    }

                    char_position = found.unwrap_or(0);
                }
                char_indices[char_position].0
            }
            Movement::ForwardWord(rep) => {
                let char_indices: Vec<(usize, char)> = self.line.char_indices().collect();
                if char_indices.is_empty() {
                    return self.cursor;
                }
                let mut char_position = char_indices
                    .iter()
                    .position(|(idx, _)| *idx == self.cursor)
                    .unwrap_or(char_indices.len());

                for _ in 0..rep {
                    // Skip any non-whitespace characters
                    while char_position < char_indices.len()
                        && !is_word_sep(char_indices[char_position].1)
                    {
                        char_position += 1;
                    }

                    // Skip any whitespace characters
                    while char_position < char_indices.len()
                        && is_word_sep(char_indices[char_position].1)
                    {
                        char_position += 1;
                    }

                    // We are now on the start of the next word
                }
                char_indices
                    .get(char_position)
                    .map(|(i, _)| *i)
                    .unwrap_or_else(|| self.line.len())
            }
            Movement::ForwardChar(rep) => {
                let mut position = self.cursor;
                for _ in 0..rep {
                    let mut cursor = GraphemeCursor::new(position, self.line.len(), false);
                    if let Ok(Some(pos)) = cursor.next_boundary(&self.line, 0) {
                        position = pos;
                    } else {
                        break;
                    }
                }
                position
            }
            Movement::StartOfLine => 0,
            Movement::EndOfLine => self.line.len(),
            Movement::None => self.cursor,
        }
    }

    pub fn insert_char(&mut self, c: char, cx: &Context) {
        if let Some(handler) = &self.next_char_handler.take() {
            handler(self, c, cx);

            self.next_char_handler = None;
            return;
        }

        self.line.insert(self.cursor, c);
        let mut cursor = GraphemeCursor::new(self.cursor, self.line.len(), false);
        if let Ok(Some(pos)) = cursor.next_boundary(&self.line, 0) {
            self.cursor = pos;
        }
        self.recalculate_completion(cx.editor);
    }

    pub fn insert_str(&mut self, s: &str, editor: &Editor) {
        self.line.insert_str(self.cursor, s);
        self.cursor += s.len();
        self.recalculate_completion(editor);
    }

    pub fn move_cursor(&mut self, movement: Movement) {
        let pos = self.eval_movement(movement);
        self.cursor = pos
    }

    pub fn move_start(&mut self) {
        self.cursor = 0;
    }

    pub fn move_end(&mut self) {
        self.cursor = self.line.len();
    }

    pub fn delete_char_backwards(&mut self, editor: &Editor) {
        let pos = self.eval_movement(Movement::BackwardChar(1));
        self.line.replace_range(pos..self.cursor, "");
        self.cursor = pos;

        self.recalculate_completion(editor);
    }

    pub fn delete_char_forwards(&mut self, editor: &Editor) {
        let pos = self.eval_movement(Movement::ForwardChar(1));
        self.line.replace_range(self.cursor..pos, "");

        self.recalculate_completion(editor);
    }

    pub fn delete_word_backwards(&mut self, editor: &Editor) {
        let pos = self.eval_movement(Movement::BackwardWord(1));
        self.line.replace_range(pos..self.cursor, "");
        self.cursor = pos;

        self.recalculate_completion(editor);
    }

    pub fn delete_word_forwards(&mut self, editor: &Editor) {
        let pos = self.eval_movement(Movement::ForwardWord(1));
        self.line.replace_range(self.cursor..pos, "");

        self.recalculate_completion(editor);
    }

    pub fn kill_to_start_of_line(&mut self, editor: &Editor) {
        let pos = self.eval_movement(Movement::StartOfLine);
        self.line.replace_range(pos..self.cursor, "");
        self.cursor = pos;

        self.recalculate_completion(editor);
    }

    pub fn kill_to_end_of_line(&mut self, editor: &Editor) {
        let pos = self.eval_movement(Movement::EndOfLine);
        self.line.replace_range(self.cursor..pos, "");

        self.recalculate_completion(editor);
    }

    pub fn clear(&mut self, editor: &Editor) {
        self.line.clear();
        self.cursor = 0;
        self.recalculate_completion(editor);
    }

    pub fn change_history(
        &mut self,
        cx: &mut Context,
        register: char,
        direction: CompletionDirection,
    ) {
        (self.callback_fn)(cx, &self.line, PromptEvent::Abort);
        let mut values = match cx.editor.registers.read(register, cx.editor) {
            Some(values) if values.len() > 0 => values.rev(),
            _ => return,
        };

        let end = values.len().saturating_sub(1);

        let index = match direction {
            CompletionDirection::Forward => self.history_pos.map_or(0, |i| i + 1),
            CompletionDirection::Backward => self
                .history_pos
                .unwrap_or_else(|| values.len())
                .saturating_sub(1),
        }
        .min(end);

        self.line = values.nth(index).unwrap().to_string();
        // Appease the borrow checker.
        drop(values);

        self.history_pos = Some(index);

        self.move_end();
        (self.callback_fn)(cx, &self.line, PromptEvent::Update);
        self.recalculate_completion(cx.editor);
    }

    pub fn change_completion_selection(&mut self, direction: CompletionDirection) {
        if self.completion.is_empty() {
            return;
        }

        let index = match direction {
            CompletionDirection::Forward => self.selection.map_or(0, |i| i + 1),
            CompletionDirection::Backward => {
                self.selection.unwrap_or(0) + self.completion.len() - 1
            }
        } % self.completion.len();

        self.selection = Some(index);

        let (range, item) = &self.completion[index];

        self.line.replace_range(range.clone(), &item.content);

        self.move_end();
    }

    pub fn exit_selection(&mut self) {
        self.selection = None;
    }
}

const BASE_WIDTH: u16 = 30;

impl Prompt {
    fn input_area(&self, area: Rect) -> Rect {
        let label_width = self.prompt.width().min(area.width as usize) as u16;
        let input = area
            .clip_top(area.height.saturating_sub(1))
            .clip_left(label_width);
        input.clip_right(if input.width > 2 { 2 } else { 0 })
    }

    fn input_window(&self, width: usize) -> InputWindow {
        debug_assert!(width > 0);
        let line = self.line.as_str();
        let mut cursor = GraphemeCursor::new(self.cursor, line.len(), true);
        let caret = if cursor.is_boundary(line, 0) == Ok(false) {
            cursor.prev_boundary(line, 0).ok().flatten().unwrap_or(0)
        } else {
            self.cursor
        };
        let before = &line[..caret];
        let after = &line[caret..];
        let caret_width = after
            .graphemes(true)
            .next()
            .map_or(1, |g| display_grapheme(g).width().max(1));
        let before_budget = width.saturating_sub(caret_width);
        let mut start = caret;
        let mut before_width = 0;
        for (byte, grapheme) in before.grapheme_indices(true).rev() {
            let next_width = before_width + display_grapheme(grapheme).width();
            let marker_width = usize::from(byte > 0 && before_budget > 0);
            if next_width + marker_width > before_budget {
                break;
            }
            start = byte;
            before_width = next_width;
        }
        let elide_left = start > 0 && before_budget > 0;
        let cursor_col = before_width + usize::from(elide_left);

        let mut remaining = width - cursor_col;
        let mut end = caret;
        for (offset, grapheme) in after.grapheme_indices(true) {
            let next_end = caret + offset + grapheme.len();
            let grapheme_width = display_grapheme(grapheme).width();
            // A right ellipsis can take a text cell after the caret. Keep the
            // whole grapheme at the caret whenever it fits.
            if grapheme_width > remaining
                || (grapheme_width == remaining && offset > 0 && next_end < line.len())
            {
                break;
            }
            end = next_end;
            remaining -= grapheme_width;
        }
        InputWindow {
            bytes: start..end,
            cursor_col,
            elide_left,
            elide_right: end < line.len() && remaining > 0,
        }
    }

    fn render_input(&self, area: Rect, surface: &mut Surface, theme: &Theme, window: InputWindow) {
        let loader = self.language.as_ref().map(|(_, loader)| loader.load());
        let text = RopeSlice::from(self.line.as_str());
        let syntax =
            self.language
                .as_ref()
                .zip(loader.as_deref())
                .and_then(|((language, _), loader)| {
                    let language = loader.language_for_match(RopeSlice::from(*language))?;
                    Syntax::new(text, language, loader).ok()
                });
        let mut highlighter = syntax
            .as_ref()
            .zip(loader.as_deref())
            .map(|(syntax, loader)| {
                // Parse the full input so a clipped token retains its syntax context.
                syntax.display_highlighter(text, loader, 0..window.bytes.end as u32)
            });
        let prompt_style = theme.get("ui.text");
        let text_style = if self.language.is_some() && syntax.is_none() {
            theme.get("markup.raw.inline")
        } else {
            prompt_style
        };

        let mut x = area.x;
        let y = area.y;
        if window.elide_left {
            surface.set_grapheme(x, y, "…", 1, prompt_style);
            x += 1;
        }
        let start = window.bytes.start;
        for (offset, grapheme) in self.line[window.bytes].grapheme_indices(true) {
            let style = highlighter.as_mut().map_or(text_style, |highlighter| {
                highlighter
                    .seek_to((start + offset) as u32)
                    .iter()
                    .fold(text_style, |style, &highlight| {
                        style.patch(theme.highlight(highlight))
                    })
            });
            let display = display_grapheme(grapheme);
            x = surface.set_stringn(x, y, display, display.width(), style).0;
        }
        if window.elide_right {
            surface.set_grapheme(x, y, "…", 1, prompt_style);
        }
    }

    pub fn render_prompt(&mut self, area: Rect, surface: &mut Surface, cx: &mut Context) {
        self.rendered_area = Some(area);
        if area.area() == 0 {
            return;
        }
        let theme = &cx.editor.theme;
        let prompt_color = theme.get("ui.text");
        let completion_color = theme.get("ui.menu");
        let selected_color = theme.get("ui.menu.selected");
        let suggestion_color = theme.get("ui.text.inactive");
        let background = theme.get("ui.background");
        // completion

        let max_len = self
            .completion
            .iter()
            .map(|(_, completion)| completion.content.len() as u16)
            .max()
            .unwrap_or(BASE_WIDTH)
            .max(BASE_WIDTH);

        let cols = std::cmp::max(1, area.width / max_len);
        let col_width = (area.width.saturating_sub(cols)) / cols;

        let height = (self.completion.len() as u16)
            .div_ceil(cols)
            .min(10) // at most 10 rows (or less)
            .min(area.height.saturating_sub(1));

        let completion_area = Rect::new(
            area.x,
            (area.height - height).saturating_sub(1),
            area.width,
            height,
        );

        if completion_area.height > 0 && !self.completion.is_empty() {
            let area = completion_area;
            let background = theme.get("ui.menu");

            let items = height as usize * cols as usize;

            let offset = self
                .selection
                .map(|selection| selection / items * items)
                .unwrap_or_default();

            surface.clear_with(area, background);

            let mut row = 0;
            let mut col = 0;

            for (i, (_range, completion)) in
                self.completion.iter().enumerate().skip(offset).take(items)
            {
                let is_selected = Some(i) == self.selection;

                let completion_item_style = if is_selected {
                    selected_color
                } else {
                    completion_color.patch(completion.style)
                };

                surface.set_stringn(
                    area.x + col * (1 + col_width),
                    area.y + row,
                    &completion.content,
                    col_width.saturating_sub(1) as usize,
                    completion_item_style,
                );

                row += 1;
                if row > area.height - 1 {
                    row = 0;
                    col += 1;
                }
            }
        }

        if let Some(doc) = (self.doc_fn)(&self.line) {
            let mut text = ui::Text::new(doc.to_string());

            let max_width = BASE_WIDTH * 3;
            let horizontal_padding = 2; // border + margin
            let vertical_padding = 1; // border only
            let text_width = max_width - horizontal_padding * 2;

            let viewport = area;

            let (_width, height) = ui::text::required_size(&text.contents, text_width);

            let area = viewport.intersection(Rect::new(
                completion_area.x,
                completion_area
                    .y
                    .saturating_sub(height + vertical_padding * 2),
                max_width,
                height + vertical_padding * 2,
            ));

            let background = theme.get("ui.help");
            surface.clear_with(area, background);

            let block = Block::bordered()
                // .title(self.title.as_str())
                .border_style(background);

            let inner = block.inner(area).inner(Margin::horizontal(1));

            block.render(area, surface);
            text.render(inner, surface, cx);
        }

        let line = area.height - 1;
        surface.clear_with(area.clip_top(line), background);
        // render buffer text
        surface.set_stringn(
            area.x,
            area.y + line,
            &self.prompt,
            area.width as usize,
            prompt_color,
        );

        let input = self.input_area(area);
        if input.width == 0 {
            return;
        }
        if self.line.is_empty() {
            // Show the most recently entered value as a suggestion.
            if let Some(suggestion) = self.first_history_completion(cx.editor) {
                surface.set_stringn(
                    input.x,
                    input.y,
                    &suggestion,
                    input.width as usize,
                    suggestion_color,
                );
            }
        } else {
            self.render_input(
                input,
                surface,
                &cx.editor.theme,
                self.input_window(input.width as usize),
            );
        }
    }
}

impl Component for Prompt {
    fn handle_event(&mut self, event: &Event, cx: &mut Context) -> EventResult {
        let event = match event {
            Event::Paste(data) => {
                self.insert_str(data, cx.editor);
                self.notify_update(cx);
                return EventResult::Consumed(None);
            }
            Event::Key(event) => *event,
            Event::Resize(..) => return EventResult::Consumed(None),
            // Prompt is a modal and should consume mouse events so clicks don't fall
            // through to the editor underneath
            Event::Mouse(_) => return EventResult::Consumed(None),
            _ => return EventResult::Ignored(None),
        };

        let close_fn = EventResult::Consumed(Some(Box::new(|compositor: &mut Compositor, _| {
            // remove the layer
            compositor.pop();
        })));

        match event {
            ctrl!('c') | key!(Esc) => {
                (self.callback_fn)(cx, &self.line, PromptEvent::Abort);
                return close_fn;
            }
            alt!('b') | ctrl!(Left) => self.move_cursor(Movement::BackwardWord(1)),
            alt!('f') | ctrl!(Right) => self.move_cursor(Movement::ForwardWord(1)),
            ctrl!('b') | key!(Left) => self.move_cursor(Movement::BackwardChar(1)),
            ctrl!('f') | key!(Right) => self.move_cursor(Movement::ForwardChar(1)),
            ctrl!('e') | key!(End) => self.move_end(),
            ctrl!('a') | key!(Home) => self.move_start(),
            ctrl!('w') | alt!(Backspace) | ctrl!(Backspace) => {
                self.delete_word_backwards(cx.editor);
                (self.callback_fn)(cx, &self.line, PromptEvent::Update);
            }
            alt!('d') | alt!(Delete) | ctrl!(Delete) => {
                self.delete_word_forwards(cx.editor);
                (self.callback_fn)(cx, &self.line, PromptEvent::Update);
            }
            ctrl!('k') => {
                self.kill_to_end_of_line(cx.editor);
                (self.callback_fn)(cx, &self.line, PromptEvent::Update);
            }
            ctrl!('u') => {
                self.kill_to_start_of_line(cx.editor);
                (self.callback_fn)(cx, &self.line, PromptEvent::Update);
            }
            ctrl!('h') | key!(Backspace) | shift!(Backspace) => {
                self.delete_char_backwards(cx.editor);
                (self.callback_fn)(cx, &self.line, PromptEvent::Update);
            }
            ctrl!('d') | key!(Delete) => {
                self.delete_char_forwards(cx.editor);
                (self.callback_fn)(cx, &self.line, PromptEvent::Update);
            }
            ctrl!('s') => {
                let (view, doc) = current!(cx.editor);
                let text = doc.text().slice(..);

                use helix_core::textobject;
                let range = textobject::textobject_word(
                    text,
                    doc.selection(view.id).primary(),
                    textobject::TextObject::Inside,
                    1,
                    false,
                );
                let line = text.slice(range.from()..range.to()).to_string();
                if !line.is_empty() {
                    self.insert_str(line.as_str(), cx.editor);
                    (self.callback_fn)(cx, &self.line, PromptEvent::Update);
                }
            }
            key!(Enter) => {
                if self.selection.is_some() && self.line.ends_with(std::path::MAIN_SEPARATOR) {
                    self.recalculate_completion(cx.editor);
                } else {
                    let last_item = self
                        .first_history_completion(cx.editor)
                        .map(|entry| entry.to_string())
                        .unwrap_or_else(|| String::from(""));

                    // handle executing with last command in history if nothing entered
                    let input = if self.line.is_empty() {
                        &last_item
                    } else {
                        if last_item != self.line {
                            // store in history
                            if let Some(register) = self.history_register {
                                if let Err(err) =
                                    cx.editor.registers.push(register, self.line.clone())
                                {
                                    cx.editor.set_error(err.to_string());
                                }
                            };
                        }

                        &self.line
                    };

                    (self.callback_fn)(cx, input, PromptEvent::Validate);

                    return close_fn;
                }
            }
            ctrl!('p') | key!(Up) => {
                if let Some(register) = self.history_register {
                    self.change_history(cx, register, CompletionDirection::Backward);
                }
            }
            ctrl!('n') | key!(Down) => {
                if let Some(register) = self.history_register {
                    self.change_history(cx, register, CompletionDirection::Forward);
                }
            }
            key!(Tab) => {
                self.change_completion_selection(CompletionDirection::Forward);
                // if single completion candidate is a directory list content in completion
                if self.completion.len() == 1 && self.line.ends_with(std::path::MAIN_SEPARATOR) {
                    self.recalculate_completion(cx.editor);
                }
                (self.callback_fn)(cx, &self.line, PromptEvent::Update)
            }
            shift!(Tab) => {
                self.change_completion_selection(CompletionDirection::Backward);
                (self.callback_fn)(cx, &self.line, PromptEvent::Update)
            }
            ctrl!('q') => self.exit_selection(),
            ctrl!('r') => {
                self.completion = cx
                    .editor
                    .registers
                    .iter_preview()
                    .map(|(ch, preview)| (0.., format!("{} {}", ch, &preview).into()))
                    .collect();
                self.next_char_handler = Some(Box::new(|prompt, c, context| {
                    prompt.insert_str(
                        &context
                            .editor
                            .registers
                            .first(c, context.editor)
                            .unwrap_or_default(),
                        context.editor,
                    );
                }));
                (self.callback_fn)(cx, &self.line, PromptEvent::Update);
                return EventResult::Consumed(None);
            }
            // any char event that's not mapped to any other combo
            KeyEvent {
                code: KeyCode::Char(c),
                modifiers: _,
            } => {
                self.insert_char(c, cx);
                self.notify_update(cx);
            }
            _ => (),
        };

        EventResult::Consumed(None)
    }

    fn render(&mut self, area: Rect, surface: &mut Surface, cx: &mut Context) {
        self.render_prompt(area, surface, cx)
    }

    fn cursor(&self, area: Rect, editor: &Editor) -> (Option<Position>, CursorKind) {
        // A picker can reserve part of its input row for the match count.
        let area = self
            .rendered_area
            .filter(|rendered| {
                rendered.x == area.x
                    && rendered.y == area.y
                    && rendered.height == area.height
                    && rendered.width <= area.width
            })
            .unwrap_or(area);
        let input = self.input_area(area);
        let position = (input.area() > 0).then(|| {
            let window = self.input_window(input.width as usize);
            Position::new(input.y as usize, input.x as usize + window.cursor_col)
        });

        (
            position,
            editor.config().cursor_shape.from_mode(Mode::Insert),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use arc_swap::access::Map;
    use helix_view::theme;

    use super::*;
    use crate::{config::Config, job::Jobs};

    fn editor() -> Editor {
        let config = Arc::new(ArcSwap::from_pointee(Config::default()));
        let handlers = crate::handlers::setup_for_test(config.clone());
        Editor::new(
            Rect::new(0, 0, 80, 24),
            Arc::new(theme::Loader::new(&[])),
            Arc::new(ArcSwap::from_pointee(
                helix_core::config::default_lang_loader(),
            )),
            Arc::new(Map::new(config, |config: &Config| &config.editor)),
            handlers,
            helix_loader::workspace_trust::WorkspaceTrust::fully_trusted(),
        )
    }

    fn jobs() -> Jobs {
        Jobs {
            wait_futures: Default::default(),
            callbacks: tokio::sync::mpsc::channel(1).1,
            status_messages: tokio::sync::mpsc::channel(1).1,
            poll_wait_futures_first: true,
        }
    }

    #[tokio::test]
    async fn paste_updates_live_prompt_once() {
        let completions = Rc::new(RefCell::new(Vec::new()));
        let updates = Rc::new(RefCell::new(Vec::new()));
        let mut prompt = Prompt::new(
            "/".into(),
            None,
            {
                let completions = completions.clone();
                move |_, input| {
                    completions.borrow_mut().push(input.to_owned());
                    Vec::new()
                }
            },
            {
                let updates = updates.clone();
                move |_, input, event| {
                    assert!(event == PromptEvent::Update);
                    updates.borrow_mut().push(input.to_owned());
                }
            },
        );
        let mut editor = editor();
        let mut jobs = jobs();
        let mut cx = Context {
            editor: &mut editor,
            jobs: &mut jobs,
            scroll: None,
        };
        assert!(matches!(
            prompt.handle_event(&Event::Paste("界+".into()), &mut cx),
            EventResult::Consumed(None)
        ));
        assert_eq!(prompt.line(), "界+");
        assert_eq!(completions.borrow().as_slice(), ["界+"]);
        assert_eq!(updates.borrow().as_slice(), ["界+"]);
    }

    #[tokio::test]
    async fn highlighted_prompt_scrolls_at_grapheme_boundaries() {
        let mut editor = editor();
        editor
            .set_theme(
                toml::from_str(
                    r##"
                    "ui.selection" = "#333333"
                    "ui.text" = "#dddddd"
                    "punctuation.bracket" = "#ff0000"
                    "ui.background" = { bg = "#111111" }
                    "##,
                )
                .unwrap(),
            )
            .unwrap();
        let mut prompt = Prompt::new("λ ".into(), None, |_, _| Vec::new(), |_, _, _| {})
            .with_language("regex", editor.syn_loader.clone())
            .with_line("(界e\u{301})".repeat(12), &editor);
        let mut jobs = jobs();
        let mut cx = Context {
            editor: &mut editor,
            jobs: &mut jobs,
            scroll: None,
        };
        let area = Rect::new(3, 2, 12, 1);
        let mut surface = Surface::empty(area);
        let x = area.x + 2;
        let y = area.y;
        let bracket_color = cx.editor.theme.get("punctuation.bracket").fg.unwrap();

        prompt.move_start();
        prompt.render(area, &mut surface, &mut cx);
        assert_eq!(
            prompt.cursor(area, cx.editor).0,
            Some(Position::new(y.into(), x.into()))
        );
        assert_eq!(surface[(x, y)].symbol.as_str(), "(");
        assert_eq!(surface[(x, y)].fg, bracket_color);
        assert_eq!(surface[(x + 1, y)].symbol.as_str(), "界");
        assert_eq!(surface[(x + 3, y)].symbol.as_str(), "e\u{301}");
        assert_eq!(surface[(x + 6, y)].symbol.as_str(), "…");

        prompt.move_end();
        prompt.render(area, &mut surface, &mut cx);
        // The picker may have a wider cursor area because it includes its match count.
        let cursor = prompt.cursor(area.with_width(16), cx.editor).0;
        assert_eq!(cursor, Some(Position::new(y.into(), usize::from(x) + 7)));
        assert_eq!(surface[(x, y)].symbol.as_str(), "…");
        assert_eq!(surface[(x + 3, y)].symbol.as_str(), "界");
        assert_eq!(surface[(x + 5, y)].symbol.as_str(), "e\u{301}");
        assert_eq!(surface[(x + 6, y)].symbol.as_str(), ")");
        assert_eq!(surface[(x + 6, y)].fg, bracket_color);
    }
}
