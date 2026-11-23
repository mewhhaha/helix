use std::sync::Arc;

use arc_swap::ArcSwap;
use helix_core::{syntax, Rope, Transaction};

use super::*;
use crate::{editor::Config, ViewId};

fn document(path: &Path, text: &str) -> Document {
    let mut doc = Document::from(
        Rope::from_str(text),
        None,
        Arc::new(ArcSwap::from_pointee(Config::default())),
        Arc::new(ArcSwap::from_pointee(syntax::Loader::default())),
    );
    doc.set_path(Some(path));
    doc.load_review_comments().unwrap();
    doc
}

#[test]
fn sidecar_round_trip_preserves_unicode_ranges_and_never_writes_source() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("example.rs");
    let original = "keep\nlet café = 🦀;\n";
    std::fs::write(&source, original).unwrap();
    let mut doc = document(&source, original);
    let id = doc
        .add_review_comment(CommentAnchor::new(
            CommentSide::Current,
            None,
            doc.text().slice(..),
            9..13,
        ))
        .unwrap();
    doc.set_review_comment_text(id, "Why café?\nA second line.".into());
    doc.save_review_comments().unwrap();
    assert_eq!(std::fs::read_to_string(&source).unwrap(), original);
    let reopened = document(&source, original);
    assert_eq!(reopened.review_comments()[0].anchor.range, 9..13);
    assert_eq!(
        reopened.review_comments()[0].text,
        "Why café?\nA second line."
    );
    let shifted = Rope::from_str(&format!("new\n{original}"));
    assert_eq!(
        reopened.review_comments()[0]
            .anchor
            .locate(shifted.slice(..)),
        Some(13..17)
    );
    doc.remove_review_comment(id).unwrap();
    assert!(!sidecar_path(&source).exists());
}

#[test]
fn large_selections_keep_the_full_range_with_a_small_anchor_excerpt() {
    let text = Rope::from_str(&format!(
        "begin\n{}end\n",
        "long selected row\n".repeat(10_000)
    ));
    let anchor = CommentAnchor::new(
        CommentSide::Current,
        None,
        text.slice(..),
        0..text.len_chars(),
    );
    assert_eq!(anchor.locate(text.slice(..)), Some(0..text.len_chars()));
    assert!(anchor.quote.len() < 4096);
    let shifted = Rope::from_str(&format!("prologue\n{text}"));
    assert_eq!(
        anchor.locate(shifted.slice(..)),
        Some(9..9 + text.len_chars())
    );
}

#[test]
fn external_comment_updates_and_invalid_sidecars_are_not_overwritten() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source");
    let mut doc = document(&source, "old\n");
    let id = doc
        .add_review_comment(CommentAnchor::new(
            CommentSide::Current,
            None,
            doc.text().slice(..),
            0..3,
        ))
        .unwrap();
    doc.set_review_comment_text(id, "local".into());
    let path = sidecar_path(&source);
    let external = br#"{"version":1,"comments":[]}"#;
    std::fs::write(&path, external).unwrap();
    assert!(doc.save_review_comments().is_err());
    assert!(doc.remove_review_comment(id).is_err());
    assert_eq!(doc.review_comment(id).unwrap().text, "local");
    assert_eq!(std::fs::read(&path).unwrap(), external);
    std::fs::write(&path, b"invalid JSON").unwrap();
    let mut reopened = Document::from(
        Rope::from_str("old\n"),
        None,
        Arc::new(ArcSwap::from_pointee(Config::default())),
        Arc::new(ArcSwap::from_pointee(syntax::Loader::default())),
    );
    reopened.set_path(Some(&source));
    assert!(reopened.load_review_comments().is_err());
    assert!(reopened.save_review_comments().is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"invalid JSON");
}

