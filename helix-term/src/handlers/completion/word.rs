use std::{borrow::Cow, ops::Range, sync::Arc};

use helix_core::{
    self as core, chars::char_is_word, completion::CompletionProvider, movement, Rope, RopeSlice,
    Selection,
};
use helix_event::TaskHandle;
use helix_stdx::rope::RopeSliceExt as _;
use helix_view::{
    document::SavePoint, handlers::completion::ResponseContext, Document, Editor, ViewId,
};

use super::{
    request::TriggerKind, CompletionItem, CompletionItems, CompletionResponse, Trigger,
    WordCompletionItem, WordEditContext,
};

impl WordEditContext {
    pub fn new(rope: Rope, selection: &Selection) -> Self {
        let text = rope.slice(..);
        let primary_edit = word_edit(text, selection.primary().cursor(text));
        let mut edits: Vec<Range<usize>> = Vec::with_capacity(selection.len());
        for (index, range) in selection.iter().enumerate() {
            if index == selection.primary_index() {
                continue;
            }
            let edit = word_edit(text, range.cursor(text));
            // Cursors are in document order. Once the primary is accounted for,
            // only the last retained edit can overlap this cursor's prefix.
            if (edit.start <= primary_edit.end && primary_edit.start <= edit.end)
                || edits.last().is_some_and(|last| edit.start <= last.end)
            {
                continue;
            }
            edits.push(edit);
        }
        edits.push(primary_edit);
        edits.sort_unstable_by_key(|edit| edit.start);
        Self { rope, edits }
    }
}

fn word_edit(text: RopeSlice, cursor: usize) -> Range<usize> {
    if cursor == 0 || text.char(cursor - 1).is_whitespace() {
        return cursor..cursor;
    }
    let start = movement::move_prev_word_start(text, core::Range::point(cursor), 1).head;
    if text.get_char(start).is_some_and(char_is_word) {
        start..cursor
    } else {
        cursor..cursor
    }
}

pub(super) fn completion(
    editor: &Editor,
    trigger: Trigger,
    handle: TaskHandle,
    savepoint: Arc<SavePoint>,
) -> Option<impl FnOnce() -> CompletionResponse> {
    if !doc!(editor).word_completion_enabled() {
        return None;
    }
    let config = editor.config().word_completion;
    let doc_config = doc!(editor)
        .language_config()
        .and_then(|config| config.word_completion);
    let trigger_length = doc_config
        .and_then(|c| c.trigger_length)
        .unwrap_or(config.trigger_length)
        .get() as usize;

    let (view, doc) = current_ref!(editor);
    let rope = doc.text().clone();
    let word_index = editor.handlers.word_index().clone();
    let text = doc.text().slice(..);
    let selection = doc.selection(view.id).clone();
    let pos = selection.primary().cursor(text);

    let cursor = movement::move_prev_word_start(text, core::Range::point(pos), 1);
    if cursor.head == pos {
        return None;
    }
    if trigger.kind != TriggerKind::Manual
        && text
            .slice(cursor.head..)
            .graphemes()
            .take(trigger_length)
            .take_while(|g| g.chars().all(char_is_word))
            .count()
            != trigger_length
    {
        return None;
    }

    let typed_word_range = cursor.head..pos;
    if handle.is_canceled() {
        return None;
    }

    let future = move || {
        let text = rope.slice(..);
        let typed_word: Cow<_> = text.slice(typed_word_range).into();
        let typed_word = typed_word.into_owned();
        let context = Arc::new(WordEditContext::new(rope, &selection));
        let items = word_index
            .matches_cancelable(&typed_word, &handle)
            .into_iter()
            .filter(|word| word.as_str() != typed_word.as_str())
            .enumerate()
            .take_while(|(index, _)| index % 64 != 0 || !handle.is_canceled())
            .map(|(_, word)| {
                CompletionItem::Word(WordCompletionItem {
                    label: word,
                    context: context.clone(),
                })
            })
            .collect();

        CompletionResponse {
            items: CompletionItems::Other(items),
            provider: CompletionProvider::Word,
            context: ResponseContext {
                is_incomplete: false,
                priority: 0,
                savepoint,
            },
        }
    };

    Some(future)
}

pub(super) fn retain_valid_completions(
    trigger: Trigger,
    doc: &Document,
    view_id: ViewId,
    items: &mut Vec<CompletionItem>,
) {
    if trigger.kind == TriggerKind::Manual {
        return;
    }

    let text = doc.text().slice(..);
    let cursor = doc.selection(view_id).primary().cursor(text);
    if text
        .get_char(cursor.saturating_sub(1))
        .is_some_and(|ch| ch.is_whitespace())
    {
        items.retain(|item| item.provider() != CompletionProvider::Word);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_word_prefixes_keep_the_primary_edit() {
        let selection =
            Selection::new(vec![core::Range::point(2), core::Range::point(4)].into(), 0);
        let context = WordEditContext::new(Rope::from_str("prin\n"), &selection);
        assert_eq!(context.edits.len(), 1);
        assert_eq!(context.edits[0], 0..2);
    }

    #[test]
    fn word_edits_preserve_whitespace_and_punctuation_before_cursors() {
        let selection = Selection::new(
            vec![
                core::Range::point(2),
                core::Range::point(6),
                core::Range::point(10),
            ]
            .into(),
            0,
        );
        let context = WordEditContext::new(Rope::from_str("éx\nhi \nhi.\n"), &selection);
        assert_eq!(context.edits, [0..2, 6..6, 10..10]);
    }
}
