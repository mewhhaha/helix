use std::sync::Arc;

use helix_core::{Rope, RopeSlice};
use imara_diff::{IndentHeuristic, IndentLevel, InternedInput};
use parking_lot::RwLock;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::{timeout, Duration};

use crate::diff::{DiffInner, Event, ALGORITHM, DIFF_DEBOUNCE_TIME_ASYNC, DIFF_DEBOUNCE_TIME_SYNC};

use super::line_cache::InternedRopeLines;

#[cfg(test)]
mod test;

pub(super) struct DiffWorker {
    pub channel: UnboundedReceiver<Event>,
    pub diff: Arc<RwLock<DiffInner>>,
}

impl DiffWorker {
    pub async fn run(mut self, diff_base: Rope, doc: Rope) {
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
        while let Some(first) = self.channel.recv().await {
            let mut base = None;
            let mut doc = None;
            let mut lock = None;
            let mut event = first;
            loop {
                if event.is_base {
                    base = Some(event.text);
                } else {
                    doc = Some(event.text);
                }
                lock = lock.or(event.render_lock);
                let debounce = if lock.is_some() {
                    DIFF_DEBOUNCE_TIME_SYNC
                } else {
                    DIFF_DEBOUNCE_TIME_ASYNC
                };
                match timeout(Duration::from_millis(debounce), self.channel.recv()).await {
                    Ok(Some(next)) => event = next,
                    _ => break,
                }
            }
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
            drop(lock);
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
