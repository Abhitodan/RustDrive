use rand::Rng;
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use rustdrive_core::embedded::AlignedBuf;
use rustdrive_core::iocp::IocpBackend;
use rustdrive_core::ioring::Win11IoRing;
use rustdrive_core::singularity::SingularityEngine;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::FlushFileBuffers;

fn win32_direct_read(h: HANDLE, buf: &mut [u8], off: u64) {
    let _ = IocpBackend::read_at(h, buf, off);
}

fn win32_direct_write(h: HANDLE, buf: &[u8], off: u64) {
    let _ = IocpBackend::write_at(h, buf, off);
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let data_path = std::path::PathBuf::from(r"c:\Abhitodan\RustDrive\singularity_rw_bench.dat");
    let wal_path = std::path::PathBuf::from(r"c:\Abhitodan\RustDrive\singularity_rw_wal.log");
    let _ = std::fs::remove_file(&data_path);
    let _ = std::fs::remove_file(&wal_path);

    let file_mb = 256usize;
    let file_bytes = file_mb * 1024 * 1024;
    let eng = Arc::new(SingularityEngine::open(&data_path, Some(&wal_path), 128, 32)?);

    // Preallocate 256 MiB direct NVMe file
    {
        let mut ring = Win11IoRing::new(64)?;
        let mut chunk = AlignedBuf::new(1024 * 1024);
        for (i, b) in chunk.as_mut_slice().iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        for mb in 0..file_mb {
            let ops = [((mb * 1024 * 1024) as u64, chunk.as_slice())];
            ring.write_batch(eng.raw_handle(), &ops)?;
        }
    }

    println!("==================================================================================");
    println!("  RUSTDRIVE SINGULARITY — REAL-WORLD END-TO-END SCENARIO BENCHMARKS (KIOXIA BG6)");
    println!("==================================================================================\n");

    // -------------------------------------------------------------------------
    // SCENARIO 1: GAMING — Open-World Texture/Mesh Streaming (128 KB Cold) + Hot Shader/UI (4 KB Warm)
    // -------------------------------------------------------------------------
    {
        let threads = 4usize;
        let batch_sz = 16usize;
        let batches_per_t = 200usize;
        let total_128k = (file_bytes / (128 * 1024)) as u64;

        // Baseline: Standard Win32 ReadFile (4T, 128 KB)
        let t0 = Instant::now();
        let mut hs = Vec::new();
        for tid in 0..threads {
            let h = eng.raw_handle().0 as usize;
            hs.push(std::thread::spawn(move || {
                let handle = HANDLE(h as *mut _);
                let mut ab = AlignedBuf::new(128 * 1024);
                let mut pos = (tid as u64 * 128) % total_128k;
                for _ in 0..(batches_per_t * batch_sz) {
                    win32_direct_read(handle, ab.as_mut_slice(), (pos % total_128k) * 131072);
                    pos += 1;
                }
            }));
        }
        for h in hs { h.join().unwrap(); }
        let std_mb_s = (threads * batches_per_t * batch_sz * 128) as f64 / 1024.0 / t0.elapsed().as_secs_f64();

        // Singularity: Batched Win11 IORing 128 KB streaming
        let t1 = Instant::now();
        let mut hs = Vec::new();
        for tid in 0..threads {
            let e = Arc::clone(&eng);
            hs.push(std::thread::spawn(move || {
                let mut ring = Win11IoRing::new(32).unwrap();
                let mut bufs: Vec<AlignedBuf> = (0..batch_sz).map(|_| AlignedBuf::new(128 * 1024)).collect();
                let mut pos = (tid as u64 * 128) % total_128k;
                for _ in 0..batches_per_t {
                    let mut reqs: Vec<(u64, &mut [u8])> = bufs
                        .iter_mut()
                        .map(|ab| {
                            let off = (pos % total_128k) * 131072;
                            pos += 1;
                            (off, ab.as_mut_slice())
                        })
                        .collect();
                    e.stream_batch(&mut ring, &mut reqs).unwrap();
                }
            }));
        }
        for h in hs { h.join().unwrap(); }
        let sing_mb_s = (threads * batches_per_t * batch_sz * 128) as f64 / 1024.0 / t1.elapsed().as_secs_f64();

        println!("[SCENARIO 1: GAMING — Open-World 128K Texture Streaming (Cold NVMe)]");
        println!("  Standard Win32 Direct ReadFile (4T): {:>8.1} MB/s", std_mb_s);
        println!("  RustDrive Singularity IORing   (4T): {:>8.1} MB/s ({:.2}x speedup)\n", sing_mb_s, sing_mb_s / std_mb_s);
    }

    // -------------------------------------------------------------------------
    // SCENARIO 2: SOFTWARE DEVELOPMENT — Hot Header/Crate Reads + Compressible Build Artifacts
    // -------------------------------------------------------------------------
    {
        let mut ring = Win11IoRing::new(64)?;
        let mut read_buf = AlignedBuf::new(4096);
        // Pre-warm 4 MiB of hot source/header blocks
        for b in 0..1024u64 {
            let _ = eng.read_page(&mut ring, b * 4096, 4096, &mut read_buf)?;
        }
        // Build artifact (128 KB compressible object/JSON payload)
        let mut artifact = AlignedBuf::new(128 * 1024);
        let pattern = b"{\"crate\":\"rustdrive\",\"symbol\":\"s3_fifo_lookup\",\"opt\":3,\"target\":\"x86_64\"}\n";
        for (i, b) in artifact.as_mut_slice().iter_mut().enumerate() {
            *b = pattern[i % pattern.len()];
        }

        let mut rng = ChaCha8Rng::seed_from_u64(42);
        let n_reads = 20_000usize;
        let n_artifacts = 400usize; // 50 MiB of build artifacts

        // Baseline: Win32 Direct Read + Raw Write
        let t0 = Instant::now();
        for _ in 0..n_reads {
            let b = rng.random_range(0..1024u64);
            win32_direct_read(eng.raw_handle(), read_buf.as_mut_slice(), b * 4096);
        }
        for k in 0..n_artifacts {
            win32_direct_write(eng.raw_handle(), artifact.as_slice(), ((k % 512) * 131072) as u64);
        }
        let std_ms = t0.elapsed().as_secs_f64() * 1000.0;

        // Singularity: S3-FIFO hot reads + Entropy-Gated LZ4 artifact writes
        let mut rng2 = ChaCha8Rng::seed_from_u64(42);
        let p_before = eng.phys_write_bytes.load(Ordering::Relaxed);
        let t1 = Instant::now();
        for _ in 0..n_reads {
            let b = rng2.random_range(0..1024u64);
            let _ = eng.read_page(&mut ring, b * 4096, 4096, &mut read_buf)?;
        }
        for k in 0..n_artifacts {
            let _ = eng.write_large_extent_adaptive(&mut ring, ((k % 512) * 131072) as u64, &artifact, 128 * 1024)?;
        }
        let sing_ms = t1.elapsed().as_secs_f64() * 1000.0;
        let p_written_mb = (eng.phys_write_bytes.load(Ordering::Relaxed) - p_before) as f64 / 1048576.0;

        println!("[SCENARIO 2: SOFTWARE DEV — 20K Hot Header Reads + 50 MiB Build Artifacts]");
        println!("  Standard Win32 Direct : {:>8.1} ms | Phys Written: 50.0 MiB", std_ms);
        println!("  RustDrive Singularity : {:>8.1} ms ({:.1}x faster) | Phys Written: {:.1} MiB ({:.0}% wear saved)\n",
            sing_ms, std_ms / sing_ms, p_written_mb, (1.0 - p_written_mb / 50.0) * 100.0);
    }

    // -------------------------------------------------------------------------
    // SCENARIO 3: BULK STORAGE — Compressible Logs/Backups vs. Incompressible Media (MP4/ZIP)
    // -------------------------------------------------------------------------
    {
        let mut ring = Win11IoRing::new(64)?;
        let n_extents = 1024usize; // 128 MiB each test

        // 3A. Compressible (JSON/Log/VM backup)
        let mut comp_buf = AlignedBuf::new(128 * 1024);
        let pat = b"2026-12-20T20:45:00Z INFO rustdrive::wal commit seq=1049281 crc32=0x9A8F12C0 status=OK\n";
        for (i, b) in comp_buf.as_mut_slice().iter_mut().enumerate() {
            *b = pat[i % pat.len()];
        }
        let t0 = Instant::now();
        for k in 0..n_extents {
            win32_direct_write(eng.raw_handle(), comp_buf.as_slice(), ((k % 1024) * 131072) as u64);
        }
        let std_comp_mb_s = 128.0 / t0.elapsed().as_secs_f64();

        let p0 = eng.phys_write_bytes.load(Ordering::Relaxed);
        let t1 = Instant::now();
        for k in 0..n_extents {
            let _ = eng.write_large_extent_adaptive(&mut ring, ((k % 1024) * 131072) as u64, &comp_buf, 128 * 1024)?;
        }
        let sing_comp_mb_s = 128.0 / t1.elapsed().as_secs_f64();
        let phys_comp_mb = (eng.phys_write_bytes.load(Ordering::Relaxed) - p0) as f64 / 1048576.0;

        // 3B. Incompressible (Random/Encrypted/MP4 media — tests auto-bypass!)
        let mut incomp_buf = AlignedBuf::new(128 * 1024);
        let mut rng = ChaCha8Rng::seed_from_u64(999);
        rng.fill(incomp_buf.as_mut_slice());

        let t2 = Instant::now();
        for k in 0..n_extents {
            win32_direct_write(eng.raw_handle(), incomp_buf.as_slice(), ((k % 1024) * 131072) as u64);
        }
        let std_incomp_mb_s = 128.0 / t2.elapsed().as_secs_f64();

        let t3 = Instant::now();
        for k in 0..n_extents {
            let _ = eng.write_large_extent_adaptive(&mut ring, ((k % 1024) * 131072) as u64, &incomp_buf, 128 * 1024)?;
        }
        let sing_incomp_mb_s = 128.0 / t3.elapsed().as_secs_f64();

        println!("[SCENARIO 3: BULK STORAGE — 128 MiB Compressible Logs vs. 128 MiB Incompressible MP4]");
        println!("  Compressible   | Win32: {:>7.1} MB/s (128 MiB phys) | Singularity: {:>7.1} MB/s ({:.1} MiB phys, {:.2}x)",
            std_comp_mb_s, sing_comp_mb_s, phys_comp_mb, sing_comp_mb_s / std_comp_mb_s);
        println!("  Incompressible | Win32: {:>7.1} MB/s                | Singularity: {:>7.1} MB/s (auto-bypass {:.2}x)\n",
            std_incomp_mb_s, sing_incomp_mb_s, sing_incomp_mb_s / std_incomp_mb_s);
    }

    // -------------------------------------------------------------------------
    // SCENARIO 4: MSSQL / OLTP DATABASE — 8 KB Data Pages + Checkpoint + Sync WAL Commits
    // -------------------------------------------------------------------------
    {
        let mut ring = Win11IoRing::new(64)?;
        let mut page_buf = AlignedBuf::new(8192);
        let hot_pages = 2048u64; // 16 MiB hot index/data pages (8 KB each)
        for p in 0..hot_pages {
            let _ = eng.read_page(&mut ring, p * 8192, 8192, &mut page_buf)?;
        }
        let page_payload = [0x53u8; 8192];
        let ops = 25_000usize; // 70% 8KB reads, 30% 8KB writes + checkpoint flush

        // Baseline: Win32 Direct 8 KB OLTP
        let mut rng = ChaCha8Rng::seed_from_u64(1433);
        let t0 = Instant::now();
        for _ in 0..ops {
            let p = rng.random_range(0..hot_pages);
            if rng.random::<f64>() < 0.70 {
                win32_direct_read(eng.raw_handle(), page_buf.as_mut_slice(), p * 8192);
            } else {
                win32_direct_write(eng.raw_handle(), &page_payload, p * 8192);
            }
        }
        unsafe { let _ = FlushFileBuffers(eng.raw_handle()); }
        let std_sec = t0.elapsed().as_secs_f64();
        let std_tps = ops as f64 / std_sec;

        // Singularity: 8 KB S3-FIFO + WriteCoalescer + Durable Checkpoint Flush
        let mut rng2 = ChaCha8Rng::seed_from_u64(1433);
        let p_before = eng.phys_write_bytes.load(Ordering::Relaxed);
        let t1 = Instant::now();
        for _ in 0..ops {
            let p = rng2.random_range(0..hot_pages);
            if rng2.random::<f64>() < 0.70 {
                let _ = eng.read_page(&mut ring, p * 8192, 8192, &mut page_buf)?;
            } else {
                eng.write_page(&mut ring, p * 8192, &page_payload)?;
            }
        }
        eng.flush_coalesced(&mut ring, true)?;
        let sing_sec = t1.elapsed().as_secs_f64();
        let sing_tps = ops as f64 / sing_sec;
        let phys_wr_mb = (eng.phys_write_bytes.load(Ordering::Relaxed) - p_before) as f64 / 1048576.0;

        // Honest Sync WAL Transaction Commit Check (500 strict fsync commits)
        let t_wal = Instant::now();
        for seq in 0..500u64 {
            eng.sync_wal_commit(seq * 4096, &[0xCC; 512])?;
        }
        let wal_lat_us = (t_wal.elapsed().as_secs_f64() * 1e6) / 500.0;

        println!("[SCENARIO 4: MSSQL / OLTP — 8 KB Data Pages (70R/30W + Durable Checkpoint) + Sync WAL]");
        println!("  Win32 Direct 8KB OLTP  : {:>9.0} ops/sec ({:.1} ms total)", std_tps, std_sec * 1000.0);
        println!("  Singularity 8KB OLTP   : {:>9.0} ops/sec ({:.1} ms total, {:.1}x faster) | Checkpoint Phys={:.1} MiB",
            sing_tps, sing_sec * 1000.0, sing_tps / std_tps, phys_wr_mb);
        println!("  Strict Sync WAL Commit : {:.1} us/commit ({:.0} fsync TPS — physics-bound by NVMe FlushFileBuffers)",
            wal_lat_us, 1e6 / wal_lat_us);
    }

    drop(eng);
    let _ = std::fs::remove_file(&data_path);
    let _ = std::fs::remove_file(&wal_path);
    Ok(())
}
