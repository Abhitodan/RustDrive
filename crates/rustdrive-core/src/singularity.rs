use crate::cache::{BlockKey, ShardedReadCache};
use crate::compression::AdaptiveCompressor;
use crate::embedded::AlignedBuf;
use crate::integrity::{CrashSafeWal, WalOp};
use crate::ioring::Win11IoRing;
use crate::policy::AdaptivePolicyEngine;
use crate::write_coalesce::WriteCoalescer;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use windows::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FlushFileBuffers, OPEN_ALWAYS,
};
use windows::core::PCWSTR;

/// Fast 4 KiB entropy/compressibility probe (< 2 us):
/// Samples the first 4 KiB of a >= 64 KiB payload; bypasses full LZ4 if incompressible.
#[inline]
pub fn quick_compressible_probe(data: &[u8]) -> bool {
    if data.len() < 64 * 1024 {
        return false;
    }
    let sample = &data[..4096];
    let c = lz4_flex::compress(sample);
    c.len() <= (sample.len() * 82) / 100
}

/// RustDrive Singularity Engine:
/// Unifies 64-shard O(1) S3-FIFO Read Cache, 16-shard O(log K) WriteCoalescer,
/// Entropy-Gated >=64 KiB LZ4 Write Compression, Crash-Safe CRC32C WAL,
/// Adaptive Policy Engine, and Native Windows 11 IORing (FILE_FLAG_NO_BUFFERING).
pub struct SingularityEngine {
    handle: HANDLE,
    file_id: u64,
    pub cache: Arc<ShardedReadCache>,
    pub coalescer: Arc<WriteCoalescer>,
    pub compressor: Arc<AdaptiveCompressor>,
    pub policy: Arc<AdaptivePolicyEngine>,
    pub wal: Option<Arc<CrashSafeWal>>,
    pub logical_read_bytes: AtomicU64,
    pub logical_write_bytes: AtomicU64,
    pub phys_read_bytes: AtomicU64,
    pub phys_write_bytes: AtomicU64,
    pub compressed_extents: AtomicU64,
    pub bypassed_incompressible: AtomicU64,
}

unsafe impl Send for SingularityEngine {}
unsafe impl Sync for SingularityEngine {}

impl SingularityEngine {
    pub fn open(
        path: impl AsRef<Path>,
        wal_path: Option<&Path>,
        cache_mb: usize,
        dirty_mb: usize,
    ) -> std::io::Result<Self> {
        let wide: Vec<u16> = path
            .as_ref()
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_ALWAYS,
                FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED,
                None,
            )
            .map_err(|e| std::io::Error::other(format!("CreateFileW failed: {e}")))?
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        let wal = if let Some(wp) = wal_path {
            let w = CrashSafeWal::open(wp)?;
            let _ = w.recover()?;
            Some(Arc::new(w))
        } else {
            None
        };

