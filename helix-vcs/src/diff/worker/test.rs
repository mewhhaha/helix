use helix_core::Rope;
use tokio::task::JoinHandle;

use crate::diff::{DiffHandle, Hunk};

use std::time::Duration;

#[tokio::test]
async fn ordinary_edits_can_render_while_an_update_is_queued() {
    let (channel, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let differ = DiffHandle {
        channel,
        diff: Default::default(),
        inverted: false,
    };
    assert!(differ.update_document(Rope::from_str("edit"), false));
    assert!(receiver.recv().await.unwrap().render_lock.is_none());
    assert!(differ.update_document(Rope::from_str("blocking edit"), true));
    assert!(receiver.recv().await.unwrap().render_lock.is_some());
}

#[tokio::test]
async fn new_diff_requests_redraw_on_initial_publication() {
    helix_event::start_frame();
    let (differ, handle) = DiffHandle::new_test("base\n", "current\n");
    assert_eq!(
        differ.into_diff(handle).await,
        vec![Hunk {
            before: 0..1,
            after: 0..1,
        }]
    );
    tokio::time::timeout(Duration::from_secs(1), helix_event::redraw_requested())
        .await
        .expect("the first published diff must repaint without another input event");
}

#[tokio::test]
async fn oversized_document_clears_existing_hunks() {
    let (differ, handle) = DiffHandle::new_test("base\n", "doc\n");
    differ.update_document(
        Rope::from_str(&"\n".repeat(crate::diff::MAX_DIFF_LINES)),
        false,
    );
    assert!(differ.into_diff(handle).await.is_empty());
}

#[tokio::test]
async fn initially_oversized_document_resumes_diffing_when_small() {
    let (differ, handle) =
        DiffHandle::new_test("base\n", &"\n".repeat(crate::diff::MAX_DIFF_LINES));
    differ.update_document(Rope::from_str("doc\n"), false);
    assert_eq!(
        differ.into_diff(handle).await,
        vec![Hunk {
            before: 0..1,
            after: 0..1
        }]
    );
}

impl DiffHandle {
    fn new_test(diff_base: &str, doc: &str) -> (DiffHandle, JoinHandle<()>) {
        DiffHandle::new_with_handle(Rope::from_str(diff_base), Rope::from_str(doc))
    }
    async fn into_diff(self, handle: JoinHandle<()>) -> Vec<Hunk> {
        let diff = self.diff;
        // dropping the channel terminates the task
        drop(self.channel);
        handle.await.unwrap();
        let diff = diff.read();
        Vec::clone(&diff.hunks)
    }
}

#[tokio::test]
async fn append_line() {
    let (differ, handle) = DiffHandle::new_test("foo\n", "foo\nbar\n");
    let line_diffs = differ.into_diff(handle).await;
    assert_eq!(
        &line_diffs,
        &[Hunk {
            before: 1..1,
            after: 1..2
        }]
    )
}

#[tokio::test]
async fn prepend_line() {
    let (differ, handle) = DiffHandle::new_test("foo\n", "bar\nfoo\n");
    let line_diffs = differ.into_diff(handle).await;
    assert_eq!(
        &line_diffs,
        &[Hunk {
            before: 0..0,
            after: 0..1
        }]
    )
}

#[tokio::test]
async fn modify() {
    let (differ, handle) = DiffHandle::new_test("foo\nbar\n", "foo bar\nbar\n");
    let line_diffs = differ.into_diff(handle).await;
    assert_eq!(
        &line_diffs,
        &[Hunk {
            before: 0..1,
            after: 0..1
        }]
    )
}

#[tokio::test]
async fn delete_line() {
    let (differ, handle) = DiffHandle::new_test("foo\nfoo bar\nbar\n", "foo\nbar\n");
    let line_diffs = differ.into_diff(handle).await;
    assert_eq!(
        &line_diffs,
        &[Hunk {
            before: 1..2,
            after: 1..1
        }]
    )
}

#[tokio::test]
async fn delete_line_and_modify() {
    let (differ, handle) = DiffHandle::new_test("foo\nbar\ntest\nfoo", "foo\ntest\nfoo bar");
    let line_diffs = differ.into_diff(handle).await;
    assert_eq!(
        &line_diffs,
        &[
            Hunk {
                before: 1..2,
                after: 1..1
            },
            Hunk {
                before: 3..4,
                after: 2..3
            },
        ]
    )
}

#[tokio::test]
async fn add_use() {
    let (differ, handle) = DiffHandle::new_test(
        "use ropey::Rope;\nuse tokio::task::JoinHandle;\n",
        "use ropey::Rope;\nuse ropey::RopeSlice;\nuse tokio::task::JoinHandle;\n",
    );
    let line_diffs = differ.into_diff(handle).await;
    assert_eq!(
        &line_diffs,
        &[Hunk {
            before: 1..1,
            after: 1..2
        },]
    )
}

#[tokio::test]
async fn update_document() {
    let (differ, handle) = DiffHandle::new_test("foo\nbar\ntest\nfoo", "foo\nbar\ntest\nfoo");
    differ.update_document(Rope::from_str("foo\ntest\nfoo bar"), false);
    let line_diffs = differ.into_diff(handle).await;
    assert_eq!(
        &line_diffs,
        &[
            Hunk {
                before: 1..2,
                after: 1..1
            },
            Hunk {
                before: 3..4,
                after: 2..3
            },
        ]
    )
}

#[tokio::test]
async fn update_base() {
    let (differ, handle) = DiffHandle::new_test("foo\ntest\nfoo bar", "foo\ntest\nfoo bar");
    differ.update_diff_base(Rope::from_str("foo\nbar\ntest\nfoo"));
    let line_diffs = differ.into_diff(handle).await;
    assert_eq!(
        &line_diffs,
        &[
            Hunk {
                before: 1..2,
                after: 1..1
            },
            Hunk {
                before: 3..4,
                after: 2..3
            },
        ]
    )
}
