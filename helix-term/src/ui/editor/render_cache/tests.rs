use super::*;
use crate::{application::Application, args::Args, config, keymap::Keymaps};
use helix_core::{text_annotations::InlineAnnotation, Selection, Transaction};
use helix_view::{
    document::{DocumentInlayHints, DocumentInlayHintsId},
    editor::Action,
};

fn application() -> anyhow::Result<Application> {
    let mut config = config::Config::default();
    config.editor.lsp.enable = false;
    config.editor.word_completion.enable = false;
    config.editor.lsp.auto_document_highlight = true;
    config.editor.lsp.display_color_swatches = false;
    config.editor.lsp.display_color_values = true;
    Application::new(
        Args::default(),
        config,
        syntax::Loader::default(),
        helix_loader::workspace_trust::WorkspaceTrust::fully_trusted(),
    )
}

fn assert_matches_fresh(component: &EditorView, editor: &Editor) {
    let area = Rect::new(0, 0, 80, 24);
    let mut cached = Buffer::empty(area);
    let mut fresh = Buffer::empty(area);
    let reference = EditorView::new(Keymaps::default());
    cached.set_style(area, editor.theme.get("ui.background"));
    fresh.set_style(area, editor.theme.get("ui.background"));
    for (view, focused) in editor.tree.views() {
        let doc = editor.document(view.doc).unwrap();
        editor.cursor_cache.reset();
        component.render_view(editor, doc, view, area, &mut cached, focused);
        let cached_cursor = focused.then(|| editor.cursor_cache.get(view, doc));
        editor.cursor_cache.reset();
        reference.render_view(editor, doc, view, area, &mut fresh, focused);
        assert_eq!(
            cached_cursor,
            focused.then(|| editor.cursor_cache.get(view, doc))
        );
    }
    assert_eq!(cached, fresh);
}

#[tokio::test]
async fn cached_cells_follow_edits_selection_scroll_annotations_and_theme() -> anyhow::Result<()> {
    let mut app = application()?;
    let editor = &mut app.editor;
    editor.resize(Rect::new(0, 0, 80, 23));
    editor.theme = toml::from_str(
        r##"
        "ui.background" = { bg = "#202020" }
        "ui.text" = { fg = "#eeeeee" }
        "ui.selection" = { bg = "#303030" }
        "ui.cursor" = { bg = "#ffffff" }
        "ui.highlight" = { fg = "#00ff00" }
        "markup.link.url" = { fg = "#ff0000" }
    "##,
    )?;
    let view = editor.tree.focus;
    let doc_id = editor.tree.get(view).doc;
    let doc = editor.document_mut(doc_id).unwrap();
    let transaction = Transaction::change(
        doc.text(),
        [(
            0,
            doc.text().len_chars(),
            Some("alpha beta\n    gamma delta\nlast\n".into()),
        )]
        .into_iter(),
    );
    doc.apply(&transaction, view);
    let component = EditorView::new(Keymaps::default());
    assert_matches_fresh(&component, editor);
    assert_matches_fresh(&component, editor);
    assert_eq!(component.render_cache.borrow().entries.len(), 1);

    editor
        .document_mut(doc_id)
        .unwrap()
        .set_selection(view, Selection::point(7));
    assert_matches_fresh(&component, editor);
    editor.document_mut(doc_id).unwrap().set_view_offset(
        view,
        ViewPosition {
            anchor: 11,
            horizontal_offset: 1,
            vertical_offset: 0,
        },
    );
    assert_matches_fresh(&component, editor);
    let doc = editor.document_mut(doc_id).unwrap();
    let mut hints = DocumentInlayHints::empty_with_id(DocumentInlayHintsId {
        first_line: 0,
        last_line: 4,
        version: doc.version(),
        server_id: Default::default(),
        length_limit: None,
    });
    hints
        .type_inlay_hints
        .push(InlineAnnotation::new(20, ": hint"));
    doc.set_inlay_hints(view, hints);
    assert_matches_fresh(&component, editor);
    let doc = editor.document_mut(doc_id).unwrap();
    let transaction =
        Transaction::change(doc.text(), [(15, 20, Some("changed".into()))].into_iter());
    doc.apply(&transaction, view);
    assert_matches_fresh(&component, editor);
    editor
        .document_mut(doc_id)
        .unwrap()
        .set_document_highlights(view, std::iter::once(15..22).collect());
    assert_matches_fresh(&component, editor);
    editor
        .document_mut(doc_id)
        .unwrap()
        .clear_document_highlights(view);
    assert_matches_fresh(&component, editor);
    for color in [
        helix_view::Theme::rgb_background_highlight(255, 0, 0),
        helix_view::Theme::rgb_background_highlight(0, 0, 255),
    ] {
        editor.document_mut(doc_id).unwrap().color_swatches =
            Some(helix_view::document::DocumentColorSwatches {
                color_ranges: Arc::new(vec![(color, 15..22)]),
                ..Default::default()
            });
        assert_matches_fresh(&component, editor);
    }
    let doc = editor.document_mut(doc_id).unwrap();
    let mut config = (*doc.config.load()).clone();
    config.whitespace = toml::from_str("render = 'all'")?;
    doc.config = Arc::new(arc_swap::ArcSwap::from_pointee(config));
    assert_matches_fresh(&component, editor);
    editor.theme = toml::from_str(
        "\"ui.selection\" = { bg = \"#0000ff\" }\n\"ui.text\" = { fg = \"#00ff00\" }",
    )?;
    assert_matches_fresh(&component, editor);
    // A fresh target buffer models a removed popup: cached cells must fill it.
    assert_matches_fresh(&component, editor);
    Ok(())
}

#[tokio::test]
async fn split_views_reuse_content_and_refresh_statuslines_independently() -> anyhow::Result<()> {
    let mut app = application()?;
    let editor = &mut app.editor;
    editor.resize(Rect::new(0, 0, 80, 23));
    let first = editor.tree.focus;
    editor.new_file(Action::VerticalSplit);
    let component = EditorView::new(Keymaps::default());
    assert_matches_fresh(&component, editor);
    assert_matches_fresh(&component, editor);
    assert_eq!(component.render_cache.borrow().entries.len(), 2);
    editor.tree.focus = first;
    assert_matches_fresh(&component, editor);
    editor.close(first);
    component
        .render_cache
        .borrow_mut()
        .retain(|id| editor.tree.try_get(id).is_some());
    assert_matches_fresh(&component, editor);
    assert_eq!(component.render_cache.borrow().entries.len(), 1);
    Ok(())
}