        Ok(Self {
            handle,
            file_id: 1,
            cache: Arc::new(ShardedReadCache::new(cache_mb * 1024 * 1024, 4096, true)),
            coalescer: Arc::new(WriteCoalescer::new(dirty_mb * 1024 * 1024)),
            compressor: Arc::new(AdaptiveCompressor::new()),
            policy: Arc::new(AdaptivePolicyEngine::new()),
            wal,
            logical_read_bytes: AtomicU64::new(0),
            logical_write_bytes: AtomicU64::new(0),
            phys_read_bytes: AtomicU64::new(0),
            phys_write_bytes: AtomicU64::new(0),
            compressed_extents: AtomicU64::new(0),
            bypassed_incompressible: AtomicU64::new(0),
        })
    }

    pub fn raw_handle(&self) -> HANDLE {
        self.handle
    }

    /// Reads an aligned page (4 KiB or 8 KiB SQL page) through 64-shard S3-FIFO + Win11 IORing.
    pub fn read_page(
        &self,
        ring: &mut Win11IoRing,
        offset: u64,
        page_bytes: usize,
        out: &mut AlignedBuf,
    ) -> std::io::Result<bool> {
        let key = BlockKey {
            file_id: self.file_id,
            block_idx: offset / page_bytes as u64,
        };
        self.logical_read_bytes
            .fetch_add(page_bytes as u64, Ordering::Relaxed);

        if let Some(hit) = self.cache.get(key) {
            if hit.len() >= page_bytes {
                out.as_mut_slice()[..page_bytes].copy_from_slice(&hit[..page_bytes]);
                return Ok(true);
            }
        }
        let mut req = [(offset, &mut out.as_mut_slice()[..page_bytes])];
        let got = ring.read_batch(self.handle, &mut req)?;
        self.phys_read_bytes.fetch_add(got, Ordering::Relaxed);
        let arc: Arc<[u8]> = out.as_slice()[..page_bytes].into();
        self.cache.put(key, arc);
        Ok(false)
    }

    /// Batched direct NVMe read via Win11 IORing (Gaming asset streaming / Cold scans).
    pub fn stream_batch(
        &self,
        ring: &mut Win11IoRing,
        ops: &mut [(u64, &mut [u8])],
    ) -> std::io::Result<u64> {
        let got = ring.read_batch(self.handle, ops)?;
        self.logical_read_bytes.fetch_add(got, Ordering::Relaxed);
        self.phys_read_bytes.fetch_add(got, Ordering::Relaxed);
        Ok(got)
    }

    /// Coalesced page write (MSSQL 8 KiB pages / Dev build outputs).
    pub fn write_page(
        &self,
        ring: &mut Win11IoRing,
        offset: u64,
        data: &[u8],
    ) -> std::io::Result<()> {
        self.logical_write_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        self.cache.invalidate_range(self.file_id, offset, data.len());
        if self.coalescer.stage_write(self.file_id, offset, data) {
            self.flush_coalesced(ring, false)?;
        }
        Ok(())
    }

    /// Entropy-gated large-extent write (>= 64 KiB):
    /// Probes compressibility in <2 us; compresses compressible data to beat the BG6 709 MB/s TLC cliff,
    /// and auto-bypasses incompressible media (MP4/ZIP/encrypted) with ~0% overhead.
    pub fn write_large_extent_adaptive(
        &self,
        ring: &mut Win11IoRing,
        offset: u64,
        aligned_raw: &AlignedBuf,
        raw_len: usize,
    ) -> std::io::Result<usize> {
        self.logical_write_bytes
            .fetch_add(raw_len as u64, Ordering::Relaxed);

        if quick_compressible_probe(&aligned_raw.as_slice()[..raw_len]) {
            if let Some(comp) = self
                .compressor
                .try_compress(&aligned_raw.as_slice()[..raw_len])
            {
                let phys_len = (comp.len() + 4095) & !4095;
                let mut staged = AlignedBuf::new(phys_len);
                staged.as_mut_slice()[..comp.len()].copy_from_slice(&comp);
                let ops = [(offset, &staged.as_slice()[..phys_len])];
                let wrote = ring.write_batch(self.handle, &ops)?;
                self.phys_write_bytes.fetch_add(wrote, Ordering::Relaxed);
                self.compressed_extents.fetch_add(1, Ordering::Relaxed);
                return Ok(phys_len);
            }
        }

        // Auto-bypass for incompressible payload: write raw directly via IORing
        self.bypassed_incompressible.fetch_add(1, Ordering::Relaxed);
        let ops = [(offset, &aligned_raw.as_slice()[..raw_len])];
        let wrote = ring.write_batch(self.handle, &ops)?;
        self.phys_write_bytes.fetch_add(wrote, Ordering::Relaxed);
        Ok(raw_len)
    }

    /// Drains coalesced writes in merged 128 KiB IORing batches + optional WAL & FlushFileBuffers.
    pub fn flush_coalesced(
        &self,
        ring: &mut Win11IoRing,
        durable_sync: bool,
    ) -> std::io::Result<()> {
        let batches = self.coalescer.drain_file(self.file_id, true);
        if !batches.is_empty() {
            let mut aligned_bufs: Vec<(u64, AlignedBuf)> = Vec::with_capacity(batches.len());
            for (off, data) in batches {
                let mut ab = AlignedBuf::new(data.len());
                ab.as_mut_slice()[..data.len()].copy_from_slice(&data);
                aligned_bufs.push((off, ab));
            }
            let refs: Vec<(u64, &[u8])> = aligned_bufs
                .iter()
                .map(|(off, ab)| (*off, ab.as_slice()))
                .collect();
            let wrote = ring.write_batch(self.handle, &refs)?;
            self.phys_write_bytes.fetch_add(wrote, Ordering::Relaxed);
        }
        if durable_sync {
            if let Some(ref w) = self.wal {
                let _ = w.append(WalOp::Checkpoint, self.file_id, &[], true);
            }
            unsafe {
                FlushFileBuffers(self.handle)
                    .map_err(|e| std::io::Error::other(format!("FlushFileBuffers: {e}")))?;
            }
        }
        Ok(())
    }

    pub fn sync_wal_commit(&self, offset: u64, payload: &[u8]) -> std::io::Result<u64> {
        if let Some(ref w) = self.wal {
            w.append(WalOp::WriteCommit, offset, payload, true)
        } else {
            Ok(0)
        }
    }
}

impl Drop for SingularityEngine {
    fn drop(&mut self) {
        if !self.handle.is_invalid() && !self.handle.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}
