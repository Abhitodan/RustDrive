use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PolicyKind {
    Bypass,
    Lru,
    ScanAwareLru,
    Lfu,
    TwoTouch,
    WTinyLfu,
    Adaptive,
}

impl PolicyKind {
    pub fn all() -> &'static [PolicyKind] {
        &[
            PolicyKind::Bypass,
            PolicyKind::Lru,
            PolicyKind::ScanAwareLru,
            PolicyKind::Lfu,
            PolicyKind::TwoTouch,
            PolicyKind::WTinyLfu,
            PolicyKind::Adaptive,
        ]
    }

    pub fn name(&self) -> &'static str {
        match self {
            PolicyKind::Bypass => "bypass",
            PolicyKind::Lru => "lru",
            PolicyKind::ScanAwareLru => "scan_aware_lru",
            PolicyKind::Lfu => "lfu",
            PolicyKind::TwoTouch => "two_touch",
            PolicyKind::WTinyLfu => "w_tinylfu",
            PolicyKind::Adaptive => "adaptive",
        }
    }

    /// Per-op CPU metadata overhead in microseconds.
    pub fn cpu_overhead_us(&self) -> f64 {
        match self {
            PolicyKind::Bypass => 0.05,
            PolicyKind::Lru => 0.15,
            PolicyKind::ScanAwareLru => 0.22,
            PolicyKind::Lfu => 0.35,
            PolicyKind::TwoTouch => 0.20,
            PolicyKind::WTinyLfu => 0.32,
            PolicyKind::Adaptive => 0.38,
        }
    }
}

pub trait CachePolicy {
    fn access(&mut self, key: u64, is_prefetch: bool) -> bool;
    fn invalidate(&mut self, key: u64);
    fn insert_if_admitted(&mut self, key: u64);
    fn is_bypassed(&self) -> bool {
        false
    }
}

/// 0. Passthrough bypass (no caching)
pub struct BypassCache;
impl CachePolicy for BypassCache {
    fn access(&mut self, _key: u64, _is_prefetch: bool) -> bool {
        false
    }
    fn invalidate(&mut self, _key: u64) {}
    fn insert_if_admitted(&mut self, _key: u64) {}
    fn is_bypassed(&self) -> bool {
        true
    }
}

/// 1. Exact O(log N) timestamped LRU (simple, deterministic, bug-free)
pub struct LruCache {
    cap: usize,
    tick: u64,
    map: HashMap<u64, u64>,
    order: BTreeSet<(u64, u64)>,
}

impl LruCache {
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            tick: 0,
            map: HashMap::with_capacity(cap),
            order: BTreeSet::new(),
        }
    }

    fn touch(&mut self, key: u64) {
        if let Some(&old_t) = self.map.get(&key) {
            self.order.remove(&(old_t, key));
        }
        self.tick += 1;
        self.map.insert(key, self.tick);
        self.order.insert((self.tick, key));
    }

    fn contains(&self, key: u64) -> bool {
        self.map.contains_key(&key)
    }

    fn peek_victim(&self) -> Option<u64> {
        self.order.first().map(|&(_, k)| k)
    }

    fn evict_one(&mut self) -> Option<u64> {
        if let Some((t, k)) = self.order.pop_first() {
            let _ = t;
            self.map.remove(&k);
            Some(k)
        } else {
            None
        }
    }

    fn insert(&mut self, key: u64) -> Option<u64> {
        if self.map.contains_key(&key) {
            self.touch(key);
            return None;
        }
        let evicted = if self.map.len() >= self.cap {
            self.evict_one()
        } else {
            None
        };
        self.touch(key);
        evicted
    }

    fn remove(&mut self, key: u64) -> bool {
        if let Some(old_t) = self.map.remove(&key) {
            self.order.remove(&(old_t, key));
            true
        } else {
            false
        }
    }

    fn len(&self) -> usize {
        self.map.len()
    }
}

impl CachePolicy for LruCache {
    fn access(&mut self, key: u64, _is_prefetch: bool) -> bool {
        if self.contains(key) {
            self.touch(key);
            true
        } else {
            self.insert(key);
            false
        }
    }

    fn invalidate(&mut self, key: u64) {
        self.remove(key);
    }

    fn insert_if_admitted(&mut self, key: u64) {
        self.insert(key);
    }
}

