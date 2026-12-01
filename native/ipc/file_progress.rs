//! 文件进度快照同时携带有效完成量和实际处理量，丢失中间事件不改变计数含义。
use super::{Progress, ProgressNotify};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Snapshot {
    pub index: u32,
    pub sequence: u64,
    pub completed: u64,
    pub work_total: u64,
    pub processed: u64,
    pub finished: bool,
}

struct State {
    snapshot: Snapshot,
    /// `completed` when the current segment began
    base: u64,
    /// bytes the current segment has reported
    done: u64,
}

#[derive(Clone)]
pub struct Reporter {
    state: Arc<Mutex<State>>,
    notify: ProgressNotify,
}
impl Reporter {
    pub fn new(total: u64, notify: ProgressNotify) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                snapshot: Snapshot {
                    index: 0,
                    sequence: 0,
                    completed: 0,
                    work_total: total,
                    processed: 0,
                    finished: false,
                },
                base: 0,
                done: 0,
            })),
            notify,
        }
    }
    fn update(&self, change: impl FnOnce(&mut State)) {
        let snapshot = {
            let mut state = self.state.lock().unwrap();
            change(&mut state);
            state.snapshot.sequence += 1;
            state.snapshot.clone()
        };
        (self.notify)(Progress::File(snapshot));
    }
    /// Starts a part of the file's work whose byte counts restart at zero
    /// (the base of a hybrid patch, then its diff); they add to what earlier
    /// parts completed.
    pub fn segment(&self) {
        self.update(|state| {
            state.base = state.snapshot.completed;
            state.done = 0;
        });
    }
    /// Bytes of the current segment so far; a repeated count adds nothing.
    pub fn bytes(&self, done: usize) {
        self.update(|state| {
            let done = done as u64;
            state.snapshot.processed += done.saturating_sub(state.done);
            state.done = done;
            state.snapshot.completed = state.base + done;
            state.snapshot.work_total = state.snapshot.work_total.max(state.snapshot.completed);
        });
    }
    /// Resets the current file's visible progress to zero for a whole-file retry
    /// while keeping `processed` monotonic and advancing `sequence`.
    pub fn reset(&self) {
        self.update(|state| {
            state.base = 0;
            state.done = 0;
            state.snapshot.completed = 0;
        });
    }
    /// Resets only the current segment's visible progress back to `state.base`
    /// for a segment retry while keeping `processed` monotonic and advancing `sequence`.
    pub fn reset_segment(&self) {
        self.update(|state| {
            state.done = 0;
            state.snapshot.completed = state.base;
        });
    }
    pub fn finish(&self) {
        self.update(|state| state.snapshot.finished = true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_segment_preserves_base_while_reset_clears_whole_file() {
        let snaps = Arc::new(Mutex::new(Vec::<Snapshot>::new()));
        let snaps_cb = snaps.clone();
        let notify = crate::ipc::progress_notify(move |p| {
            if let Progress::File(snap) = p {
                snaps_cb.lock().unwrap().push(snap);
            }
        });
        let reporter = Reporter::new(150, notify);

        reporter.segment();
        reporter.bytes(100);
        reporter.segment();
        reporter.bytes(30);
        reporter.reset_segment();
        reporter.bytes(50);
        reporter.reset();

        let snaps = snaps.lock().unwrap();
        // After base segment (100) + diff attempt 1 (30) -> reset_segment rolls back only diff.
        let after_seg_reset = &snaps[4];
        assert_eq!(after_seg_reset.completed, 100);
        assert_eq!(after_seg_reset.processed, 130);
        assert!(after_seg_reset.sequence > snaps[3].sequence);

        // Diff retry reports 50 -> completed reaches 150, processed accumulates monotonically.
        let after_retry = &snaps[5];
        assert_eq!(after_retry.completed, 150);
        assert_eq!(after_retry.processed, 180);

        // Whole-file reset still clears base and completed to 0 while keeping processed monotonic.
        let after_full_reset = &snaps[6];
        assert_eq!(after_full_reset.completed, 0);
        assert_eq!(after_full_reset.processed, 180);
        assert!(after_full_reset.sequence > after_retry.sequence);
    }
}