#[tokio::test]
async fn source_edits_map_comment_ranges_without_changing_comment_text() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source");
    let mut doc = document(&source, "keep\nold\n");
    let id = doc
        .add_review_comment(CommentAnchor::new(
            CommentSide::Current,
            None,
            doc.text().slice(..),
            5..8,
        ))
        .unwrap();
    doc.set_review_comment_text(id, "note".into());
    doc.save_review_comments().unwrap();
    let previous = doc.text().clone();
    let sidecar = sidecar_path(&source);
    let saved = std::fs::read(&sidecar).unwrap();
    let view = ViewId::default();
    doc.ensure_view_init(view);
    let change = Transaction::change(doc.text(), [(0, 0, Some("new\n".into()))].into_iter());
    assert!(doc.apply(&change, view));
    assert_eq!(doc.review_comment(id).unwrap().anchor.range, 9..12);
    assert_eq!(doc.review_comment(id).unwrap().anchor.quote, "old");
    assert_eq!(doc.review_comment(id).unwrap().text, "note");
    doc.save_review_comments_after_source_write(&previous, &source)
        .unwrap();
    assert_eq!(std::fs::read(&sidecar).unwrap(), saved);
    let current = doc.text().clone();
    doc.set_view_diff_mode(view, true);
    doc.save_review_comments_after_source_write(&current, &source)
        .unwrap();
    assert_eq!(std::fs::read(&sidecar).unwrap(), saved);
    doc.set_view_diff_mode(view, false);
    doc.save_review_comments_after_source_write(&current, &source)
        .unwrap();
    let reopened = document(&source, "new\nkeep\nold\n");
    assert_eq!(reopened.review_comment(id).unwrap().anchor.range, 9..12);
    let thread = reopened.review_comment_thread(id).unwrap();
    assert_eq!(thread.original_anchor.range, 5..8);
    assert_ne!(
        thread.snapshot.content_hash,
        content_hash(reopened.text().slice(..))
    );
}

#[test]
fn concurrent_agent_transactions_preserve_all_messages_and_ids() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source.rs");
    std::fs::write(&source, "source\n").unwrap();
    let review = ReviewSession::new(
        "main".into(),
        Some("feature".into()),
        None,
        ReviewSnapshot::default(),
    );
    let review_id = review.id.clone();
    ReviewStore::transaction(&source, |store| {
        store.select(review);
        Ok(())
    })
    .unwrap();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
    std::thread::scope(|scope| {
        for agent in 0..8 {
            let barrier = barrier.clone();
            let source = &source;
            let review_id = &review_id;
            scope.spawn(move || {
                barrier.wait();
                ReviewStore::transaction(source, |store| {
                    store.add(
                        review_id,
                        CommentAnchor::new(
                            CommentSide::Current,
                            None,
                            Rope::from_str("source\n").slice(..),
                            0..6,
                        ),
                        format!("agent-{agent}"),
                        "finding".into(),
                    )?;
                    Ok(())
                })
                .unwrap();
            });
        }
    });
    let mut store = ReviewStore::default();
    store.load(&source).unwrap();
    assert_eq!(store.data().threads.len(), 8);
    let ids: std::collections::HashSet<_> = store
        .data()
        .threads
        .iter()
        .map(|thread| thread.id)
        .collect();
    assert_eq!(ids.len(), 8);
    assert_eq!(std::fs::read_to_string(&source).unwrap(), "source\n");
}

#[test]
fn migration_keeps_unknown_origins_and_cancel_restores_the_saved_session() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source");
    std::fs::write(&source, "source\n").unwrap();
    let old = serde_json::json!({ "version": 1, "comments": [{ "id": 9, "anchor": { "side": "current", "range": { "start": 0, "end": 6 }, "quote": "source", "prefix": "", "suffix": "\n" }, "text": "existing" }] });
    std::fs::write(sidecar_path(&source), serde_json::to_vec(&old).unwrap()).unwrap();
    let mut doc = document(&source, "source\n");
    let thread = doc.review_comment_thread(9).unwrap();
    assert_eq!(thread.messages[0].author, "unknown");
    assert_eq!(thread.snapshot.head_commit, None);
    let original = thread.original_anchor.clone();
    doc.set_review_comment_text(9, "edited".into());
    doc.save_review_comments().unwrap();
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(sidecar_path(&source)).unwrap()).unwrap();
    assert_eq!(saved["version"], 2);
    assert_eq!(
        doc.review_comment_thread(9).unwrap().original_anchor,
        original
    );
    doc.set_review_comment_text(9, "draft".into());
    doc.cancel_review_comment_edit(9, Some("edited".into()), false);
    assert_eq!(doc.review_comment(9).unwrap().text, "edited");
    assert!(!doc.review_comments_dirty());

    let source = directory.path().join("empty");
    std::fs::write(&source, "source\n").unwrap();
    let review = ReviewSession::new("HEAD".into(), None, None, ReviewSnapshot::default());
    let review_id = review.id.clone();
    ReviewStore::transaction(&source, |store| {
        store.select(review);
        Ok(())
    })
    .unwrap();
    let mut doc = document(&source, "source\n");
    let id = doc
        .add_review_comment(CommentAnchor::new(
            CommentSide::Current,
            None,
            doc.text().slice(..),
            0..6,
        ))
        .unwrap();
    doc.cancel_review_comment_edit(id, None, false);
    assert_eq!(doc.review_session().unwrap().id, review_id);
    assert!(doc.review_comments().is_empty());
}