/// 2. Scan-Aware Segmented LRU (25% probationary, 75% protected)
pub struct ScanAwareLru {
    prob: LruCache,
    prot: LruCache,
}

impl ScanAwareLru {
    pub fn new(cap: usize) -> Self {
        let prot_cap = ((cap as f64) * 0.75).round().max(1.0) as usize;
        let prob_cap = cap.saturating_sub(prot_cap).max(1);
        Self {
            prob: LruCache::new(prob_cap),
            prot: LruCache::new(prot_cap),
        }
    }
}

impl CachePolicy for ScanAwareLru {
    fn access(&mut self, key: u64, _is_prefetch: bool) -> bool {
        if self.prot.contains(key) {
            self.prot.touch(key);
            return true;
        }
        if self.prob.remove(key) {
            if let Some(demoted) = self.prot.insert(key) {
                self.prob.insert(demoted);
            }
            return true;
        }
        self.prob.insert(key);
        false
    }

    fn invalidate(&mut self, key: u64) {
        self.prob.remove(key);
        self.prot.remove(key);
    }

    fn insert_if_admitted(&mut self, key: u64) {
        if !self.prot.contains(key) {
            self.prob.insert(key);
        }
    }
}

/// 3. Exact LFU with LRU tie-break (demonstrates stale-history weakness on phase shifts)
pub struct LfuCache {
    cap: usize,
    tick: u64,
    // key -> (freq, last_tick)
    map: HashMap<u64, (u64, u64)>,
    order: BTreeSet<(u64, u64, u64)>, // (freq, last_tick, key)
}

impl LfuCache {
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            tick: 0,
            map: HashMap::with_capacity(cap),
            order: BTreeSet::new(),
        }
    }
}

impl CachePolicy for LfuCache {
    fn access(&mut self, key: u64, _is_prefetch: bool) -> bool {
        self.tick += 1;
        if let Some(&(freq, old_t)) = self.map.get(&key) {
            self.order.remove(&(freq, old_t, key));
            let nf = freq + 1;
            self.map.insert(key, (nf, self.tick));
            self.order.insert((nf, self.tick, key));
            return true;
        }
        if self.map.len() >= self.cap {
            if let Some((_, _, victim)) = self.order.pop_first() {
                self.map.remove(&victim);
            }
        }
        self.map.insert(key, (1, self.tick));
        self.order.insert((1, self.tick, key));
        false
    }

    fn invalidate(&mut self, key: u64) {
        if let Some((f, t)) = self.map.remove(&key) {
            self.order.remove(&(f, t, key));
        }
    }

    fn insert_if_admitted(&mut self, key: u64) {
        if !self.map.contains_key(&key) {
            let _ = self.access(key, true);
        }
    }
}

/// 4. Two-Touch Admission (bounded ghost history; admits into LRU only on 2nd touch)
pub struct TwoTouchCache {
    lru: LruCache,
    ghost_cap: usize,
    ghost_set: HashSet<u64>,
    ghost_queue: VecDeque<u64>,
}

impl TwoTouchCache {
    pub fn new(cap: usize) -> Self {
        let ghost_cap = (cap * 2).max(16);
        Self {
            lru: LruCache::new(cap),
            ghost_cap,
            ghost_set: HashSet::with_capacity(ghost_cap),
            ghost_queue: VecDeque::with_capacity(ghost_cap),
        }
    }

    fn record_ghost(&mut self, key: u64) {
        if self.ghost_set.contains(&key) {
            return;
        }
        if self.ghost_queue.len() >= self.ghost_cap {
            if let Some(old) = self.ghost_queue.pop_front() {
                self.ghost_set.remove(&old);
            }
        }
        self.ghost_set.insert(key);
        self.ghost_queue.push_back(key);
    }
}

impl CachePolicy for TwoTouchCache {
    fn access(&mut self, key: u64, _is_prefetch: bool) -> bool {
        if self.lru.contains(key) {
            self.lru.touch(key);
            return true;
        }
        if self.ghost_set.remove(&key) {
            self.lru.insert(key);
        } else {
            self.record_ghost(key);
        }
        false
    }

    fn invalidate(&mut self, key: u64) {
        self.lru.remove(key);
    }

