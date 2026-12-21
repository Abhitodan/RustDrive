mod engine;
mod model;
mod policies;
mod workload;

use clap::Parser;
use engine::{run_simulation, SimMetrics};
use model::{FeatureConfig, HardwareProfile};
use policies::PolicyKind;
use serde::Serialize;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use workload::{generate_workload, WorkloadKind};

#[derive(Parser, Debug)]
#[command(name = "rustdrive-sim", about = "RustDrive Phase 2 Mathematical Cache & NVMe Simulator")]
struct Args {
    /// Deterministic RNG seed
    #[arg(long, default_value_t = 42)]
    seed: u64,
    /// Operations per workload
    #[arg(long, default_value_t = 50_000)]
    ops: usize,
    /// Cache capacity in 4 KiB blocks (default 2048 = 8 MiB)
    #[arg(long, default_value_t = 2048)]
    cache_blocks: usize,
    /// Output directory for CSV and JSON reports
    #[arg(long, default_value = "benchmarks/phase2_results")]
    out_dir: PathBuf,
}

#[derive(Serialize)]
struct SimulationReport {
    seed: u64,
    ops_per_workload: usize,
    cache_capacity_blocks: usize,
    cache_capacity_mib: f64,
    hardware_profile: HardwareProfile,
    policy_comparison: Vec<SimMetrics>,
    feature_ablation: Vec<SimMetrics>,
    regressions_detected: Vec<String>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    fs::create_dir_all(&args.out_dir)?;

    let hw = HardwareProfile::default();
    let base_cfg = FeatureConfig::default();

    let mut policy_results = Vec::new();
    let mut bypass_time_by_workload: HashMap<String, f64> = HashMap::new();

    // 1. Policy comparison matrix: 9 workloads x 7 policies (including Bypass baseline)
    for &wk in WorkloadKind::all() {
        let ops = generate_workload(wk, args.ops, args.seed);
        for &pol in PolicyKind::all() {
            let m = run_simulation(wk, &ops, pol, args.cache_blocks, &hw, &base_cfg, "cache_only");
            if pol == PolicyKind::Bypass {
                bypass_time_by_workload.insert(m.workload.clone(), m.total_time_ms);
            }
            policy_results.push(m);
        }
    }

    // Compute delta vs bypass (+% = faster, -% = regression)
    let mut regressions = Vec::new();
    for m in &mut policy_results {
        if let Some(&base_ms) = bypass_time_by_workload.get(&m.workload) {
            if base_ms > 0.0 {
                let speedup_pct = ((base_ms - m.total_time_ms) / base_ms) * 100.0;
                m.delta_vs_bypass_pct = (speedup_pct * 100.0).round() / 100.0;
                m.regressed_vs_bypass = m.policy != "bypass" && m.delta_vs_bypass_pct < -0.5;
                if m.regressed_vs_bypass {
                    regressions.push(format!(
                        "[POLICY REGRESSION] workload={} policy={} delta={:+.2}% (hit_rate={:.2}%)",
                        m.workload, m.policy, m.delta_vs_bypass_pct, m.read_hit_rate_pct
                    ));
                }
            }
        }
    }

    // 2. Feature ablation matrix (W-TinyLFU + Adaptive with read-ahead, write consolidation, merging, compression)
    let feature_profiles: Vec<(&str, FeatureConfig)> = vec![
        (
            "read_ahead_4",
            FeatureConfig {
                enable_read_ahead: true,
                read_ahead_blocks: 4,
                ..base_cfg
            },
        ),
        (
            "write_consolidation_merge",
            FeatureConfig {
                enable_write_consolidation: true,
                enable_request_merging: true,
                dirty_buffer_blocks: 512,
                ..base_cfg
            },
        ),
        (
            "lz4_compression",
            FeatureConfig {
                enable_compression: true,
                ..base_cfg
            },
        ),
        (
            "all_features_on",
            FeatureConfig {
                enable_read_ahead: true,
                read_ahead_blocks: 4,
                enable_request_merging: true,
                enable_write_consolidation: true,
                dirty_buffer_blocks: 512,
                enable_compression: true,
            },
        ),
    ];

    let mut ablation_results = Vec::new();
    for &wk in WorkloadKind::all() {
        let ops = generate_workload(wk, args.ops, args.seed);
        let base_ms = *bypass_time_by_workload.get(wk.name()).unwrap_or(&1.0);
        for (fname, fcfg) in &feature_profiles {
            let mut m = run_simulation(wk, &ops, PolicyKind::Adaptive, args.cache_blocks, &hw, fcfg, fname);
            let speedup_pct = ((base_ms - m.total_time_ms) / base_ms) * 100.0;
            m.delta_vs_bypass_pct = (speedup_pct * 100.0).round() / 100.0;
            m.regressed_vs_bypass = m.delta_vs_bypass_pct < -0.5;
            if m.regressed_vs_bypass {
                regressions.push(format!(
                    "[FEATURE REGRESSION] workload={} feature={} delta={:+.2}% (wasted_ra={})",
                    m.workload, fname, m.delta_vs_bypass_pct, m.prefetches_wasted
                ));
            }
            ablation_results.push(m);
        }
    }

