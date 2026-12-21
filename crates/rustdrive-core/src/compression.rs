use std::sync::atomic::{AtomicU64, Ordering};

/// Optional LZ4 compressor with automatic bypass for small (<64 KiB) or incompressible payloads
/// (directly calibrated from Phase 2 falsification results).
pub struct AdaptiveCompressor {
    min_size_bytes: usize,
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
    bypasses: AtomicU64,
}

impl AdaptiveCompressor {
    pub fn new() -> Self {
        Self {
            min_size_bytes: 64 * 1024,
            bytes_in: AtomicU64::new(0),
            bytes_out: AtomicU64::new(0),
            bypasses: AtomicU64::new(0),
        }
    }

    /// Returns `Some(compressed)` only if payload >= 64 KiB and achieves >= 15% savings;
    /// otherwise returns `None` (automatic bypass).
    pub fn try_compress(&self, input: &[u8]) -> Option<Vec<u8>> {
        if input.len() < self.min_size_bytes {
            self.bypasses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let compressed = lz4_flex::compress_prepend_size(input);
        if (compressed.len() as f64) <= (input.len() as f64) * 0.85 {
            self.bytes_in
                .fetch_add(input.len() as u64, Ordering::Relaxed);
            self.bytes_out
                .fetch_add(compressed.len() as u64, Ordering::Relaxed);
            Some(compressed)
        } else {
            self.bypasses.fetch_add(1, Ordering::Relaxed);
            None
        }
    }

    pub fn decompress(&self, input: &[u8]) -> Result<Vec<u8>, lz4_flex::block::DecompressError> {
        lz4_flex::decompress_size_prepended(input)
    }

    pub fn stats(&self) -> (u64, u64, u64) {
        (
            self.bytes_in.load(Ordering::Relaxed),
            self.bytes_out.load(Ordering::Relaxed),
            self.bypasses.load(Ordering::Relaxed),
        )
    }
}

impl Default for AdaptiveCompressor {
    fn default() -> Self {
        Self::new()
    }
}
