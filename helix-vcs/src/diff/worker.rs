use std::sync::Arc;

use helix_core::{Rope, RopeSlice};
use imara_diff::{IndentHeuristic, IndentLevel, InternedInput};
use parking_lot::RwLock;
use tokio::time::{timeout_at, Duration, Instant};

use crate::diff::{
    DiffInner, Mailbox, Pending, ALGORITHM, DIFF_DEBOUNCE_TIME_ASYNC, DIFF_DEBOUNCE_TIME_SYNC,
};

use super::line_cache::InternedRopeLines;

#[cfg(test)]
mod test;

pub(super) struct DiffWorker {
    pub mailbox: Arc<Mailbox>,
    pub diff: Arc<RwLock<DiffInner>>,
}

impl DiffWorker {
    pub async fn run(self, diff_base: Rope, doc: Rope) {
        let (mut interner, mut diff) = helix_event::spawn_cpu(move || {
            let interner = InternedRopeLines::new(diff_base, doc);
            let mut diff = imara_diff::Diff::default();
            if let Some(lines) = interner.interned_lines() {
                perform_diff(&mut diff, lines);
            }
            (interner, diff)
        })
        .await;
        self.apply_hunks(&interner, &diff);
        while let Some(Pending {
            base,
            doc,
            render_lock,
            ..
        }) = self.next_update().await
        {
            (interner, diff) = helix_event::spawn_cpu(move || {
                if let Some(base) = base {
                    interner.update_diff_base(base, doc);
                } else if let Some(doc) = doc {
                    interner.update_doc(doc);
                }
                if let Some(lines) = interner.interned_lines() {
                    perform_diff(&mut diff, lines);
                } else {
                    diff = imara_diff::Diff::default();
                }
                (interner, diff)
            })
            .await;
            self.apply_hunks(&interner, &diff);
            drop(render_lock);
        }
    }

    async fn next_update(&self) -> Option<Pending> {
        let ready = Instant::now();
        loop {
            let deadline = {
                let mut pending = self.mailbox.pending.lock();
                if let Some(updated) = pending.updated {
                    let delay = if pending.render_lock.is_some() {
                        DIFF_DEBOUNCE_TIME_SYNC
                    } else {
                        DIFF_DEBOUNCE_TIME_ASYNC
                    };
                    let deadline = ready.max(updated) + Duration::from_millis(delay);
                    if pending.closed || deadline <= Instant::now() {
                        // Drain the final update on shutdown before releasing its render guard.
                        let closed = pending.closed;
                        return Some(std::mem::replace(
                            &mut *pending,
                            Pending {
                                closed,
                                ..Default::default()
                            },
                        ));
                    }
                    Some(deadline)
                } else if pending.closed {
                    return None;
                } else {
                    None
                }
            };
            let changed = self.mailbox.changed.notified();
            if let Some(deadline) = deadline {
                let _ = timeout_at(deadline, changed).await;
            } else {
                changed.await;
            }
        }
    }

    fn apply_hunks(&self, interner: &InternedRopeLines, computed: &imara_diff::Diff) {
        let mut diff = self.diff.write();
        diff.diff_base = interner.diff_base();
        diff.doc = interner.doc();
        diff.hunks.clear();
        diff.hunks.extend(computed.hunks());
        static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        diff.generation = GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        drop(diff);
        helix_event::request_redraw();
    }
}

pub(super) fn perform_diff(diff: &mut imara_diff::Diff, input: &InternedInput<RopeSlice>) {
    diff.compute_with(
        ALGORITHM,
        &input.before,
        &input.after,
        input.interner.num_tokens(),
    );
    diff.postprocess_with(
        &input.before,
        &input.after,
        IndentHeuristic::new(|token| IndentLevel::for_ascii_line(input.interner[token].bytes(), 4)),
    );
}
