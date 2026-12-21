use parking_lot::Mutex;
use std::collections::HashMap;

struct StreamState {
    last_block: u64,
    streak: u32,
}

/// Lightweight per-file sequential stride detector for bounded read-ahead.
pub struct ReadAheadTracker {
    streams: Mutex<HashMap<u64, StreamState>>,
    ra_blocks: u32,
}

impl ReadAheadTracker {
    pub fn new(ra_blocks: u32) -> Self {
        Self {
            streams: Mutex::new(HashMap::new()),
            ra_blocks,
        }
    }

    /// Records a read of `block_idx` for `file_id`.
    /// Returns `Some(next_blocks)` to prefetch if sequential streak >= 3.
    pub fn on_read(&self, file_id: u64, block_idx: u64) -> Option<Vec<u64>> {
        if self.ra_blocks == 0 {
            return None;
        }
        let mut map = self.streams.lock();
        if map.len() > 4096 {
            map.clear();
        }
        let st = map.entry(file_id).or_insert(StreamState {
            last_block: u64::MAX,
            streak: 0,
        });

        if block_idx == st.last_block.wrapping_add(1) {
            st.streak = st.streak.saturating_add(1);
        } else {
            st.streak = 0;
        }
        st.last_block = block_idx;

        if st.streak >= 3 && (st.streak % self.ra_blocks == 0) {
            Some((1..=self.ra_blocks as u64).map(|k| block_idx + k).collect())
        } else {
            None
        }
    }

    pub fn remove_file(&self, file_id: u64) {
        self.streams.lock().remove(&file_id);
    }
}
