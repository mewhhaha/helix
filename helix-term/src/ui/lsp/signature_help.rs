use std::{
    cell::{Cell, OnceCell, RefCell},
    sync::Arc,
};

use arc_swap::ArcSwap;
use helix_core::syntax::{self, OverlayHighlights};
use helix_view::graphics::{Margin, Rect, Style};
use helix_view::input::Event;
use helix_view::Theme;
use tui::buffer::Buffer;
use tui::layout::Alignment;
use tui::text::Text;
use tui::widgets::{BorderType, Paragraph, Widget, Wrap};

use crate::compositor::{Component, Compositor, Context, EventResult};

use crate::alt;
use crate::ui::Markdown;

use crate::ui::Popup;

pub struct Signature {
    pub signature: String,
    pub signature_doc: Option<String>,
    /// Part of signature text
    pub active_param_range: Option<(usize, usize)>,
}

pub struct SignatureHelp {
    language: String,
    config_loader: Arc<ArcSwap<syntax::Loader>>,
    active_signature: usize,
    lsp_signature: Option<usize>,
    signatures: Vec<Signature>,
    prepared: Vec<OnceCell<PreparedSignature>>,
}

struct PreparedSignature {
    layout: Arc<Text<'static>>,
    document: Option<Markdown>,
    // Sizing can measure the maximum width and then the chosen narrower width.
    measured: Cell<[Option<(u16, SignatureLayout)>; 2]>,
    styled: RefCell<Option<StyledSignature>>,
}

struct StyledSignature {
    theme: usize,
    loader: Arc<syntax::Loader>,
    scopes: Arc<Vec<String>>,
    active_param: Option<(usize, usize)>,
    text: Arc<Text<'static>>,
}

#[derive(Clone, Copy)]
struct SignatureLayout {
    signature: (u16, u16),
    document: (u16, u16),
}

impl SignatureLayout {
    fn width(&self) -> u16 {
        self.signature.0.max(self.document.0)
    }

    fn document_start(&self) -> u16 {
        self.signature
            .1
            .saturating_add(u16::from(self.document.1 != 0))
    }

    fn height(&self) -> u16 {
        self.document_start().saturating_add(self.document.1)
    }
}

/// Intersect a section of the combined stream with the scrolled viewport.
fn section_viewport(area: Rect, scroll: u16, start: u16, rows: u16) -> Option<(Rect, u16)> {
    let skipped = scroll.saturating_sub(start);
    let area = area.clip_top(start.saturating_sub(scroll));
    let height = area.height.min(rows.saturating_sub(skipped));
    (height != 0).then(|| (area.with_height(height), skipped))
}

impl PreparedSignature {
    fn section_layout(&self, width: u16) -> SignatureLayout {
        let cached = self.measured.get();
        if let Some((_, layout)) = cached
            .into_iter()
            .flatten()
            .find(|&(cached, _)| cached == width)
        {
            return layout;
        }
        let signature = Paragraph::new(&self.layout)
            .wrap(Wrap { trim: false })
            .required_size(width);
        let document = self.document.as_ref().map_or((0, 0), |document| {
            let text = document.parse(None);
            Paragraph::new(&text)
                .wrap(Wrap { trim: false })
                .required_size(width)
        });
        let layout = SignatureLayout {
            signature,
            document,
        };
        self.measured.set([Some((width, layout)), cached[0]]);
        layout
    }
}

impl SignatureHelp {
    pub const ID: &'static str = "signature-help";

    pub fn new(
        language: String,
        config_loader: Arc<ArcSwap<syntax::Loader>>,
        active_signature: usize,
        lsp_signature: Option<usize>,
        signatures: Vec<Signature>,
    ) -> Self {
        Self {
            language,
            config_loader,
            active_signature,
            lsp_signature,
            prepared: (0..signatures.len()).map(|_| OnceCell::new()).collect(),
            signatures,
        }
    }

    pub fn active_signature(&self) -> usize {
        self.active_signature
    }

    pub fn lsp_signature(&self) -> Option<usize> {
        self.lsp_signature
    }

    pub fn visible_popup(compositor: &mut Compositor) -> Option<&mut Popup<Self>> {
        compositor.find_id::<Popup<Self>>(Self::ID)
    }

    fn signature_index(&self) -> String {
        format!("({}/{})", self.active_signature + 1, self.signatures.len())
    }

