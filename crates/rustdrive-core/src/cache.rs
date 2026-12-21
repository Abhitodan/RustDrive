use parking_lot::RwLock;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};

const NUM_SHARDS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlockKey {
    pub file_id: u64,
    pub block_idx: u64,
}

impl BlockKey {
    #[inline]
    fn shard_index(&self) -> usize {
        let mut x = self.file_id.wrapping_mul(0x9E3779B97F4A7C15) ^ self.block_idx;
        x ^= x >> 33;
        (x as usize) & (NUM_SHARDS - 1)
    }

    #[inline]
    fn hash64(&self) -> u64 {
        let mut x = self.file_id.wrapping_mul(0x9E3779B97F4A7C15) ^ self.block_idx;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        x ^ (x >> 27)
    }
}

struct CacheEntry {
    data: Arc<[u8]>,
    freq: AtomicU8, // 2-bit saturating S3-FIFO counter (0..=3), updated lock-free on read hits!
}

/// O(1) S3-FIFO shard (SOSP '23):
/// - `get()` takes ONLY `RwLock::read()` and bumps `freq: AtomicU8` (zero write lock, zero BTreeSet!)
/// - Small FIFO `small` (10%) filters one-hit scans into ghost ring `ghost` without polluting `main` (90%).
struct S3FifoShard {
    max_entries: usize,
    small_cap: usize,
    entries: HashMap<BlockKey, CacheEntry>,
    small_q: VecDeque<BlockKey>,
    main_q: VecDeque<BlockKey>,
    ghost_q: VecDeque<u64>,
    ghost_set: std::collections::HashSet<u64>,
    scan_resistant: bool,
}

impl S3FifoShard {
    fn new(max_entries: usize, scan_resistant: bool) -> Self {
        let cap = max_entries.max(8);
        let small_cap = (cap / 10).max(2);
        Self {
            max_entries: cap,
            small_cap,
            entries: HashMap::with_capacity(cap.min(1024)),
            small_q: VecDeque::with_capacity(small_cap),
            main_q: VecDeque::with_capacity(cap),
            ghost_q: VecDeque::with_capacity(cap),
            ghost_set: std::collections::HashSet::with_capacity(cap.min(1024)),
            scan_resistant,
        }
    }

    #[inline]
    fn get(&self, key: BlockKey) -> Option<Arc<[u8]>> {
        let e = self.entries.get(&key)?;
        // Avoid dirtying cache line if already saturated at 3
        let f = e.freq.load(Ordering::Relaxed);
        if f < 3 {
            e.freq.store(f + 1, Ordering::Relaxed);
        }
        Some(Arc::clone(&e.data))
    }

    fn record_ghost(&mut self, h: u64) {
        if self.ghost_set.insert(h) {
            self.ghost_q.push_back(h);
            while self.ghost_q.len() > self.max_entries {
                if let Some(old) = self.ghost_q.pop_front() {
                    self.ghost_set.remove(&old);
                }
            }
        }
    }

    fn evict_one(&mut self) -> isize {
        // S3-FIFO eviction: prefer evicting one-hit scans from `small_q`
        while self.small_q.len() >= self.small_cap {
            if let Some(k) = self.small_q.pop_front() {
                if let Some(e) = self.entries.get(&k) {
                    if e.freq.load(Ordering::Relaxed) > 0 {
                        // Promoted from Small -> Main!
                        e.freq.store(0, Ordering::Relaxed);
                        self.main_q.push_back(k);
                        continue;
                    }
                    // One-hit scan: evict to ghost without touching Main
                    let len = e.data.len() as isize;
                    self.entries.remove(&k);
                    self.record_ghost(k.hash64());
                    return -len;
                }
            } else {
                break;
            }
        }

        // Evict from Main FIFO (second-chance decrement)
        let mut spins = self.main_q.len() * 2 + 4;
        while spins > 0 {
            spins -= 1;
            if let Some(k) = self.main_q.pop_front() {
                if let Some(e) = self.entries.get(&k) {
                    let f = e.freq.load(Ordering::Relaxed);
                    if f > 0 {
                        e.freq.store(f - 1, Ordering::Relaxed);
                        self.main_q.push_back(k);
                    } else {
                        let len = e.data.len() as isize;
                        self.entries.remove(&k);
                        return -len;
                    }
                }
            } else {
                break;
            }
        }

        // Fallback: drain any stale entry from small_q
        while let Some(k) = self.small_q.pop_front() {
            if let Some(e) = self.entries.remove(&k) {
                return -(e.data.len() as isize);
            }
        }
        0
    }

    fn put(&mut self, key: BlockKey, data: Arc<[u8]>) -> (bool, isize) {
        let new_len = data.len() as isize;
        if let Some(existing) = self.entries.get_mut(&key) {
            let old_len = existing.data.len() as isize;
            existing.data = data;
            let f = existing.freq.load(Ordering::Relaxed);
            if f < 3 {
                existing.freq.store(f + 1, Ordering::Relaxed);
            }
            return (true, new_len - old_len);
        }

        let mut delta = 0isize;
        while self.entries.len() >= self.max_entries {
            let d = self.evict_one();
            delta += d;
            if d == 0 {
                break;
            }
        }

        let in_ghost = self.ghost_set.remove(&key.hash64());
        self.entries.insert(
            key,
            CacheEntry {
                data,
                freq: AtomicU8::new(0),
            },
        );
        if in_ghost || !self.scan_resistant {
            self.main_q.push_back(key);
        } else {
            self.small_q.push_back(key);
        }
        delta += new_len;
        (true, delta)
    }

