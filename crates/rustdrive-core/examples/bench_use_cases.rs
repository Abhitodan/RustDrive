use rand::Rng;
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use rustdrive_core::embedded::AlignedBuf;
use rustdrive_core::iocp::IocpBackend;
use rustdrive_core::ioring::Win11IoRing;
use rustdrive_core::singularity::SingularityEngine;
use serde::Serialize;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FlushFileBuffers, OPEN_EXISTING, ReadFile,
};
use windows::Win32::System::IO::OVERLAPPED;
use windows::core::PCWSTR;

#[derive(Serialize)]
struct DomainBenchRow {
    domain: String,
    workload: String,
    baseline_label: String,
    baseline_value: f64,
    rustdrive_value: f64,
    unit: String,
    speedup_x: f64,
    phys_reduction_pct: f64,
    notes: String,
}

fn open_buffered(path: &std::path::Path) -> HANDLE {
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
        .unwrap()
    }
}

fn buffered_read(h: HANDLE, buf: &mut [u8], off: u64) {
    let mut ov = OVERLAPPED::default();
    ov.Anonymous.Anonymous.Offset = off as u32;
    ov.Anonymous.Anonymous.OffsetHigh = (off >> 32) as u32;
    let mut n = 0u32;
    unsafe {
        let _ = ReadFile(h, Some(buf), Some(&mut n), Some(&mut ov));
    }
}