#[test]
fn changed_or_ambiguous_code_does_not_acquire_an_unrelated_comment() {
    let text = Rope::from_str("prefix\nselected\nsuffix\n");
    let anchor = CommentAnchor::new(CommentSide::Current, None, text.slice(..), 7..15);
    assert_eq!(
        anchor.locate(Rope::from_str("new\nprefix\nselected\nsuffix\n").slice(..)),
        Some(11..19)
    );
    assert!(anchor
        .locate(Rope::from_str("prefix\nmodified\nsuffix\n").slice(..))
        .is_none());
    let duplicated = Rope::from_str("prefix\nselected\nsuffix\nprefix\nselected\nsuffix\n");
    assert!(anchor.locate(duplicated.slice(..)).is_none());

    let original = Rope::from_str("first()\nreturn None\nfinish()\n");
    let anchor = CommentAnchor::new(CommentSide::Current, None, original.slice(..), 8..19);
    let different_function = Rope::from_str("other()\nreturn None\notherend()\n");
    assert!(anchor.locate(different_function.slice(..)).is_none());
}

#[test]
fn explicit_reviews_survive_last_removal_and_keep_monotonic_ids() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let review = |name: &str| {
        ReviewSession::new(
            name.into(),
            Some("main".into()),
            None,
            ReviewSnapshot::default(),
        )
    };
    let text = Rope::from("note");
    let anchor = CommentAnchor::new(CommentSide::Current, None, text.slice(..), 0..4);
    let (a, b, first) = ReviewStore::transaction(&path, |store| {
        let a = store.select(review("A"));
        let b = store.select(review("B"));
        let id = store.add(&a, anchor.clone(), "reviewer".into(), "first".into())?;
        store.remove(id)?;
        Ok((a, b, id))
    })
    .unwrap();
    ReviewStore::transaction(&path, |store| {
        assert_eq!(store.active().unwrap().id, b);
        assert!(store.session(&a).is_some());
        assert!(store.add(&b, anchor, "reviewer".into(), "second".into())? > first);
        Ok(())
    })
    .unwrap();
}

#[test]
fn migrated_thread_uses_the_same_branch_identity_on_repeated_start() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    std::fs::write(sidecar_path(&path), br#"{"version":1,"comments":[{"id":1,"anchor":{"side":"current","range":{"start":0,"end":1},"quote":"x","prefix":"","suffix":""},"text":"legacy"}]}"#).unwrap();
    let session = ReviewSession::new(
        "HEAD".into(),
        Some("main".into()),
        None,
        ReviewSnapshot {
            head_commit: Some("a".repeat(40)),
            ..Default::default()
        },
    );
    let legacy_id =
        ReviewStore::transaction(&path, |store| Ok(store.active().unwrap().id.clone())).unwrap();
    for _ in 0..2 {
        ReviewStore::transaction(&path, |store| {
            let id = store.select(session.clone());
            assert_eq!(store.thread(1).unwrap().review_id, id);
            assert_eq!(id, session.id);
            assert_eq!(store.session(&legacy_id).unwrap().id, id);
            assert_eq!(store.data().reviews.len(), 1);
            Ok(())
        })
        .unwrap();
    }
    ReviewStore::transaction(&path, |store| {
        let other = ReviewSession::new(
            "HEAD".into(),
            Some("other".into()),
            None,
            session.snapshot.clone(),
        );
        store.select(other);
        store.activate(&legacy_id)?;
        assert_eq!(store.active().unwrap().id, session.id);
        let anchor = store.thread(1).unwrap().anchor.clone();
        let message = store.add(&legacy_id, anchor, "agent".into(), "checked".into())?;
        assert_eq!(store.thread(message).unwrap().review_id, session.id);
        Ok(())
    })
    .unwrap();
}

