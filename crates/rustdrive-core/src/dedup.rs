use crate::cache::BlockKey;
use parking_lot::{Condvar, Mutex};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

const DEDUP_SHARDS: usize = 16;

struct InflightSlot {
    done: Mutex<Option<Result<Arc<[u8]>, i32>>>,
    cvar: Condvar,
}

/// 16-shard singleflight coordinator: deduplicates concurrent misses to the same
/// `(file_id, block_idx)` without global mutex contention.
pub struct InflightReadDedup {
    shards: Vec<Mutex<HashMap<BlockKey, Arc<InflightSlot>>>>,
    dedup_hits: AtomicU64,
}

impl InflightReadDedup {
    pub fn new() -> Self {
        let shards = (0..DEDUP_SHARDS)
            .map(|_| Mutex::new(HashMap::new()))
            .collect();
        Self {
            shards,
            dedup_hits: AtomicU64::new(0),
        }
    }

    #[inline]
    fn shard_idx(key: BlockKey) -> usize {
        let mut x = key.file_id.wrapping_mul(0x9E3779B97F4A7C15) ^ key.block_idx;
        x ^= x >> 33;
        (x as usize) & (DEDUP_SHARDS - 1)
    }

    pub fn get_or_load<F>(&self, key: BlockKey, loader: F) -> Result<Arc<[u8]>, i32>
    where
        F: FnOnce() -> Result<Arc<[u8]>, i32>,
    {
        let shard = &self.shards[Self::shard_idx(key)];
        let (slot, is_leader) = {
            let mut map = shard.lock();
            if let Some(existing) = map.get(&key) {
                self.dedup_hits.fetch_add(1, Ordering::Relaxed);
                (Arc::clone(existing), false)
            } else {
                let s = Arc::new(InflightSlot {
                    done: Mutex::new(None),
                    cvar: Condvar::new(),
                });
                map.insert(key, Arc::clone(&s));
                (s, true)
            }
        };

        if is_leader {
            let res = loader();
            {
                let mut g = slot.done.lock();
                *g = Some(res.clone());
                slot.cvar.notify_all();
            }
            shard.lock().remove(&key);
            res
        } else {
            let mut g = slot.done.lock();
            while g.is_none() {
                slot.cvar.wait(&mut g);
            }
            g.clone().unwrap()
        }
    }

    pub fn dedup_hits(&self) -> u64 {
        self.dedup_hits.load(Ordering::Relaxed)
    }
}

impl Default for InflightReadDedup {
    fn default() -> Self {
        Self::new()
    }
}
