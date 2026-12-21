<p align="center">
  <img src="docs/assets/hero-banner.jpg" alt="RustDrive: Windows 11 NVMe Storage Engine using Rust, Windows 11 IORing, and S3-FIFO" width="100%" />
</p>

<div align="center">

# RustDrive

**Windows 11 NVMe storage engine, S3-FIFO memory cache, and WinFsp virtual drive written in Rust.**

[![Rust Stable](https://img.shields.io/badge/Rust-Stable_1.100-1B2430.svg)](https://www.rust-lang.org/)
[![Windows 11](https://img.shields.io/badge/OS-Windows_11_x64-2F6292.svg)](https://www.microsoft.com/windows)
[![Windows IORing](https://img.shields.io/badge/IO_Path-Win11_IORing_v3-E06A3B.svg)](crates/rustdrive-core/src/ioring.rs)
[![Crash Safe](https://img.shields.io/badge/Recovery-CRC32C_WAL_Verified-2EA067.svg)](benchmarks/integrity_suite.ps1)

</div>

---

## Why this exists

Standard Windows file I/O sends requests one system call at a time. On a fast PCIe Gen4 NVMe drive, that per-call overhead burns CPU cycles and leaves real bandwidth unused. At the same time, heavy random writes and repeated log flushes wear down consumer TLC SSDs, cut SSD endurance, and trigger long latency spikes once a drive gets past 90% full.

RustDrive is a Windows 11 storage engine in Rust built around bare-metal measurement. Every optimization is tested directly against both Windows Cache Manager and Win32 Direct I/O, and anything that regresses performance is either removed or gated behind automatic bypass rules.

The workspace ships in two independent pieces:

1. `rustdrive-core` is an embeddable Windows 11 storage engine. Applications (databases, AI dataset loaders, game engines, custom tooling) link it directly with zero kernel drivers and zero user-mode filesystem overhead.
2. `rustdrive-fs` mounts a standard Windows drive letter (`X:\` or `R:\`) through WinFsp and serves live telemetry to a decoupled desktop console in `ui/`.

---

## How it works

<p align="center">
  <img src="docs/assets/architecture-flow.jpg" alt="RustDrive Data Path: Applications to 64-Shard S3-FIFO RAM Cache, Windows 11 IORing Batching, Write Combiner, CRC32C WAL, and PCIe Gen4 NVMe" width="100%" />
</p>

Read requests check a 64-shard O(1) S3-FIFO memory cache first. Cache hits take a shared read lock and return data in roughly 200 nanoseconds without entering the Windows kernel. Sequential one-time scans get filtered out in the small queue so they never push hot blocks out of memory.

When a read misses memory, `rustdrive-core` batches requests through native Windows 11 `IORing` (`CreateIoRing`, `BuildIoRingReadFile`, `SubmitIoRing`) over a `FILE_FLAG_NO_BUFFERING` direct handle. Submitting 16 to 32 NVMe operations in one kernel transition beats standard Win32 `ReadFile` even on 100% cold reads straight from flash.

Writes go into a 16-shard write combiner that merges overlapping updates and packs adjacent blocks into 128 KB sequential flushes. On writes of 64 KB or larger, a quick 4 KB compressibility probe shrinks text, JSON, and logs while skipping MP4, ZIP, and encrypted files automatically. Durable flushes write a CRC32C checksummed Write-Ahead Log record and wait on `FlushFileBuffers`.

---

## Benchmark results

<p align="center">
  <img src="docs/assets/benchmark-comparison.jpg" alt="RustDrive Bare-Metal Windows 11 NVMe Benchmarks on KIOXIA BG6 1 TB SSD" width="100%" />
</p>

All numbers below come from a single real laptop: KIOXIA BG6 1024 GB PCIe Gen4 NVMe (92.6% full, firmware `11500107`, Intel RST VMD), Intel Core i9-13900HX, 32 GiB DDR5-4800, Windows 11 Build 26300. Warm tests compare RAM against Windows Cache Manager (also in RAM). Cold tests use `FILE_FLAG_NO_BUFFERING` so the OS page cache cannot distort the result.

| Test | Windows baseline | RustDrive | Measured result |
|---|---|---|---|
| Repeat 4K reads (1T, 16 MiB in RAM) | Windows Cache Manager: `623.5 MB/s` | Embedded S3-FIFO: **`8,579.3 MB/s`** | **13.8x faster** (RAM vs. RAM) |
| Multi-thread repeat 4K reads (8T) | Same-process RAM ceiling | Embedded S3-FIFO: **`43,131.4 MB/s`** (`11.0M IOPS`) | Peak in-process cache rate, `0.0 MB/s` SSD reads |
| Cold 256K AI/ML shard stream (4T, 100% miss) | Win32 Direct `ReadFile`: `4,160.5 MB/s` | Win11 `IORing` batched: **`5,347.4 MB/s`** | **1.29x faster** on uncached NVMe |
| Cold 128K direct NVMe reads (4T, 100% miss) | Win32 Direct `ReadFile`: `896.0 MB/s` (hot/GC) / `3,397.9 MB/s` (cool) | Win11 `IORing` batched: **`997.9 MB/s`** (hot) / **`5,229.1 MB/s`** (cool) | **1.11x to 1.54x faster** on uncached NVMe |
| Cold 4K direct NVMe reads (4T, 100% miss) | DiskSpd NTFS direct: `308.5K IOPS` | Win11 `IORing` batched: **`316.4K IOPS`** (`1,236 MB/s`) | **1.03x faster** on uncached random reads |
| Realistic 2.86:1 JSON writes (128 MiB, 4T) | Win32 Direct `WriteFile` (4T): `128.0 MiB` (`1,353.1 MB/s`) | Parallel LZ4 (4T): **`52.0 MiB`** (`746.4 MB/s`) | **59% less SSD wear** (`0.55x` vs SLC burst; beats `709 MB/s` TLC ceiling) |
| SQL-style 8 KB data pages (70R/30W + flush) | Win32 Direct 8 KB: `8,092 ops/sec` | Embedded `rustdrive-core`: **`29,591 ops/sec`** | **3.66x faster**, `73.5%` fewer writes |
| Virtual drive `X:\` via WinFsp (`N=3`) | WinFsp passthrough: `113.7 MB/s` (Mixed) / `119.0 MB/s` (Cold 4K) | RustDrive `X:\`: **`159.1 ± 19.1 MB/s`** (Mixed) / **`421.0 ± 324.7 MB/s`** (Cold 4K) | **+40.0%** Mixed (`-64.6%` SSD traffic), **3.54x** Cold 4K |

---

## Where it loses

- **Mounted `X:\` drive vs. local `C:\` NTFS.** WinFsp crosses the Windows kernel/user boundary on every uncached operation. Even tuned to `421 MB/s` (4K) and `1,083 MB/s` (128K sequential), kernel NTFS on a local Gen4 NVMe still wins (`1,205 MB/s` 4K, `4,751 MB/s` sequential). Use `X:\` for slower backing storage (iSCSI, NAS/SMB, external HDDs) or wear reduction. Use embedded `rustdrive-core` to beat local NTFS directly.
- **Inline compression vs. short NVMe SLC bursts.** On realistic 2.86:1 structured JSON logs, single-threaded LZ4 runs at `159.7 MB/s` (saving 62% wear), and 4-thread parallel LZ4 runs at `746.4 MB/s` (saving 59% wear). That beats sustained post-SLC TLC writes (`709 MB/s`), but trails short SLC bursts (`1,353 MB/s`).
- **Strict per-transaction sync logs.** Calling `FlushFileBuffers` after every commit hits the NVMe hardware floor (`438 to 705 us/commit`). RustDrive never defers acknowledged durable flushes to pad numbers.

---

## Real-world uses

| Workload | Recommended mode | Why it fits |
|---|---|---|
| AI and ML model loading | Embedded `rustdrive-core` + `IORing` | Streams `.safetensors`, Parquet, and dataset shards from NVMe at `5.35 GB/s` (`1.29x` over Win32 Direct) while keeping index metadata in S3-FIFO RAM. |
| Embedded databases and vector search | Embedded `rustdrive-core` (SQLite VFS, LSM, HNSW) | Serves hot 4 KB/8 KB pages from S3-FIFO RAM, turns random dirty pages into sequential 128 KB checkpoints, and verifies recovery with CRC32C WAL. |
| Game engine asset streaming | Embedded `rustdrive-core` + `IORing` | Batches 128 KB texture and mesh loads in a single Windows 11 `IORing` call (`1.54x` faster than Win32 `ReadFile`) without GPU DirectStorage hooks. |
| SQL Server (MSSQL) data vs. log files | Embedded for `.mdf` pages; `X:\` for slow iSCSI | Measured `3.66x` faster on 8 KB data-page reads and checkpoints (`73.5%` fewer writes). Keep synchronous `.ldf` transaction logs on raw direct NVMe. |
| Build caches and log archival | Embedded or `X:\` | Cuts physical flash wear by `59% to 62%` on realistic 2.86:1 logs and build artifacts while auto-bypassing MP4, ZIP, and encrypted payloads. |
| Slow backing disks (iSCSI, SMB/NAS, HDD) | Mounted `X:\` / `R:\` via WinFsp | Measured `7.45x` higher IOPS and `86.5%` less backend traffic in front of a 2 ms slow disk, with live telemetry and configurable RAM budgets. |

---

## Getting started

You need Windows 11 (x64, Build 22621 or newer for `IORing` v3) and a stable Rust toolchain. Install WinFsp only if you plan to mount `X:\`:

```powershell
winget install --id WinFsp.WinFsp --exact
```

Build the workspace and run the unit and randomized crash-injection tests:

```powershell
cargo test --workspace
cargo build --release --workspace
```

Reproduce the bare-metal benchmarks on your own drive:

```powershell
# Fair comparison: Windows Cache Manager vs. Win32 Direct vs. RustDrive
cargo run --release -p rustdrive-core --example bench_honest_dev

# Full Windows 11 IORing vs. Native NTFS suite
cargo run --release -p rustdrive-core --example bench_ioring_vs_ntfs

# 5-domain real-world suite (AI/ML, Vector DB, MSSQL, Build/Logs, Slow Disk)
cargo run --release -p rustdrive-core --example bench_use_cases
```

Mount the virtual drive on `X:\` (or `--mount R:` if `R:` is free) and open the standalone desktop console:

```powershell
.\target\release\rustdrive-fs.exe --mount X: --backing .\backing_store --cache-mb 128 --dirty-mb 32 --api-port 7878
pwsh -NoProfile -File .\ui\launch_desktop_app.ps1 -ApiPort 7878
```

Press `Ctrl+C` in the engine window to flush dirty buffers, checkpoint the WAL, and unmount cleanly. See [docs/BUILD_AND_INSTALL.md](docs/BUILD_AND_INSTALL.md) for full options.

---

## Repository layout

```text
RustDrive/
├── crates/
│   ├── rustdrive-core/     # 64-shard S3-FIFO, Win11 IORing, 16-shard write combiner, WAL, benchmarks
│   ├── rustdrive-fs/       # WinFsp virtual drive (X:\ / R:\) and local HTTP/JSON telemetry server
│   └── rustdrive-sim/      # Seeded cache policy simulator and architectural search
├── ui/                     # Standalone desktop management console (HTML/JS + Edge app launcher)
├── benchmarks/             # Live crash-recovery & integrity verification script
└── docs/                   # Build guide and README visual assets
```