#[tokio::test]
async fn mapped_anchor_survives_concurrent_agent_reply_and_duplicate_source_text() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let original = "head\nselected\ntail\n";
    let mut doc = document(&path, original);
    let id = doc
        .add_review_comment(CommentAnchor::new(
            CommentSide::Current,
            None,
            doc.text().slice(..),
            5..13,
        ))
        .unwrap();
    doc.save_review_comments().unwrap();
    let view = ViewId::default();
    doc.ensure_view_init(view);
    let edit = Transaction::change(doc.text(), [(0, 0, Some(original.into()))].into_iter());
    assert!(doc.apply(&edit, view));
    assert!(!doc.review_comments_dirty());
    let mapped = 5 + original.len()..13 + original.len();
    assert_eq!(doc.current_review_range(id), Some(mapped.clone()));
    ReviewStore::transaction(&path, |store| {
        store.reply(id, "agent".into(), "reply".into())?;
        Ok(())
    })
    .unwrap();
    doc.set_review_comment_text(id, "discarded edit".into());
    doc.cancel_review_comment_edit(id, Some(String::new()), false);
    assert_eq!(doc.current_review_range(id), Some(mapped.clone()));
    let text = doc.text().clone();
    doc.save_review_comments_after_source_write(&text, &path)
        .unwrap();
    let reopened = document(&path, &text.to_string());
    assert_eq!(reopened.current_review_range(id), Some(mapped));
    assert_eq!(
        reopened.review_comment_thread(id).unwrap().messages.len(),
        2
    );
}

#[tokio::test]
async fn unrelated_edits_and_saves_do_not_resurrect_an_outdated_comment() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let mut doc = document(&path, "first\ncode\nother\n");
    let id = doc
        .add_review_comment(CommentAnchor::new(
            CommentSide::Current,
            None,
            doc.text().slice(..),
            6..10,
        ))
        .unwrap();
    doc.save_review_comments().unwrap();
    let view = ViewId::default();
    doc.ensure_view_init(view);
    for (from, to, body) in [(6, 10, "different"), (0, 0, "unrelated\n")] {
        let edit = Transaction::change(doc.text(), [(from, to, Some(body.into()))].into_iter());
        assert!(doc.apply(&edit, view));
        assert!(doc.current_review_range(id).is_none());
    }
    let text = doc.text().clone();
    doc.save_review_comments_after_source_write(&text, &path)
        .unwrap();
    let mut doc = document(&path, &text.to_string());
    assert!(doc.current_review_range(id).is_none());
    doc.ensure_view_init(view);
    let start = "unrelated\nfirst\n".len();
    let edit = Transaction::change(
        doc.text(),
        [(start, start + 9, Some("code".into()))].into_iter(),
    );
    assert!(doc.apply(&edit, view));
    assert_eq!(doc.current_review_range(id), Some(start..start + 4));
}

#[tokio::test]
async fn local_source_edits_are_reviewable_but_cannot_overwrite_an_agent_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let mut doc = document(&path, "first\n");
    doc.local_review_revision = Some(helix_vcs::ReviewRevision {
        target_commit: "a".repeat(40),
        base_commit: "a".repeat(40),
        head_commit: "a".repeat(40),
        branch: Some("main".into()),
    });
    doc.begin_review_session(None).unwrap();
    let add = |doc: &mut Document| {
        doc.add_review_comment(CommentAnchor::new(
            CommentSide::Current,
            None,
            doc.text().slice(..),
            0..4,
        ))
    };
    add(&mut doc).unwrap();
    doc.save_review_comments().unwrap();
    let view = ViewId::default();
    doc.ensure_view_init(view);
    let edit = Transaction::change(doc.text(), [(0, 0, Some("different ".into()))].into_iter());
    assert!(doc.apply(&edit, view));
    add(&mut doc).unwrap();
    doc.save_review_comments().unwrap();
    let disk_text = Rope::from("changed by an agent\n");
    let hash = content_hash(disk_text.slice(..));
    ReviewStore::transaction(&path, |store| {
        let mut session = store.active().unwrap().clone();
        session.snapshot.content_hash = hash.clone();
        store.select(session);
        Ok(())
    })
    .unwrap();
    let error = add(&mut doc).unwrap_err();
    assert!(error.to_string().contains("reconcile"));
    assert_eq!(doc.review_session().unwrap().snapshot.content_hash, hash);
}