    // Write CSV (combined)
    let csv_path = args.out_dir.join("simulation_results.csv");
    let mut wtr = csv::Writer::from_path(&csv_path)?;
    for row in policy_results.iter().chain(ablation_results.iter()) {
        wtr.serialize(row)?;
    }
    wtr.flush()?;

    // Write JSON (with full assumptions & regressions)
    let json_path = args.out_dir.join("simulation_results.json");
    let report = SimulationReport {
        seed: args.seed,
        ops_per_workload: args.ops,
        cache_capacity_blocks: args.cache_blocks,
        cache_capacity_mib: (args.cache_blocks as f64 * hw.block_size_bytes as f64)
            / (1024.0 * 1024.0),
        hardware_profile: hw,
        policy_comparison: policy_results.clone(),
        feature_ablation: ablation_results.clone(),
        regressions_detected: regressions.clone(),
    };
    fs::write(&json_path, serde_json::to_string_pretty(&report)?)?;

    // Print concise summary tables
    println!("=== PHASE 2 POLICY COMPARISON (seed={}, ops={}, cache={} blocks) ===", args.seed, args.ops, args.cache_blocks);
    println!(
        "{:<26} {:<15} {:>8} {:>9} {:>10} {:>9}",
        "Workload", "Policy", "Hit%", "AvgLatUs", "LogMB/s", "vsBypass"
    );
    for m in &policy_results {
        println!(
            "{:<26} {:<15} {:>7.2}% {:>9.2} {:>10.2} {:>+8.2}%",
            m.workload,
            m.policy,
            m.read_hit_rate_pct,
            m.avg_latency_us,
            m.logical_throughput_mb_s,
            m.delta_vs_bypass_pct
        );
    }

    println!("\n=== PHASE 2 FEATURE ABLATION (Adaptive Policy) ===");
    println!(
        "{:<26} {:<26} {:>8} {:>9} {:>9} {:>8}",
        "Workload", "Feature", "WrRed%", "LogMB/s", "vsBypass", "WastRA"
    );
    for m in &ablation_results {
        println!(
            "{:<26} {:<26} {:>7.2}% {:>9.2} {:>+8.2}% {:>8}",
            m.workload,
            m.feature_profile,
            m.write_reduction_pct,
            m.logical_throughput_mb_s,
            m.delta_vs_bypass_pct,
            m.prefetches_wasted
        );
    }

    println!("\n=== REGRESSIONS & FALSIFICATIONS ({}) ===", regressions.len());
    for r in &regressions {
        println!("  {}", r);
    }
    println!("\nSaved CSV: {}", csv_path.display());
    println!("Saved JSON: {}", json_path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_deterministic_reproducibility() {
        let hw = HardwareProfile::default();
        let cfg = FeatureConfig::default();
        let ops1 = generate_workload(WorkloadKind::MixedHotPlusScan, 5_000, 12345);
        let ops2 = generate_workload(WorkloadKind::MixedHotPlusScan, 5_000, 12345);
        let r1 = run_simulation(WorkloadKind::MixedHotPlusScan, &ops1, PolicyKind::WTinyLfu, 512, &hw, &cfg, "test");
        let r2 = run_simulation(WorkloadKind::MixedHotPlusScan, &ops2, PolicyKind::WTinyLfu, 512, &hw, &cfg, "test");
        assert_eq!(r1.read_hits, r2.read_hits);
        assert_eq!(r1.total_time_ms, r2.total_time_ms);
        assert_eq!(r1.physical_write_ops, r2.physical_write_ops);
    }

    #[test]
    fn test_sync_barrier_prevents_write_coalescing() {
        let hw = HardwareProfile::default();
        let cfg = FeatureConfig {
            enable_write_consolidation: true,
            enable_request_merging: true,
            dirty_buffer_blocks: 512,
            ..Default::default()
        };
        let ops = generate_workload(WorkloadKind::WriteHeavySyncBarrier, 2_000, 42);
        let r = run_simulation(WorkloadKind::WriteHeavySyncBarrier, &ops, PolicyKind::Adaptive, 512, &hw, &cfg, "sync");
        assert_eq!(r.write_reduction_pct, 0.0);
        assert_eq!(r.physical_write_ops, r.write_ops);
    }

    #[test]
    fn test_adaptive_bypasses_sequential_scan() {
        let hw = HardwareProfile::default();
        let cfg = FeatureConfig::default();
        let ops = generate_workload(WorkloadKind::SequentialScan, 10_000, 42);
        let r_lru = run_simulation(WorkloadKind::SequentialScan, &ops, PolicyKind::Lru, 512, &hw, &cfg, "lru");
        let r_adp = run_simulation(WorkloadKind::SequentialScan, &ops, PolicyKind::Adaptive, 512, &hw, &cfg, "adp");
        assert!(r_adp.total_time_ms < r_lru.total_time_ms);
    }
}
