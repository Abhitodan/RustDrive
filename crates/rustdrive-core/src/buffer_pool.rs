use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// Reusable fixed-size buffer pool eliminating per-I/O heap allocations on the fast path.
pub struct BufferPool {
    buf_size: usize,
    max_buffers: usize,
    pool: Mutex<Vec<Vec<u8>>>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl BufferPool {
    pub fn new(buf_size: usize, max_buffers: usize) -> Self {
        Self {
            buf_size,
            max_buffers,
            pool: Mutex::new(Vec::with_capacity(max_buffers.min(256))),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    pub fn acquire(&self, len: usize) -> Vec<u8> {
        if len <= self.buf_size {
            if let Some(mut v) = self.pool.lock().pop() {
                v.resize(len, 0);
                self.hits.fetch_add(1, Ordering::Relaxed);
                return v;
            }
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        let cap = len.max(self.buf_size);
        let mut v = Vec::with_capacity(cap);
        v.resize(len, 0);
        v
    }

    pub fn release(&self, mut buf: Vec<u8>) {
        if buf.capacity() >= self.buf_size && buf.capacity() <= self.buf_size * 2 {
            let mut guard = self.pool.lock();
            if guard.len() < self.max_buffers {
                buf.clear();
                guard.push(buf);
            }
        }
    }

    pub fn pooled_bytes(&self) -> usize {
        self.pool.lock().len() * self.buf_size
    }

    pub fn stats(&self) -> (u64, u64) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
        )
    }
}