#[tokio::test]
async fn undo_of_a_deleted_line_restores_and_saves_the_word_anchor() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let original = "line one\nsome selected words\nline three\n";
    let mut doc = document(&path, original);
    let start = original.find("selected").unwrap();
    let range = start..start + 8;
    let id = doc
        .add_review_comment(CommentAnchor::new(
            CommentSide::Current,
            None,
            doc.text().slice(..),
            range.clone(),
        ))
        .unwrap();
    doc.save_review_comments().unwrap();
    let mut view = crate::View::new(doc.id(), Config::default().gutters);
    doc.ensure_view_init(view.id);
    let delete_line = Transaction::change(doc.text(), [(9, 29, None)].into_iter());
    assert!(doc.apply(&delete_line, view.id));
    let text = doc.text().clone();
    doc.save_review_comments_after_source_write(&text, &path)
        .unwrap();
    assert!(doc.current_review_range(id).is_none());
    assert!(doc.undo(&mut view));
    assert_eq!(doc.current_review_range(id), Some(range.clone()));
    let text = doc.text().clone();
    doc.save_review_comments_after_source_write(&text, &path)
        .unwrap();
    assert_eq!(
        document(&path, original).current_review_range(id),
        Some(range)
    );
}

#[test]
fn highly_repetitive_changed_selections_can_remain_detached() {
    let block = format!("{}z", "a".repeat(8192));
    let original = Rope::from(format!("{}{block}b", "a".repeat(40)));
    let anchor = CommentAnchor::new(
        CommentSide::Current,
        None,
        original.slice(..),
        40..40 + block.len(),
    );
    let shifted = Rope::from(format!("{}{original}", "a".repeat(32768)));
    assert!(anchor.locate(shifted.slice(..)).is_none());
}

#[tokio::test]
async fn failed_mapped_save_preserves_the_last_persisted_anchor_for_retry() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let mut doc = document(&path, "some code\n");
    let id = doc
        .add_review_comment(CommentAnchor::new(
            CommentSide::Current,
            None,
            doc.text().slice(..),
            5..9,
        ))
        .unwrap();
    doc.save_review_comments().unwrap();
    let view = ViewId::default();
    doc.ensure_view_init(view);
    let txn = Transaction::change(doc.text(), [(0, 0, Some("new ".into()))].into_iter());
    assert!(doc.apply(&txn, view));
    let current = doc.text().clone();
    let next = doc.review_comments.data.next_id;
    doc.review_comments.data.next_id = 0; // Force sidecar validation to fail before persistence.
    assert!(doc
        .save_review_comments_after_source_write(&current, &path)
        .is_err());
    assert_eq!(doc.review_store().thread(id).unwrap().anchor.range, 5..9);
    assert_eq!(doc.current_review_range(id), Some(9..13));
    doc.review_comments.data.next_id = next;
    ReviewStore::transaction(&path, |store| {
        store.reply(id, "agent".into(), "reply".into())
    })
    .unwrap();
    doc.save_review_comments_after_source_write(&current, &path)
        .unwrap();
    let mut disk = ReviewStore::default();
    disk.load(&path).unwrap();
    let thread = disk.thread(id).unwrap();
    assert_eq!(thread.anchor.range, 9..13);
    assert_eq!(thread.messages.len(), 2);
}

