use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const WAL_MAGIC: u32 = 0x5244_574C; // "RDWL"
const HEADER_SIZE: usize = 32; // magic(4) + seq(8) + op(1) + pad(3) + offset(8) + len(4) + crc32(4)

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum WalOp {
    WriteCommit = 1,
    Truncate = 2,
    Checkpoint = 3,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalRecord {
    pub seq: u64,
    pub op: WalOp,
    pub offset: u64,
    pub payload: Vec<u8>,
    pub crc32: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegrityStatus {
    pub wal_enabled: bool,
    pub wal_records_committed: u64,
    pub wal_checkpoints: u64,
    pub checksums_verified: u64,
    pub checksum_failures: u64,
    pub recovered_records: u64,
    pub torn_tail_discarded: u64,
    pub healthy: bool,
}

/// Phase 6: Crash-consistent metadata & write-ahead journal with CRC32C checksums.
/// Every record is self-framing and checksummed; torn writes at EOF are cleanly discarded on recovery.
pub struct CrashSafeWal {
    path: PathBuf,
    file: Mutex<File>,
    seq: AtomicU64,
    committed: AtomicU64,
    checkpoints: AtomicU64,
    checksums_verified: AtomicU64,
    checksum_failures: AtomicU64,
    recovered_records: AtomicU64,
    torn_tail_discarded: AtomicU64,
}

impl CrashSafeWal {
    pub fn open(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let p = path.as_ref().to_path_buf();
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&p)?;
        Ok(Self {
            path: p,
            file: Mutex::new(file),
            seq: AtomicU64::new(0),
            committed: AtomicU64::new(0),
            checkpoints: AtomicU64::new(0),
            checksums_verified: AtomicU64::new(0),
            checksum_failures: AtomicU64::new(0),
            recovered_records: AtomicU64::new(0),
            torn_tail_discarded: AtomicU64::new(0),
        })
    }

    pub fn compute_crc32(seq: u64, op: u8, offset: u64, payload: &[u8]) -> u32 {
        let mut h = crc32fast::Hasher::new();
        h.update(&seq.to_le_bytes());
        h.update(&[op]);
        h.update(&offset.to_le_bytes());
        h.update(&(payload.len() as u32).to_le_bytes());
        h.update(payload);
        h.finalize()
    }

    /// Appends a checksummed WAL record and optionally fsyncs to persistent NVMe storage.
    pub fn append(&self, op: WalOp, offset: u64, payload: &[u8], durable_sync: bool) -> std::io::Result<u64> {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let crc = Self::compute_crc32(seq, op as u8, offset, payload);

        let mut hdr = [0u8; HEADER_SIZE];
        hdr[0..4].copy_from_slice(&WAL_MAGIC.to_le_bytes());
        hdr[4..12].copy_from_slice(&seq.to_le_bytes());
        hdr[12] = op as u8;
        hdr[16..24].copy_from_slice(&offset.to_le_bytes());
        hdr[24..28].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        hdr[28..32].copy_from_slice(&crc.to_le_bytes());

        let mut f = self.file.lock();
        f.seek(SeekFrom::End(0))?;
        f.write_all(&hdr)?;
        if !payload.is_empty() {
            f.write_all(payload)?;
        }
        if durable_sync {
            f.sync_data()?;
        }
        self.committed.fetch_add(1, Ordering::Relaxed);
        if op == WalOp::Checkpoint {
            self.checkpoints.fetch_add(1, Ordering::Relaxed);
        }
        Ok(seq)
    }

    /// Replays all valid checksummed records from the WAL, truncating any torn/corrupt tail
    /// left by a forced process kill or power loss.
    pub fn recover(&self) -> std::io::Result<Vec<WalRecord>> {
        let mut f = self.file.lock();
        f.seek(SeekFrom::Start(0))?;
        let mut records = Vec::new();
        let mut valid_pos = 0u64;
        let mut max_seq = 0u64;
        let mut torn = 0u64;

        loop {
            let mut hdr = [0u8; HEADER_SIZE];
            match f.read_exact(&mut hdr) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    let cur = f.stream_position()?;
                    if cur > valid_pos {
                        torn += 1;
                    }
                    break;
                }
                Err(e) => return Err(e),
            }

            let magic = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
            if magic != WAL_MAGIC {
                torn += 1;
                self.checksum_failures.fetch_add(1, Ordering::Relaxed);
                break;
            }
            let seq = u64::from_le_bytes(hdr[4..12].try_into().unwrap());
            let op_byte = hdr[12];
            let op = match op_byte {
                1 => WalOp::WriteCommit,
                2 => WalOp::Truncate,
                3 => WalOp::Checkpoint,
                _ => {
                    torn += 1;
                    self.checksum_failures.fetch_add(1, Ordering::Relaxed);
                    break;
                }
            };
            let offset = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
            let len = u32::from_le_bytes(hdr[24..28].try_into().unwrap()) as usize;
            let stored_crc = u32::from_le_bytes(hdr[28..32].try_into().unwrap());

            if len > 16 * 1024 * 1024 {
                torn += 1;
                self.checksum_failures.fetch_add(1, Ordering::Relaxed);
                break;
            }

            let mut payload = vec![0u8; len];
            if f.read_exact(&mut payload).is_err() {
                torn += 1;
                break;
            }

            let calc_crc = Self::compute_crc32(seq, op_byte, offset, &payload);
            if calc_crc != stored_crc {
                torn += 1;
                self.checksum_failures.fetch_add(1, Ordering::Relaxed);
                break;
            }

            self.checksums_verified.fetch_add(1, Ordering::Relaxed);
            max_seq = max_seq.max(seq);
            valid_pos += (HEADER_SIZE + len) as u64;
            records.push(WalRecord {
                seq,
                op,
                offset,
                payload,
                crc32: stored_crc,
            });
        }

        // Truncate any torn tail so subsequent appends stay clean
        if torn > 0 {
            f.set_len(valid_pos)?;
            f.sync_all()?;
            self.torn_tail_discarded.fetch_add(torn, Ordering::Relaxed);
        }
        self.seq.store(max_seq, Ordering::SeqCst);
        self.recovered_records
            .store(records.len() as u64, Ordering::Relaxed);
        Ok(records)
    }

    /// Truncates the WAL after all dirty data is durably flushed to backing files.
    pub fn checkpoint_and_truncate(&self) -> std::io::Result<()> {
        let mut f = self.file.lock();
        f.set_len(0)?;
        f.seek(SeekFrom::Start(0))?;
        f.sync_all()?;
        self.checkpoints.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    pub fn verify_block_crc(data: &[u8], expected_crc: u32) -> bool {
        crc32fast::hash(data) == expected_crc
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn status(&self) -> IntegrityStatus {
        let failures = self.checksum_failures.load(Ordering::Relaxed);
        IntegrityStatus {
            wal_enabled: true,
            wal_records_committed: self.committed.load(Ordering::Relaxed),
            wal_checkpoints: self.checkpoints.load(Ordering::Relaxed),
            checksums_verified: self.checksums_verified.load(Ordering::Relaxed),
            checksum_failures: failures,
            recovered_records: self.recovered_records.load(Ordering::Relaxed),
            torn_tail_discarded: self.torn_tail_discarded.load(Ordering::Relaxed),
            healthy: failures == 0,
        }
    }
}
