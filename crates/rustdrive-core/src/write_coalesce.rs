use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

const WC_SHARDS: usize = 16;

#[derive(Clone)]
struct DirtyEntry {
    data: Vec<u8>,
}

/// 16-shard durability-aware write coalescer with O(log K) range overlap detection
/// and contiguous extent consolidation (up to 128 KiB).
pub struct WriteCoalescer {
    max_bytes: usize,
    max_merge_bytes: usize,
    shards: Vec<Mutex<BTreeMap<u64, BTreeMap<u64, DirtyEntry>>>>,
    dirty_bytes: AtomicUsize,
    coalesced_overwrites: AtomicU64,
    merged_writes: AtomicU64,
}

impl WriteCoalescer {
    pub fn new(max_bytes: usize) -> Self {
        let shards = (0..WC_SHARDS).map(|_| Mutex::new(BTreeMap::new())).collect();
        Self {
            max_bytes: max_bytes.max(1024 * 1024),
            max_merge_bytes: 128 * 1024,
            shards,
            dirty_bytes: AtomicUsize::new(0),
            coalesced_overwrites: AtomicU64::new(0),
            merged_writes: AtomicU64::new(0),
        }
    }

    #[inline]
    fn shard_idx(file_id: u64) -> usize {
        (file_id.wrapping_mul(0x9E3779B97F4A7C15) as usize) & (WC_SHARDS - 1)
    }

    /// Stage a write in the per-shard dirty buffer using O(log K) range overlap pruning.
    pub fn stage_write(&self, file_id: u64, offset: u64, data: &[u8]) -> bool {
        let mut guard = self.shards[Self::shard_idx(file_id)].lock();
        let ftree = guard.entry(file_id).or_default();

        if let Some(existing) = ftree.get_mut(&offset) {
            if existing.data.len() == data.len() {
                existing.data.copy_from_slice(data);
                self.coalesced_overwrites.fetch_add(1, Ordering::Relaxed);
                return self.dirty_bytes.load(Ordering::Relaxed) >= self.max_bytes;
            }
            self.dirty_bytes
                .fetch_sub(existing.data.len(), Ordering::Relaxed);
        }

        // O(log K) overlap pruning via BTreeMap::range
        let end = offset.saturating_add(data.len() as u64);
        let mut overlaps = Vec::new();
        if let Some((&k, v)) = ftree.range(..=offset).next_back() {
            if k + v.data.len() as u64 > offset {
                overlaps.push(k);
            }
        }
        for (&k, _) in ftree.range(offset..end) {
            if k < end {
                overlaps.push(k);
            }
        }
        for k in overlaps {
            if let Some(old) = ftree.remove(&k) {
                self.dirty_bytes.fetch_sub(old.data.len(), Ordering::Relaxed);
            }
        }

        ftree.insert(
            offset,
            DirtyEntry {
                data: data.to_vec(),
            },
        );
        let new_total = self.dirty_bytes.fetch_add(data.len(), Ordering::Relaxed) + data.len();
        new_total >= self.max_bytes
    }

    /// Lock-free fast-path when dirty buffer is empty.
    #[inline]
    pub fn read_exact(&self, file_id: u64, offset: u64, out: &mut [u8]) -> bool {
        if self.dirty_bytes.load(Ordering::Relaxed) == 0 {
            return false;
        }
        let guard = self.shards[Self::shard_idx(file_id)].lock();
        if let Some(ftree) = guard.get(&file_id) {
            if let Some(entry) = ftree.get(&offset) {
                if entry.data.len() >= out.len() {
                    out.copy_from_slice(&entry.data[..out.len()]);
                    return true;
                }
            }
        }
        false
    }

    #[inline]
    pub fn has_dirty(&self, file_id: u64) -> bool {
        if self.dirty_bytes.load(Ordering::Relaxed) == 0 {
            return false;
        }
        let guard = self.shards[Self::shard_idx(file_id)].lock();
        guard.get(&file_id).is_some_and(|m| !m.is_empty())
    }

    #[inline]
    pub fn overlaps_dirty(&self, file_id: u64, offset: u64, len: usize) -> bool {
        if self.dirty_bytes.load(Ordering::Relaxed) == 0 || len == 0 {
            return false;
        }
        let end = offset.saturating_add(len as u64);
        let guard = self.shards[Self::shard_idx(file_id)].lock();
        let Some(ftree) = guard.get(&file_id) else {
            return false;
        };
        if let Some((&k, v)) = ftree.range(..=offset).next_back() {
            if k + v.data.len() as u64 > offset {
                return true;
            }
        }
        if let Some((&k, _)) = ftree.range(offset..end).next() {
            if k < end {
                return true;
            }
        }
        false
    }

    pub fn drain_file(&self, file_id: u64, merge: bool) -> Vec<(u64, Vec<u8>)> {
        let entries = {
            let mut guard = self.shards[Self::shard_idx(file_id)].lock();
            guard.remove(&file_id)
        };
        let Some(ftree) = entries else {
            return Vec::new();
        };

        let mut removed_bytes = 0usize;
        let mut out: Vec<(u64, Vec<u8>)> = Vec::with_capacity(ftree.len());

        for (off, entry) in ftree {
            removed_bytes += entry.data.len();
            if merge {
                if let Some((last_off, last_buf)) = out.last_mut() {
                    if *last_off + last_buf.len() as u64 == off
                        && last_buf.len() + entry.data.len() <= self.max_merge_bytes
                    {
                        last_buf.extend_from_slice(&entry.data);
                        self.merged_writes.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                }
            }
            out.push((off, entry.data));
        }

        if removed_bytes > 0 {
            self.dirty_bytes.fetch_sub(removed_bytes, Ordering::Relaxed);
        }
        out
    }

    pub fn discard_file(&self, file_id: u64) {
        let mut guard = self.shards[Self::shard_idx(file_id)].lock();
        if let Some(ftree) = guard.remove(&file_id) {
            let freed: usize = ftree.values().map(|e| e.data.len()).sum();
            self.dirty_bytes.fetch_sub(freed, Ordering::Relaxed);
        }
    }

    pub fn dirty_bytes(&self) -> usize {
        self.dirty_bytes.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> (u64, u64) {
        (
            self.coalesced_overwrites.load(Ordering::Relaxed),
            self.merged_writes.load(Ordering::Relaxed),
        )
    }
}