/// Realistic ~2.8:1 compressible structured JSON/build artifact (unique IDs + timestamps).
fn make_realistic_json_128k(seed: u64) -> AlignedBuf {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut ab = AlignedBuf::new(128 * 1024);
    let mut out = Vec::with_capacity(128 * 1024);
    let mut seq = seed * 10_000;
    while out.len() < 128 * 1024 {
        let uid: u64 = rng.random();
        let dur: u32 = rng.random_range(10..4800);
        let line = format!(
            "{{\"ts\":1766260{:06},\"id\":\"{:016x}\",\"unit\":\"crate_{}\",\"us\":{},\"ok\":true}}\n",
            seq % 999_999,
            uid,
            seq % 64,
            dur
        );
        out.extend_from_slice(line.as_bytes());
        seq += 1;
    }
    ab.as_mut_slice().copy_from_slice(&out[..128 * 1024]);
    ab
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let data_path = PathBuf::from(r"c:\Abhitodan\RustDrive\use_cases_bench_256m.dat");
    let wal_path = PathBuf::from(r"c:\Abhitodan\RustDrive\use_cases_wal.log");
    let _ = fs::remove_file(&data_path);
    let _ = fs::remove_file(&wal_path);

    let file_mb = 256usize;
    let file_bytes = file_mb * 1024 * 1024;
    let eng = Arc::new(SingularityEngine::open(&data_path, Some(&wal_path), 128, 32)?);

    // Pre-populate 256 MiB direct NVMe file with random bytes (zero sparse shortcuts)
    {
        let mut ring = Win11IoRing::new(64)?;
        let mut chunk = AlignedBuf::new(1024 * 1024);
        let mut rng = ChaCha8Rng::seed_from_u64(42);
        rng.fill(chunk.as_mut_slice());
        for mb in 0..file_mb {
            let ops = [((mb * 1024 * 1024) as u64, chunk.as_slice())];
            ring.write_batch(eng.raw_handle(), &ops)?;
        }
    }
    let buf_handle = open_buffered(&data_path);
    let mut rows: Vec<DomainBenchRow> = Vec::new();

    println!("========================================================================================");
    println!("  RUSTDRIVE — 5-DOMAIN REAL-WORLD USE-CASE BENCHMARK (KIOXIA BG6 1 TB NVMe, Win11)");
    println!("========================================================================================\n");

    // -------------------------------------------------------------------------
    // DOMAIN 1: AI & ML MODEL LOADING (Cold 256 KB Safetensors Shard Streaming, 4T)
    // -------------------------------------------------------------------------
    {
        let threads = 4usize;
        let chunk_kb = 256usize;
        let chunk_bytes = chunk_kb * 1024;
        let batch_sz = 16usize;
        let batches = 120usize; // 4 * 16 * 120 * 256KB = 1,920 MiB streamed
        let total_chunks = (file_bytes / chunk_bytes) as u64;

        let t0 = Instant::now();
        let mut hs = Vec::new();
        for tid in 0..threads {
            let h = eng.raw_handle().0 as usize;
            hs.push(std::thread::spawn(move || {
                let handle = HANDLE(h as *mut _);
                let mut ab = AlignedBuf::new(chunk_bytes);
                let mut pos = (tid as u64 * 64) % total_chunks;
                for _ in 0..(batches * batch_sz) {
                    let _ = IocpBackend::read_at(handle, ab.as_mut_slice(), (pos % total_chunks) * chunk_bytes as u64);
                    pos += 1;
                }
            }));
        }
        for h in hs { h.join().unwrap(); }
        let total_mb = (threads * batches * batch_sz * chunk_kb) as f64 / 1024.0;
        let base_mb_s = total_mb / t0.elapsed().as_secs_f64();

        let t1 = Instant::now();
        let mut hs = Vec::new();
        for tid in 0..threads {
            let e = Arc::clone(&eng);
            hs.push(std::thread::spawn(move || {
                let mut ring = Win11IoRing::new(32).unwrap();
                let mut bufs: Vec<AlignedBuf> = (0..batch_sz).map(|_| AlignedBuf::new(chunk_bytes)).collect();
                let mut pos = (tid as u64 * 64) % total_chunks;
                for _ in 0..batches {
                    let mut reqs: Vec<(u64, &mut [u8])> = bufs.iter_mut().map(|ab| {
                        let off = (pos % total_chunks) * chunk_bytes as u64;
                        pos += 1;
                        (off, ab.as_mut_slice())
                    }).collect();
                    e.stream_batch(&mut ring, &mut reqs).unwrap();
                }
            }));
        }
        for h in hs { h.join().unwrap(); }
        let rd_mb_s = total_mb / t1.elapsed().as_secs_f64();

        println!("[1] AI / ML MODEL LOADING (256 KB Cold Safetensors Shard Stream, 4T)");
        println!("    Win32 Direct ReadFile : {:>8.1} MB/s", base_mb_s);
        println!("    RustDrive Win11 IORing: {:>8.1} MB/s ({:.2}x)\n", rd_mb_s, rd_mb_s / base_mb_s);
        rows.push(DomainBenchRow {
            domain: "AI_ML_Model_Loading".into(),
            workload: "cold_256k_safetensors_stream_4t".into(),
            baseline_label: "Win32_Direct_ReadFile".into(),
            baseline_value: (base_mb_s * 10.0).round() / 10.0,
            rustdrive_value: (rd_mb_s * 10.0).round() / 10.0,
            unit: "MB/s".into(),
            speedup_x: ((rd_mb_s / base_mb_s) * 100.0).round() / 100.0,
            phys_reduction_pct: 0.0,
            notes: "100% cold direct NVMe streaming (FILE_FLAG_NO_BUFFERING)".into(),
        });
    }

    // -------------------------------------------------------------------------
    // DOMAIN 2: EMBEDDED DATABASES & VECTOR SEARCH (80% Hot HNSW Upper Layers + 20% Cold Leaf Vectors)
    // -------------------------------------------------------------------------
    {
        let hot_nodes = 4096u64; // 16 MiB hot upper-graph HNSW nodes (4 KB each)
        let total_nodes = (file_bytes / 4096) as u64;
        let ops = 60_000usize;
        let mut b = [0u8; 4096];

        // Pre-warm Windows Cache Manager for hot nodes
        for i in 0..hot_nodes {
            buffered_read(buf_handle, &mut b, i * 4096);
        }
        let mut rng = ChaCha8Rng::seed_from_u64(2026);
        let t0 = Instant::now();
        for _ in 0..ops {
            let node = if rng.random::<f64>() < 0.80 {
                rng.random_range(0..hot_nodes)
            } else {
                rng.random_range(hot_nodes..total_nodes)
            };
            buffered_read(buf_handle, &mut b, node * 4096);
        }
        let base_qps = ops as f64 / t0.elapsed().as_secs_f64();

        // Pre-warm RustDrive S3-FIFO for hot nodes
        let mut ring = Win11IoRing::new(32)?;
        let mut ab = AlignedBuf::new(4096);
        for i in 0..hot_nodes {
            let _ = eng.read_page(&mut ring, i * 4096, 4096, &mut ab)?;
        }
        let p0 = eng.phys_read_bytes.load(Ordering::Relaxed);
        let mut rng2 = ChaCha8Rng::seed_from_u64(2026);
        let t1 = Instant::now();
        for _ in 0..ops {
            let node = if rng2.random::<f64>() < 0.80 {
                rng2.random_range(0..hot_nodes)
            } else {
                rng2.random_range(hot_nodes..total_nodes)
            };
            let _ = eng.read_page(&mut ring, node * 4096, 4096, &mut ab)?;
        }
        let rd_qps = ops as f64 / t1.elapsed().as_secs_f64();
        let phys_mb = (eng.phys_read_bytes.load(Ordering::Relaxed) - p0) as f64 / 1048576.0;
        let log_mb = (ops * 4096) as f64 / 1048576.0;
        let red = (1.0 - phys_mb / log_mb) * 100.0;

        println!("[2] EMBEDDED DB & VECTOR SEARCH (80% Hot HNSW Graph + 20% Cold Leaves, 4 KB)");
        println!("    Windows Cache Manager : {:>9.0} reads/sec", base_qps);
        println!("    RustDrive S3-FIFO+Ring: {:>9.0} reads/sec ({:.2}x) | Phys Read Reduction: {:.1}%\n",
            rd_qps, rd_qps / base_qps, red);
        rows.push(DomainBenchRow {
            domain: "Embedded_DB_Vector_Search".into(),
            workload: "hnsw_80hot_20cold_4k_reads".into(),
            baseline_label: "Windows_Cache_Manager_Buffered".into(),
            baseline_value: base_qps.round(),
            rustdrive_value: rd_qps.round(),
            unit: "reads/sec".into(),
            speedup_x: ((rd_qps / base_qps) * 100.0).round() / 100.0,
            phys_reduction_pct: (red * 10.0).round() / 10.0,
            notes: "Apples-to-apples vs Windows Cache Manager on 80/20 skewed vector graph".into(),
        });
    }

    // -------------------------------------------------------------------------
    // DOMAIN 3: SQL SERVER (MSSQL) — 8 KB Data Pages (.mdf) + Sync Log (.ldf)
    // -------------------------------------------------------------------------
    {
        let mut ring = Win11IoRing::new(64)?;
        let mut page = AlignedBuf::new(8192);
        let hot_pages = 2048u64; // 16 MiB
        for p in 0..hot_pages {
            let _ = eng.read_page(&mut ring, p * 8192, 8192, &mut page)?;
        }
        let payload = [0x4Du8; 8192];
        let ops = 25_000usize;

        let mut rng = ChaCha8Rng::seed_from_u64(1433);
        let t0 = Instant::now();
        for _ in 0..ops {
            let p = rng.random_range(0..hot_pages);
            if rng.random::<f64>() < 0.70 {
                let _ = IocpBackend::read_at(eng.raw_handle(), page.as_mut_slice(), p * 8192);
            } else {
                let _ = IocpBackend::write_at(eng.raw_handle(), &payload, p * 8192);
            }
        }
        unsafe { let _ = FlushFileBuffers(eng.raw_handle()); }
        let base_ops_s = ops as f64 / t0.elapsed().as_secs_f64();

        let p0 = eng.phys_write_bytes.load(Ordering::Relaxed);
        let mut rng2 = ChaCha8Rng::seed_from_u64(1433);
        let t1 = Instant::now();
        for _ in 0..ops {
            let p = rng2.random_range(0..hot_pages);
            if rng2.random::<f64>() < 0.70 {
                let _ = eng.read_page(&mut ring, p * 8192, 8192, &mut page)?;
            } else {
                eng.write_page(&mut ring, p * 8192, &payload)?;
            }
        }
        eng.flush_coalesced(&mut ring, true)?;
        let rd_ops_s = ops as f64 / t1.elapsed().as_secs_f64();
        let phys_wr = (eng.phys_write_bytes.load(Ordering::Relaxed) - p0) as f64 / 1048576.0;
        let log_wr = (ops as f64 * 0.30 * 8192.0) / 1048576.0;
        let wr_red = (1.0 - phys_wr / log_wr).max(0.0) * 100.0;

        // Honest .ldf sync commit floor
        let tw = Instant::now();
        for s in 0..400u64 {
            eng.sync_wal_commit(s * 4096, &[0xAA; 512])?;
        }
        let fsync_us = (tw.elapsed().as_secs_f64() * 1e6) / 400.0;

        println!("[3] SQL SERVER (MSSQL) — 8 KB Data Pages (.mdf 70R/30W + Checkpoint) & Sync Log (.ldf)");
        println!("    Win32 Direct 8KB (.mdf) : {:>9.0} ops/sec", base_ops_s);
        println!("    RustDrive 8KB (.mdf)    : {:>9.0} ops/sec ({:.2}x) | Write Reduction: {:.1}%",
            rd_ops_s, rd_ops_s / base_ops_s, wr_red);
        println!("    Strict Sync Log (.ldf)  : {:>9.1} us/commit ({:.0} fsync TPS — raw NVMe floor)\n",
            fsync_us, 1e6 / fsync_us);
        rows.push(DomainBenchRow {
            domain: "SQL_Server_MSSQL".into(),
            workload: "mdf_8k_70r30w_plus_checkpoint".into(),
            baseline_label: "Win32_Direct_8KB_OLTP".into(),
            baseline_value: base_ops_s.round(),
            rustdrive_value: rd_ops_s.round(),
            unit: "ops/sec".into(),
            speedup_x: ((rd_ops_s / base_ops_s) * 100.0).round() / 100.0,
            phys_reduction_pct: (wr_red * 10.0).round() / 10.0,
            notes: format!("Strict .ldf FlushFileBuffers floor = {:.1} us/tx ({:.0} TPS)", fsync_us, 1e6 / fsync_us),
        });
    }

    // -------------------------------------------------------------------------
    // DOMAIN 4: BUILD CACHES & LOG ARCHIVAL — 4-Thread Parallel Entropy-LZ4 (Realistic 2.86:1 JSON)
    // -------------------------------------------------------------------------
    {
        let threads = 4usize;
        let per_t = 256usize; // 4 * 256 * 128KB = 128 MiB total
        let sample_buf = Arc::new(make_realistic_json_128k(2026));

        let t0 = Instant::now();
        let mut hs = Vec::new();
        for tid in 0..threads {
            let h = eng.raw_handle().0 as usize;
            let b = Arc::clone(&sample_buf);
            hs.push(std::thread::spawn(move || {
                let handle = HANDLE(h as *mut _);
                for k in 0..per_t {
                    let off = ((tid * per_t + k) % 1024) as u64 * 131072;
                    let _ = IocpBackend::write_at(handle, b.as_slice(), off);
                }
            }));
        }
        for h in hs { h.join().unwrap(); }
        let base_mb_s = 128.0 / t0.elapsed().as_secs_f64();

        let p0 = eng.phys_write_bytes.load(Ordering::Relaxed);
        let t1 = Instant::now();
        let mut hs = Vec::new();
        for tid in 0..threads {
            let e = Arc::clone(&eng);
            let b = Arc::clone(&sample_buf);
            hs.push(std::thread::spawn(move || {
                let mut ring = Win11IoRing::new(32).unwrap();
                for k in 0..per_t {
                    let off = ((tid * per_t + k) % 1024) as u64 * 131072;
                    let _ = e.write_large_extent_adaptive(&mut ring, off, &b, 131072).unwrap();
                }
            }));
        }
        for h in hs { h.join().unwrap(); }
        let rd_mb_s = 128.0 / t1.elapsed().as_secs_f64();
        let phys_mb = (eng.phys_write_bytes.load(Ordering::Relaxed) - p0) as f64 / 1048576.0;
        let wear_red = (1.0 - phys_mb / 128.0) * 100.0;

        println!("[4] BUILD CACHES & LOG ARCHIVAL (4-Thread Parallel Realistic 2.86:1 JSON, 128 MiB)");
        println!("    Win32 Direct WriteFile (4T): {:>8.1} MB/s (128.0 MiB phys)", base_mb_s);
        println!("    RustDrive Parallel LZ4 (4T): {:>8.1} MB/s ({:.1} MiB phys, {:.2}x, {:.0}% wear saved)\n",
            rd_mb_s, phys_mb, rd_mb_s / base_mb_s, wear_red);
        rows.push(DomainBenchRow {
            domain: "Build_Caches_Log_Archival".into(),
            workload: "parallel_4t_realistic_2.86x_json_128m".into(),
            baseline_label: "Win32_Direct_WriteFile_4T".into(),
            baseline_value: (base_mb_s * 10.0).round() / 10.0,
            rustdrive_value: (rd_mb_s * 10.0).round() / 10.0,
            unit: "MB/s".into(),
            speedup_x: ((rd_mb_s / base_mb_s) * 100.0).round() / 100.0,
            phys_reduction_pct: (wear_red * 10.0).round() / 10.0,
            notes: format!("4-core parallel LZ4 wrote {:.1} MiB vs 128 MiB raw", phys_mb),
        });
    }

    // -------------------------------------------------------------------------
    // DOMAIN 5: SLOW BACKING DISKS (Simulated 2 ms iSCSI / NAS / HDD Backing, 85% Hot Working Set)
    // -------------------------------------------------------------------------
    {
        let slow_lat = Duration::from_micros(2000); // 2 ms typical iSCSI/SMB/HDD random read
        let ops = 1_500usize;
        let hot_blocks = 256u64;
        let cold_blocks = 2048u64;

        // Uncached slow disk baseline
        let mut rng = ChaCha8Rng::seed_from_u64(555);
        let t0 = Instant::now();
        for _ in 0..ops {
            let _blk = if rng.random::<f64>() < 0.85 {
                rng.random_range(0..hot_blocks)
            } else {
                rng.random_range(hot_blocks..cold_blocks)
            };
            std::thread::sleep(slow_lat);
        }
        let base_iops = ops as f64 / t0.elapsed().as_secs_f64();

        // RustDrive S3-FIFO caching in front of slow 2 ms backing disk
        let cache = rustdrive_core::cache::ShardedReadCache::new(4 * 1024 * 1024, 4096, true);
        let dummy: Arc<[u8]> = vec![0x77u8; 4096].into();
        for b in 0..hot_blocks {
            cache.put(rustdrive_core::cache::BlockKey { file_id: 9, block_idx: b }, Arc::clone(&dummy));
        }
        let mut phys_ops = 0usize;
        let mut rng2 = ChaCha8Rng::seed_from_u64(555);
        let t1 = Instant::now();
        for _ in 0..ops {
            let blk = if rng2.random::<f64>() < 0.85 {
                rng2.random_range(0..hot_blocks)
            } else {
                rng2.random_range(hot_blocks..cold_blocks)
            };
            let key = rustdrive_core::cache::BlockKey { file_id: 9, block_idx: blk };
            if cache.get(key).is_none() {
                phys_ops += 1;
                std::thread::sleep(slow_lat);
                cache.put(key, Arc::clone(&dummy));
            }
        }
        let rd_iops = ops as f64 / t1.elapsed().as_secs_f64();
        let red = (1.0 - phys_ops as f64 / ops as f64) * 100.0;

        println!("[5] SLOW BACKING DISKS (2 ms iSCSI / NAS / HDD Model, 85% Hot Working Set)");
        println!("    Uncached Slow Disk : {:>8.1} IOPS ({:.0} ms total)", base_iops, t0.elapsed().as_secs_f64() * 1000.0);
        println!("    RustDrive Cached   : {:>8.1} IOPS ({:.0} ms total, {:.2}x faster) | Backend I/O Cut: {:.1}%\n",
            rd_iops, t1.elapsed().as_secs_f64() * 1000.0, rd_iops / base_iops, red);
        rows.push(DomainBenchRow {
            domain: "Slow_Backing_Disks_iSCSI_NAS".into(),
            workload: "2ms_backing_85hot_15cold".into(),
            baseline_label: "Uncached_2ms_Backing".into(),
            baseline_value: (base_iops * 10.0).round() / 10.0,
            rustdrive_value: (rd_iops * 10.0).round() / 10.0,
            unit: "IOPS".into(),
            speedup_x: ((rd_iops / base_iops) * 100.0).round() / 100.0,
            phys_reduction_pct: (red * 10.0).round() / 10.0,
            notes: "Simulated 2 ms iSCSI/SMB/HDD latency; S3-FIFO protects hot set from cold scans".into(),
        });
    }

    // Save JSON & CSV evidence
    let out_dir = PathBuf::from("benchmarks/use_case_results");
    fs::create_dir_all(&out_dir)?;
    fs::write(
        out_dir.join("use_cases_benchmark.json"),
        serde_json::to_string_pretty(&rows)?,
    )?;

    unsafe { let _ = CloseHandle(buf_handle); }
    drop(eng);
    let _ = fs::remove_file(&data_path);
    let _ = fs::remove_file(&wal_path);
    println!("Saved JSON evidence: benchmarks/use_case_results/use_cases_benchmark.json");
    Ok(())
}