    fn current_signature(&self) -> (&Signature, &PreparedSignature) {
        let index = if self.active_signature < self.signatures.len() {
            self.active_signature
        } else {
            0
        };
        let signature = &self.signatures[index];
        let prepared = self.prepared[index].get_or_init(|| PreparedSignature {
            layout: Arc::new(crate::ui::markdown::highlighted_code_block(
                &signature.signature,
                &self.language,
                None,
                &self.config_loader.load(),
                None,
            )),
            document: signature
                .signature_doc
                .as_ref()
                .map(|doc| Markdown::new(doc.clone(), self.config_loader.clone())),
            measured: Cell::new([None; 2]),
            styled: RefCell::new(None),
        });
        (signature, prepared)
    }

    fn rendered_signature(&self, theme: &Theme) -> Arc<Text<'static>> {
        let (signature, prepared) = self.current_signature();
        let loader = self.config_loader.load_full();
        let scopes = Arc::clone(&loader.scopes());
        if let Some(cached) = prepared.styled.borrow().as_ref() {
            if cached.theme == theme.cache_key()
                && cached.active_param == signature.active_param_range
                && Arc::ptr_eq(&cached.loader, &loader)
                && Arc::ptr_eq(&cached.scopes, &scopes)
            {
                return cached.text.clone();
            }
        }
        let active_param = signature.active_param_range.and_then(|(start, end)| {
            let highlight = theme.find_highlight_exact("ui.selection")?;
            Some(OverlayHighlights::single(highlight, start..end))
        });
        let text = Arc::new(crate::ui::markdown::highlighted_code_block(
            &signature.signature,
            &self.language,
            Some(theme),
            &loader,
            active_param,
        ));
        *prepared.styled.borrow_mut() = Some(StyledSignature {
            theme: theme.cache_key(),
            loader,
            scopes,
            active_param: signature.active_param_range,
            text: text.clone(),
        });
        text
    }

    fn render_content(&self, area: Rect, surface: &mut Buffer, theme: &Theme, scroll: usize) {
        let area = area.inner(Margin::all(1)).intersection(surface.area);
        if area.area() == 0 {
            return;
        }
        let scroll = u16::try_from(scroll).unwrap_or(u16::MAX);
        let (_, prepared) = self.current_signature();
        let layout = prepared.section_layout(area.width);

        if let Some((signature_area, skipped)) =
            section_viewport(area, scroll, 0, layout.signature.1)
        {
            if self.signatures.len() > 1 && skipped == 0 {
                let index = Text::from(self.signature_index());
                Paragraph::new(&index)
                    .alignment(Alignment::Right)
                    .render(signature_area.with_height(1).clip_right(1), surface);
            }
            let signature = self.rendered_signature(theme);
            Paragraph::new(&signature)
                .wrap(Wrap { trim: false })
                .scroll((skipped, 0))
                .render(signature_area, surface);
        }

        let Some(document) = prepared
            .document
            .as_ref()
            .filter(|_| layout.document.1 != 0)
        else {
            return;
        };
        if let Some((separator, _)) = section_viewport(area, scroll, layout.signature.1, 1) {
            let horizontal = BorderType::line_symbols(BorderType::Plain).horizontal;
            for x in separator.left()..separator.right() {
                surface[(x, separator.top())]
                    .set_symbol(horizontal)
                    .set_style(Style::default());
            }
        }
        if let Some((doc_area, skipped)) =
            section_viewport(area, scroll, layout.document_start(), layout.document.1)
        {
            let text = document.parse(Some(theme));
            Paragraph::new(&text)
                .wrap(Wrap { trim: false })
                .scroll((skipped, 0))
                .render(doc_area, surface);
        }
    }
}

impl Component for SignatureHelp {
    fn handle_event(&mut self, event: &Event, _cx: &mut Context) -> EventResult {
        let Event::Key(event) = event else {
            return EventResult::Ignored(None);
        };

        if self.signatures.len() <= 1 {
            return EventResult::Ignored(None);
        }

        match event {
            alt!('p') => {
                self.active_signature = self
                    .active_signature
                    .checked_sub(1)
                    .unwrap_or(self.signatures.len() - 1);
                EventResult::Consumed(None)
            }
            alt!('n') => {
                self.active_signature = (self.active_signature + 1) % self.signatures.len();
                EventResult::Consumed(None)
            }
            _ => EventResult::Ignored(None),
        }
    }