    fn insert_if_admitted(&mut self, key: u64) {
        if self.ghost_set.contains(&key) {
            self.lru.insert(key);
        }
    }
}

/// 4-bit Count-Min Sketch + Doorkeeper for W-TinyLFU (Einziger, Friedman, Manes)
struct CountMinSketch {
    width: usize,
    rows: [Vec<u8>; 4],
    doorkeeper: HashSet<u64>,
    additions: usize,
    reset_threshold: usize,
}

impl CountMinSketch {
    fn new(capacity: usize) -> Self {
        let width = (capacity.next_power_of_two()).max(64);
        Self {
            width,
            rows: [
                vec![0; width],
                vec![0; width],
                vec![0; width],
                vec![0; width],
            ],
            doorkeeper: HashSet::with_capacity(capacity),
            additions: 0,
            reset_threshold: capacity * 10,
        }
    }

    #[inline]
    fn hash(key: u64, seed: u64) -> usize {
        let mut x = key.wrapping_add(seed);
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
        (x ^ (x >> 31)) as usize
    }

    fn increment(&mut self, key: u64) {
        if !self.doorkeeper.contains(&key) {
            self.doorkeeper.insert(key);
        } else {
            const SEEDS: [u64; 4] = [
                0x9E3779B97F4A7C15,
                0xC2B2AE3D27D4EB4F,
                0x165667B19E3779F9,
                0x85EBCA77C2B2AE63,
            ];
            let mask = self.width - 1;
            for (r, &s) in SEEDS.iter().enumerate() {
                let idx = Self::hash(key, s) & mask;
                if self.rows[r][idx] < 15 {
                    self.rows[r][idx] += 1;
                }
            }
        }
        self.additions += 1;
        if self.additions >= self.reset_threshold {
            self.halve();
        }
    }

    fn estimate(&self, key: u64) -> u8 {
        const SEEDS: [u64; 4] = [
            0x9E3779B97F4A7C15,
            0xC2B2AE3D27D4EB4F,
            0x165667B19E3779F9,
            0x85EBCA77C2B2AE63,
        ];
        let mask = self.width - 1;
        let mut min_v = 15u8;
        for (r, &s) in SEEDS.iter().enumerate() {
            let idx = Self::hash(key, s) & mask;
            min_v = min_v.min(self.rows[r][idx]);
        }
        let dk = if self.doorkeeper.contains(&key) { 1 } else { 0 };
        min_v.saturating_add(dk)
    }

    fn halve(&mut self) {
        for row in &mut self.rows {
            for c in row.iter_mut() {
                *c >>= 1;
            }
        }
        self.doorkeeper.clear();
        self.additions = 0;
    }
}

/// 5. W-TinyLFU (1% Window LRU + 4-bit CMS + SLRU Main 20/80)
pub struct WTinyLfuCache {
    window: LruCache,
    prob: LruCache,
    prot: LruCache,
    cms: CountMinSketch,
    prob_cap: usize,
}

impl WTinyLfuCache {
    pub fn new(cap: usize) -> Self {
        let win_cap = ((cap as f64) * 0.01).ceil().max(1.0) as usize;
        let main_cap = cap.saturating_sub(win_cap).max(2);
        let prot_cap = ((main_cap as f64) * 0.80).round().max(1.0) as usize;
        let prob_cap = main_cap.saturating_sub(prot_cap).max(1);
        Self {
            window: LruCache::new(win_cap),
            prob: LruCache::new(prob_cap),
            prot: LruCache::new(prot_cap),
            cms: CountMinSketch::new(cap),
            prob_cap,
        }
    }
}

impl CachePolicy for WTinyLfuCache {
    fn access(&mut self, key: u64, _is_prefetch: bool) -> bool {
        self.cms.increment(key);
        if self.window.contains(key) {
            self.window.touch(key);
            return true;
        }
        if self.prot.contains(key) {
            self.prot.touch(key);
            return true;
        }
        if self.prob.remove(key) {
            if let Some(demoted) = self.prot.insert(key) {
                self.prob.insert(demoted);
            }
            return true;
        }

        // Miss: insert into Window LRU; if Window evicts a candidate, run TinyLFU admission filter
        if let Some(candidate) = self.window.insert(key) {
            if self.prob.len() < self.prob_cap {
                self.prob.insert(candidate);
            } else if let Some(victim) = self.prob.peek_victim() {
                if self.cms.estimate(candidate) >= self.cms.estimate(victim) {
                    self.prob.insert(candidate);
                }
            }
        }
        false
    }