    fn invalidate(&mut self, key: BlockKey) -> usize {
        if let Some(e) = self.entries.remove(&key) {
            e.data.len()
        } else {
            0
        }
    }

    fn invalidate_file(&mut self, file_id: u64) -> usize {
        let mut freed = 0usize;
        self.entries.retain(|k, v| {
            if k.file_id == file_id {
                freed += v.data.len();
                false
            } else {
                true
            }
        });
        freed
    }

    fn clear(&mut self) -> usize {
        let freed: usize = self.entries.values().map(|e| e.data.len()).sum();
        self.entries.clear();
        self.small_q.clear();
        self.main_q.clear();
        self.ghost_q.clear();
        self.ghost_set.clear();
        freed
    }
}

/// 64-shard O(1) S3-FIFO read cache: read hits take `RwLock::read()` with zero heap churn.
pub struct ShardedReadCache {
    shards: Vec<RwLock<S3FifoShard>>,
    block_size: usize,
    budget_bytes: AtomicUsize,
    used_bytes: AtomicUsize,
    bypass: AtomicBool,
    hits: AtomicU64,
    misses: AtomicU64,
    admissions_rejected: AtomicU64,
}

impl ShardedReadCache {
    pub fn new(budget_bytes: usize, block_size: usize, scan_resistant: bool) -> Self {
        let total_blocks = (budget_bytes / block_size.max(4096)).max(NUM_SHARDS * 8);
        let per_shard = total_blocks / NUM_SHARDS;
        let shards = (0..NUM_SHARDS)
            .map(|_| RwLock::new(S3FifoShard::new(per_shard, scan_resistant)))
            .collect();
        Self {
            shards,
            block_size: block_size.max(4096),
            budget_bytes: AtomicUsize::new(budget_bytes),
            used_bytes: AtomicUsize::new(0),
            bypass: AtomicBool::new(false),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            admissions_rejected: AtomicU64::new(0),
        }
    }

    pub fn set_bypass(&self, bypass: bool) {
        self.bypass.store(bypass, Ordering::Relaxed);
    }

    pub fn is_bypassed(&self) -> bool {
        self.bypass.load(Ordering::Relaxed)
    }

    pub fn set_scan_resistant(&self, enabled: bool) {
        for s in &self.shards {
            s.write().scan_resistant = enabled;
        }
    }

    pub fn resize_budget(&self, new_budget_bytes: usize) {
        self.budget_bytes.store(new_budget_bytes, Ordering::Relaxed);
        let per_shard = ((new_budget_bytes / self.block_size) / NUM_SHARDS).max(8);
        for s in &self.shards {
            let mut g = s.write();
            g.max_entries = per_shard;
            g.small_cap = (per_shard / 10).max(2);
            while g.entries.len() > g.max_entries {
                let d = g.evict_one();
                if d < 0 {
                    self.used_bytes.fetch_sub((-d) as usize, Ordering::Relaxed);
                } else {
                    break;
                }
            }
        }
    }

    #[inline]
    pub fn get(&self, key: BlockKey) -> Option<Arc<[u8]>> {
        if self.bypass.load(Ordering::Relaxed) {
            return None;
        }
        let shard = &self.shards[key.shard_index()];
        let res = shard.read().get(key);
        if res.is_some() {
            self.hits.fetch_add(1, Ordering::Relaxed);
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
        }
        res
    }

    pub fn put(&self, key: BlockKey, data: Arc<[u8]>) {
        if self.bypass.load(Ordering::Relaxed) {
            return;
        }
        let shard = &self.shards[key.shard_index()];
        let (admitted, delta) = shard.write().put(key, data);
        if !admitted {
            self.admissions_rejected.fetch_add(1, Ordering::Relaxed);
        } else if delta > 0 {
            self.used_bytes.fetch_add(delta as usize, Ordering::Relaxed);
        } else if delta < 0 {
            self.used_bytes
                .fetch_sub((-delta) as usize, Ordering::Relaxed);
        }
    }

    pub fn invalidate_block(&self, key: BlockKey) {
        let freed = self.shards[key.shard_index()].write().invalidate(key);
        if freed > 0 {
            self.used_bytes.fetch_sub(freed, Ordering::Relaxed);
        }
    }

    pub fn invalidate_range(&self, file_id: u64, offset: u64, len: usize) {
        if len == 0 || self.used_bytes.load(Ordering::Relaxed) == 0 {
            return;
        }
        let bs = self.block_size as u64;
        let first = offset / bs;
        let last = (offset + len as u64 - 1) / bs;
        for b in first..=last {
            self.invalidate_block(BlockKey {
                file_id,
                block_idx: b,
            });
        }
    }

    pub fn invalidate_file(&self, file_id: u64) {
        if self.used_bytes.load(Ordering::Relaxed) == 0 {
            return;
        }
        let mut total = 0usize;
        for s in &self.shards {
            total += s.write().invalidate_file(file_id);
        }
        if total > 0 {
            self.used_bytes.fetch_sub(total, Ordering::Relaxed);
        }
    }

    pub fn clear(&self) {
        for s in &self.shards {
            s.write().clear();
        }
        self.used_bytes.store(0, Ordering::Relaxed);
    }

    pub fn used_bytes(&self) -> usize {
        self.used_bytes.load(Ordering::Relaxed)
    }

    pub fn budget_bytes(&self) -> usize {
        self.budget_bytes.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> (u64, u64, u64) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
            self.admissions_rejected.load(Ordering::Relaxed),
        )
    }
}