#[tokio::test]
async fn restored_detached_threads_reappear_on_review_entry_and_external_reload() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let original = "fn main()\n";
    let mut source = document(&path, original);
    let id = source
        .add_review_comment(CommentAnchor::new(
            CommentSide::Current,
            None,
            source.text().slice(..),
            3..7,
        ))
        .unwrap();
    source.save_review_comments().unwrap();
    for reload in [false, true] {
        let mut doc = document(&path, "gone\n");
        let mut view = crate::View::new(doc.id(), Config::default().gutters);
        doc.ensure_view_init(view.id);
        assert!(doc.current_review_range(id).is_none());
        if reload {
            std::fs::write(&path, original).unwrap();
            doc.reload_text(&mut view).unwrap();
        } else {
            let txn = Transaction::change(doc.text(), [(0, 5, Some(original.into()))].into_iter());
            assert!(doc.apply(&txn, view.id));
            doc.begin_review_session(None).unwrap();
        }
        assert_eq!(doc.current_review_range(id), Some(3..7));
    }
    // A live-mapped selection can also become outdated, then reappear at
    // another unique location after further edits.
    let mut doc = document(&path, original);
    let view = ViewId::default();
    doc.ensure_view_init(view);
    let txn = Transaction::change(doc.text(), [(3, 7, Some("gone".into()))].into_iter());
    assert!(doc.apply(&txn, view));
    assert!(doc.current_review_range(id).is_none());
    let end = doc.text().len_chars();
    let txn = Transaction::change(doc.text(), [(end, end, Some(original.into()))].into_iter());
    assert!(doc.apply(&txn, view));
    doc.begin_review_session(None).unwrap();
    assert_eq!(doc.current_review_range(id), Some(end + 3..end + 7));
}

#[test]
fn an_agent_refresh_migrating_the_selected_session_still_protects_its_content_hash() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    std::fs::write(sidecar_path(&path), br#"{"version":1,"comments":[{"id":1,"anchor":{"side":"current","range":{"start":0,"end":1},"quote":"x","prefix":"","suffix":""},"text":"legacy"}]}"#).unwrap();
    let mut doc = document(&path, "x");
    let legacy = doc.review_session().unwrap().id.clone();
    let sha = "a".repeat(40);
    doc.local_review_revision = Some(helix_vcs::ReviewRevision {
        target_commit: sha.clone(),
        base_commit: sha.clone(),
        head_commit: sha.clone(),
        branch: Some("main".into()),
    });
    let session = ReviewSession::new(
        "HEAD".into(),
        Some("main".into()),
        None,
        ReviewSnapshot {
            target_commit: Some(sha.clone()),
            base_commit: Some(sha.clone()),
            head_commit: Some(sha),
            content_hash: content_hash(Rope::from("new version").slice(..)),
            base_content_hash: None,
        },
    );
    ReviewStore::transaction(&path, |store| Ok(store.select(session.clone()))).unwrap();
    let anchor = CommentAnchor::new(CommentSide::Current, None, doc.text().slice(..), 0..1);
    assert!(doc
        .add_review_comment(anchor)
        .unwrap_err()
        .to_string()
        .contains("reconcile"));
    assert_eq!(
        doc.review_store().session(&legacy).unwrap().snapshot,
        session.snapshot
    );
}

#[test]
fn first_agent_snapshot_cannot_be_overwritten_by_a_stale_open_buffer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    std::fs::write(&path, "old").unwrap();
    let mut stale = document(&path, "old");
    std::fs::write(&path, "agent version").unwrap();
    let snapshot = ReviewSnapshot {
        content_hash: content_hash(Rope::from("agent version").slice(..)),
        ..Default::default()
    };
    let review = ReviewSession::new("HEAD".into(), None, None, snapshot);
    ReviewStore::transaction(&path, |store| {
        let id = store.select(review.clone());
        store.add(
            &id,
            CommentAnchor::new(
                CommentSide::Current,
                None,
                Rope::from("agent version").slice(..),
                0..5,
            ),
            "agent".into(),
            "finding".into(),
        )?;
        Ok(())
    })
    .unwrap();
    stale.load_review_comments().unwrap();
    assert!(stale
        .begin_review_session(None)
        .unwrap_err()
        .to_string()
        .contains("reconcile"));
    let anchor = CommentAnchor::new(CommentSide::Current, None, stale.text().slice(..), 0..3);
    assert!(stale.add_review_comment(anchor).is_err());
    let mut disk = ReviewStore::default();
    disk.load(&path).unwrap();
    assert_eq!(disk.active().unwrap().snapshot, review.snapshot);
    std::fs::write(&path, "newer local version").unwrap();
    let mut fresh = document(&path, "newer local version");
    fresh.begin_review_session(None).unwrap();
    disk.load(&path).unwrap();
    assert_eq!(
        disk.active().unwrap().snapshot.content_hash,
        content_hash(fresh.text().slice(..))
    );
}