    fn invalidate(&mut self, key: u64) {
        self.window.remove(key);
        self.prob.remove(key);
        self.prot.remove(key);
    }

    fn insert_if_admitted(&mut self, key: u64) {
        if !self.window.contains(key) && !self.prob.contains(key) && !self.prot.contains(key) {
            let _ = self.access(key, true);
        }
    }
}

/// 6. Adaptive Policy Engine with Bounded Telemetry & Hysteresis
/// Observes hit rate & sequentiality in 256-op epochs; bypasses cache when hit rate < 5%
/// (with 2-epoch hysteresis) and re-probes periodically via shadow CMS/doorkeeper.
pub struct AdaptiveCache {
    inner: WTinyLfuCache,
    bypass_active: bool,
    epoch_ops: usize,
    epoch_hits: usize,
    epoch_seq: usize,
    last_block: Option<u64>,
    low_hit_streak: u32,
    bypass_epochs: u32,
}

impl AdaptiveCache {
    pub fn new(cap: usize) -> Self {
        Self {
            inner: WTinyLfuCache::new(cap),
            bypass_active: false,
            epoch_ops: 0,
            epoch_hits: 0,
            epoch_seq: 0,
            last_block: None,
            low_hit_streak: 0,
            bypass_epochs: 0,
        }
    }

    fn maybe_adapt(&mut self) {
        const EPOCH: usize = 256;
        if self.epoch_ops < EPOCH {
            return;
        }
        let hit_rate = (self.epoch_hits as f64) / (self.epoch_ops as f64);
        let seq_rate = (self.epoch_seq as f64) / (self.epoch_ops as f64);

        if !self.bypass_active {
            // Hysteresis: require 2 consecutive low-benefit epochs before bypassing
            if hit_rate < 0.05 || seq_rate > 0.85 {
                self.low_hit_streak += 1;
                if self.low_hit_streak >= 2 {
                    self.bypass_active = true;
                    self.bypass_epochs = 0;
                    self.low_hit_streak = 0;
                }
            } else {
                self.low_hit_streak = 0;
            }
        } else {
            self.bypass_epochs += 1;
            // Re-probe every 16 epochs or when sequentiality drops sharply
            if self.bypass_epochs >= 16 || seq_rate < 0.40 {
                self.bypass_active = false;
                self.bypass_epochs = 0;
            }
        }

        self.epoch_ops = 0;
        self.epoch_hits = 0;
        self.epoch_seq = 0;
    }
}

impl CachePolicy for AdaptiveCache {
    fn access(&mut self, key: u64, is_prefetch: bool) -> bool {
        self.epoch_ops += 1;
        if let Some(prev) = self.last_block {
            if key == prev.wrapping_add(1) {
                self.epoch_seq += 1;
            }
        }
        self.last_block = Some(key);

        let hit = if self.bypass_active {
            false
        } else {
            self.inner.access(key, is_prefetch)
        };
        if hit {
            self.epoch_hits += 1;
        }
        self.maybe_adapt();
        hit
    }

    fn invalidate(&mut self, key: u64) {
        self.inner.invalidate(key);
    }

    fn insert_if_admitted(&mut self, key: u64) {
        if !self.bypass_active {
            self.inner.insert_if_admitted(key);
        }
    }

    fn is_bypassed(&self) -> bool {
        self.bypass_active
    }
}

pub fn make_policy(kind: PolicyKind, cap: usize) -> Box<dyn CachePolicy> {
    match kind {
        PolicyKind::Bypass => Box::new(BypassCache),
        PolicyKind::Lru => Box::new(LruCache::new(cap)),
        PolicyKind::ScanAwareLru => Box::new(ScanAwareLru::new(cap)),
        PolicyKind::Lfu => Box::new(LfuCache::new(cap)),
        PolicyKind::TwoTouch => Box::new(TwoTouchCache::new(cap)),
        PolicyKind::WTinyLfu => Box::new(WTinyLfuCache::new(cap)),
        PolicyKind::Adaptive => Box::new(AdaptiveCache::new(cap)),
    }
}
