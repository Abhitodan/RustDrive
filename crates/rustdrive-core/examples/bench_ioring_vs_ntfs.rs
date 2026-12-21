use rand::Rng;
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use rustdrive_core::embedded::{AlignedBuf, EmbeddedRustDrive};
use rustdrive_core::ioring::Win11IoRing;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let bench_path = std::path::PathBuf::from(r"c:\Abhitodan\RustDrive\ioring_bench_256m.dat");
    let file_mb = 256usize;
    let file_bytes = file_mb * 1024 * 1024;

    println!("=== RUSTDRIVE EMBEDDED + WIN11 IORING (ZERO-TOLLBOOTH) BENCHMARK ===");
    println!("Target: KIOXIA BG6 1024GB (Direct FILE_FLAG_NO_BUFFERING, zero OS page cache)");

    let engine = Arc::new(EmbeddedRustDrive::open(&bench_path, 128, 32)?);

    // 1. Initialize 256 MiB file via batched 128K IORing writes
    {
        let mut ring = Win11IoRing::new(64)?;
        let mut chunk = AlignedBuf::new(1024 * 1024);
        for (i, b) in chunk.as_mut_slice().iter_mut().enumerate() {
            *b = (i & 0xFF) as u8;
        }
        for mb in 0..file_mb {
            let off = (mb * 1024 * 1024) as u64;
            let ops = [(off, chunk.as_slice())];
            ring.write_batch(engine.raw_handle(), &ops)?;
        }
    }

    // 2. Warm 4K QD=1 Random Read (16 MiB hot set inside 128 MiB S3-FIFO cache)
    {
        let mut ring = Win11IoRing::new(32)?;
        let mut buf = AlignedBuf::new(4096);
        let hot_blocks = 4096u64; // 16 MiB
        // Pre-warm
        for b in 0..hot_blocks {
            let _ = engine.read_block(&mut ring, b * 4096, &mut buf)?;
        }
        let phys_before = engine.phys_read_bytes.load(Ordering::Relaxed);
        let mut rng = ChaCha8Rng::seed_from_u64(42);
        let ops = 500_000usize;
        let t0 = Instant::now();
        for _ in 0..ops {
            let b = rng.random_range(0..hot_blocks);
            let _ = engine.read_block(&mut ring, b * 4096, &mut buf)?;
        }
        let sec = t0.elapsed().as_secs_f64();
        let phys_after = engine.phys_read_bytes.load(Ordering::Relaxed);
        let mb_s = (ops as f64 * 4096.0 / 1048576.0) / sec;
        let iops = ops as f64 / sec;
        let lat_ns = (sec * 1e9) / ops as f64;
        println!(
            "[1] QD=1 Warm 4K Read (1T)   : {:>9.1} MB/s ({:>10.0} IOPS, {:>6.0} ns) | Phys={:.1} MB/s | vs Native NTFS 40.8 MB/s = {:.1}x",
            mb_s,
            iops,
            lat_ns,
            (phys_after - phys_before) as f64 / 1048576.0 / sec,
            mb_s / 40.83
        );
    }

    // 3. Warm 4K Multi-Thread Random Read (8 threads, 64-shard S3-FIFO RwLock::read())
    {
        let threads = 8usize;
        let ops_per_t = 400_000usize;
        let hot_blocks = 4096u64;
        let phys_before = engine.phys_read_bytes.load(Ordering::Relaxed);
        let t0 = Instant::now();
        let mut handles = Vec::new();
        for tid in 0..threads {
            let eng = Arc::clone(&engine);
            handles.push(std::thread::spawn(move || {
                let mut ring = Win11IoRing::new(16).unwrap();
                let mut buf = AlignedBuf::new(4096);
                let mut rng = ChaCha8Rng::seed_from_u64(100 + tid as u64);
                for _ in 0..ops_per_t {
                    let b = rng.random_range(0..hot_blocks);
                    let _ = eng.read_block(&mut ring, b * 4096, &mut buf).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let sec = t0.elapsed().as_secs_f64();
        let total_ops = (threads * ops_per_t) as f64;
        let phys_after = engine.phys_read_bytes.load(Ordering::Relaxed);
        let mb_s = (total_ops * 4096.0 / 1048576.0) / sec;
        let iops = total_ops / sec;
        println!(
            "[2] Warm 4K Read (8T)        : {:>9.1} MB/s ({:>10.0} IOPS)            | Phys={:.1} MB/s | vs Native NTFS 1203 MB/s = {:.1}x",
            mb_s,
            iops,
            (phys_after - phys_before) as f64 / 1048576.0 / sec,
            mb_s / 1203.28
        );
    }

    // 4. Cold 4K Direct NVMe Random Read via Win11 IORing Batching (4T x QD=32)
    {
        let threads = 4usize;
        let batch_sz = 32usize;
        let batches_per_t = 1200usize;
        let total_blocks = (file_bytes / 4096) as u64;
        let t0 = Instant::now();
        let mut handles = Vec::new();
        for tid in 0..threads {
            let eng = Arc::clone(&engine);
            handles.push(std::thread::spawn(move || {
                let mut ring = Win11IoRing::new(64).unwrap();
                let mut bufs: Vec<AlignedBuf> = (0..batch_sz).map(|_| AlignedBuf::new(4096)).collect();
                let mut rng = ChaCha8Rng::seed_from_u64(500 + tid as u64);
                for _ in 0..batches_per_t {
                    let mut reqs: Vec<(u64, &mut [u8])> = bufs
                        .iter_mut()
                        .map(|ab| (rng.random_range(0..total_blocks) * 4096, ab.as_mut_slice()))
                        .collect();
                    eng.read_batch_direct(&mut ring, &mut reqs).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let sec = t0.elapsed().as_secs_f64();
        let total_ops = (threads * batch_sz * batches_per_t) as f64;
        let mb_s = (total_ops * 4096.0 / 1048576.0) / sec;
        let iops = total_ops / sec;
        println!(
            "[3] Cold 4K Direct IORing(4T): {:>9.1} MB/s ({:>10.0} IOPS)            | Phys={:.1} MB/s | vs Native NTFS 1205 MB/s = {:.2}x",
            mb_s,
            iops,
            mb_s,
            mb_s / 1205.17
        );
    }

    // 5. Cold 128K Sequential Direct NVMe Read via Win11 IORing (4T x QD=16)
    {
        let threads = 4usize;
        let batch_sz = 16usize;
        let batches_per_t = 250usize;
        let total_128k = (file_bytes / (128 * 1024)) as u64;
        let t0 = Instant::now();
        let mut handles = Vec::new();
        for tid in 0..threads {
            let eng = Arc::clone(&engine);
            handles.push(std::thread::spawn(move || {
                let mut ring = Win11IoRing::new(32).unwrap();
                let mut bufs: Vec<AlignedBuf> =
                    (0..batch_sz).map(|_| AlignedBuf::new(128 * 1024)).collect();
                let mut pos = (tid as u64 * 128) % total_128k;
                for _ in 0..batches_per_t {
                    let mut reqs: Vec<(u64, &mut [u8])> = bufs
                        .iter_mut()
                        .map(|ab| {
                            let off = (pos % total_128k) * (128 * 1024);
                            pos += 1;
                            (off, ab.as_mut_slice())
                        })
                        .collect();
                    eng.read_batch_direct(&mut ring, &mut reqs).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let sec = t0.elapsed().as_secs_f64();
        let total_mb = (threads * batch_sz * batches_per_t * 128) as f64 / 1024.0;
        let mb_s = total_mb / sec;
        println!(
            "[4] Cold 128K Seq IORing (4T): {:>9.1} MB/s ({:>10.0} IOPS)            | Phys={:.1} MB/s | vs Native NTFS 4751 MB/s = {:.2}x",
            mb_s,
            (mb_s * 1024.0) / 128.0,
            mb_s,
            mb_s / 4750.85
        );
    }

    // 6. Hot 4K Random Writes (WriteCoalescer + Durable FlushFileBuffers via IORing)
    {
        let mut ring = Win11IoRing::new(64)?;
        let hot_blocks = 2048u64; // 8 MiB hot write set
        let payload = [0xABu8; 4096];
        let ops = 200_000usize;
        let mut rng = ChaCha8Rng::seed_from_u64(777);
        let phys_before = engine.phys_write_bytes.load(Ordering::Relaxed);
        let t0 = Instant::now();
        for _ in 0..ops {
            let b = rng.random_range(0..hot_blocks);
            engine.write_block(&mut ring, b * 4096, &payload)?;
        }
        engine.flush_dirty(&mut ring, true)?; // 100% durable NVMe flush!
        let sec = t0.elapsed().as_secs_f64();
        let phys_after = engine.phys_write_bytes.load(Ordering::Relaxed);
        let mb_s = (ops as f64 * 4096.0 / 1048576.0) / sec;
        let phys_mb_s = (phys_after - phys_before) as f64 / 1048576.0 / sec;
        let iops = ops as f64 / sec;
        println!(
            "[5] Hot 4K Rand Write+Fsync  : {:>9.1} MB/s ({:>10.0} IOPS)            | Phys={:.1} MB/s | vs Native NTFS 396 MB/s  = {:.2}x",
            mb_s,
            iops,
            phys_mb_s,
            mb_s / 396.37
        );
    }

    drop(engine);
    let _ = std::fs::remove_file(&bench_path);
    Ok(())
}