    fn render(&mut self, area: Rect, surface: &mut Buffer, cx: &mut Context) {
        self.render_content(
            area,
            surface,
            &cx.editor.theme,
            cx.scroll.unwrap_or_default(),
        );
    }

    fn required_size(&mut self, viewport: (u16, u16)) -> Option<(u16, u16)> {
        const PADDING: u16 = 2;
        let (_, prepared) = self.current_signature();
        let max_text_width = viewport.0.saturating_sub(PADDING).min(120);
        if max_text_width == 0 {
            return Some((viewport.0, PADDING));
        }
        let layout = prepared.section_layout(max_text_width);
        let sig_index_width = if self.signatures.len() > 1 {
            self.signature_index().len() + 1
        } else {
            0
        };

        let width = layout
            .width()
            .saturating_add(sig_index_width as u16)
            .clamp(1, max_text_width);
        let height = if width == max_text_width {
            layout.height()
        } else {
            prepared.section_layout(width).height()
        };
        Some((
            width.saturating_add(PADDING),
            height.saturating_add(PADDING),
        ))
    }
}

#[cfg(test)]
mod prepared_signature_tests {
    use super::*;

    fn help() -> SignatureHelp {
        SignatureHelp::new(
            "unknown".into(),
            Arc::new(ArcSwap::from_pointee(syntax::Loader::default())),
            0,
            None,
            vec![
                Signature {
                    signature: "f(界,\te\u{301})".into(),
                    signature_doc: Some("**First** documentation.".into()),
                    active_param_range: Some((2, 5)),
                },
                Signature {
                    signature: "f(second)".into(),
                    signature_doc: None,
                    active_param_range: None,
                },
            ],
        )
    }

    fn theme(color: &str) -> Theme {
        toml::from_str(&format!(
            "\"ui.selection\" = {{ bg = \"#123456\" }}\n\"markup.raw.inline\" = {{ fg = \"{color}\" }}"
        ))
        .unwrap()
    }

    #[test]
    fn one_line_documentation_fits_with_or_without_a_popup_border() {
        use tui::widgets::Block;

        let theme = theme("#ff0000");
        let mut help = help();
        help.signatures.truncate(1);
        help.signatures[0].signature = "f()".into();
        help.signatures[0].active_param_range = None;
        help.signatures[0].signature_doc = Some("Documentation".into());
        let (width, height) = help.required_size((60, 30)).unwrap();
        assert_eq!(height, 5);
        for border in [0, 1] {
            let outer = Rect::new(0, 0, width + 2 * border, height + 2 * border);
            let mut surface = Buffer::empty(outer);
            if border == 1 {
                Block::bordered().render(outer, &mut surface);
            }
            help.render_content(outer.inner(Margin::all(border)), &mut surface, &theme, 0);
            let x = border + 1;
            assert_eq!(surface[(x, border + 1)].symbol.as_str(), "f");
            assert_eq!(surface[(x, border + 2)].symbol.as_str(), "─");
            assert_eq!(surface[(x, border + 3)].symbol.as_str(), "D");
            if border == 1 {
                assert_eq!(surface[(x, outer.bottom() - 1)].symbol.as_str(), "─");
            }
        }
    }

    #[test]
    fn signature_separator_and_documentation_scroll_as_one_stream() {
        let theme = theme("#ff0000");
        let mut help = help();
        help.signatures.truncate(1);
        help.signatures[0].signature = "first\nsecond".into();
        help.signatures[0].signature_doc = Some("Documentation".into());
        help.signatures[0].active_param_range = None;
        assert_eq!(help.required_size((60, 30)).unwrap().1, 6);

        let area = Rect::new(0, 0, 18, 4);
        for (scroll, expected) in [
            (0, ["f", "s"]),
            (1, ["s", "─"]),
            (2, ["─", "D"]),
            (3, ["D", " "]),
        ] {
            let mut surface = Buffer::empty(area);
            help.render_content(area, &mut surface, &theme, scroll);
            assert_eq!(surface[(1, 1)].symbol.as_str(), expected[0]);
            assert_eq!(surface[(1, 2)].symbol.as_str(), expected[1]);
        }
    }

    #[test]
    fn grammarless_signature_styles_the_active_parameter() {
        use helix_view::graphics::Color;

        let help = help();
        let signature = help.rendered_signature(&theme("#ff0000"));
        let spans = &signature.lines[0].0;
        let active = spans.iter().find(|span| span.content == "界").unwrap();
        assert_eq!(active.style.bg, Some(Color::Rgb(0x12, 0x34, 0x56)));
        assert!(spans
            .iter()
            .filter(|span| span.content != "界")
            .all(|span| span.style.bg.is_none()));
    }

    #[test]
    fn code_block_overlay_never_slices_inside_utf8() {
        let theme = theme("#ff0000");
        let loader = syntax::Loader::default();
        let highlight = theme.find_highlight_exact("ui.selection").unwrap();
        let rendered = crate::ui::markdown::highlighted_code_block(
            "界x",
            "unknown",
            Some(&theme),
            &loader,
            Some(OverlayHighlights::single(highlight, 1..4)),
        );
        assert_eq!(String::from(&rendered), "界x");
        let spans = &rendered.lines[0].0;
        assert_eq!(spans[0].content, "界");
        assert!(spans[0].style.bg.is_none());
        assert_eq!(spans[1].content, "x");
        assert_eq!(spans[1].style.bg, theme.get("ui.selection").bg);
    }

    #[test]
    fn signature_and_document_caches_survive_switching_and_invalidate_styles() {
        let mut help = help();
        let first_theme = theme("#ff0000");
        let first = help.rendered_signature(&first_theme);
        let first_doc = help
            .current_signature()
            .1
            .document
            .as_ref()
            .unwrap()
            .parse(Some(&first_theme));
        assert!(Arc::ptr_eq(
            &first,
            &help.rendered_signature(&first_theme.clone())
        ));
        help.active_signature = 1;
        let second = help.rendered_signature(&first_theme);
        assert!(!Arc::ptr_eq(&first, &second));
        help.active_signature = 0;
        assert!(Arc::ptr_eq(&first, &help.rendered_signature(&first_theme)));
        assert!(Arc::ptr_eq(
            &first_doc,
            &help
                .current_signature()
                .1
                .document
                .as_ref()
                .unwrap()
                .parse(Some(&first_theme))
        ));

        help.signatures[0].active_param_range = Some((6, 9));
        let changed_param = help.rendered_signature(&first_theme);
        assert!(!Arc::ptr_eq(&first, &changed_param));
        let second_theme = theme("#00ff00");
        let changed_theme = help.rendered_signature(&second_theme);
        assert!(!Arc::ptr_eq(&changed_param, &changed_theme));
        assert_ne!(
            first.lines[0].0[0].style.fg,
            changed_theme.lines[0].0[0].style.fg
        );
        help.config_loader
            .load()
            .set_scopes(vec!["ui.selection".into()]);
        let changed_scopes = help.rendered_signature(&second_theme);
        assert!(!Arc::ptr_eq(&changed_theme, &changed_scopes));
        help.config_loader
            .store(Arc::new(syntax::Loader::default()));
        assert!(!Arc::ptr_eq(
            &changed_scopes,
            &help.rendered_signature(&second_theme)
        ));
    }

    #[test]
    fn cached_sizing_preserves_unicode_tabs_and_signature_fallback() {
        let mut help = help();
        let theme = theme("#ff0000");
        let first = help.rendered_signature(&theme);
        let layout = &help.current_signature().1.layout;
        assert_eq!(String::from(layout.as_ref()), "f(界,    e\u{301})");
        for width in [5, 20, 5] {
            let expected = Paragraph::new(&first)
                .wrap(Wrap { trim: false })
                .required_size(width);
            let prepared = help.current_signature().1;
            assert_eq!(prepared.section_layout(width).signature, expected);
            assert!(prepared
                .measured
                .get()
                .into_iter()
                .flatten()
                .any(|(cached_width, layout)| {
                    cached_width == width && layout.signature == expected
                }));
        }
        let size = help.required_size((80, 24));
        assert_eq!(size, help.required_size((80, 24)));
        help.active_signature = 100;
        assert!(std::ptr::eq(
            help.current_signature().0,
            &help.signatures[0]
        ));
        assert!(Arc::ptr_eq(&first, &help.rendered_signature(&theme)));
    }
}
