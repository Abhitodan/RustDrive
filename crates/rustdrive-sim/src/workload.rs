use rand::Rng;
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpKind {
    Read,
    Write,
    Flush,
}

#[derive(Debug, Clone, Copy)]
pub struct IoOp {
    pub kind: OpKind,
    pub block_id: u64,
    pub queue_depth: u32,
    pub compressible: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkloadKind {
    ZipfHotReads,
    PhaseShiftLocality,
    UniformRandomReads,
    SequentialScan,
    MixedHotPlusScan,
    WriteHeavyBuffered,
    WriteHeavySyncBarrier,
    MixedRwCompressible,
    MixedRwIncompressible,
}

impl WorkloadKind {
    pub fn all() -> &'static [WorkloadKind] {
        &[
            WorkloadKind::ZipfHotReads,
            WorkloadKind::PhaseShiftLocality,
            WorkloadKind::UniformRandomReads,
            WorkloadKind::SequentialScan,
            WorkloadKind::MixedHotPlusScan,
            WorkloadKind::WriteHeavyBuffered,
            WorkloadKind::WriteHeavySyncBarrier,
            WorkloadKind::MixedRwCompressible,
            WorkloadKind::MixedRwIncompressible,
        ]
    }

    pub fn name(&self) -> &'static str {
        match self {
            WorkloadKind::ZipfHotReads => "zipf_hot_reads",
            WorkloadKind::PhaseShiftLocality => "phase_shift_locality",
            WorkloadKind::UniformRandomReads => "uniform_random_reads",
            WorkloadKind::SequentialScan => "sequential_scan",
            WorkloadKind::MixedHotPlusScan => "mixed_hot_plus_scan",
            WorkloadKind::WriteHeavyBuffered => "write_heavy_buffered",
            WorkloadKind::WriteHeavySyncBarrier => "write_heavy_sync_barrier",
            WorkloadKind::MixedRwCompressible => "mixed_rw_compressible",
            WorkloadKind::MixedRwIncompressible => "mixed_rw_incompressible",
        }
    }
}

/// Deterministic Zipfian sampler via precomputed CDF (fast & exact for N <= 65536).
struct ZipfSampler {
    cdf: Vec<f64>,
}

impl ZipfSampler {
    fn new(n: usize, alpha: f64) -> Self {
        let mut cdf = Vec::with_capacity(n);
        let mut sum = 0.0;
        for i in 1..=n {
            sum += 1.0 / (i as f64).powf(alpha);
            cdf.push(sum);
        }
        for v in &mut cdf {
            *v /= sum;
        }
        Self { cdf }
    }

    fn sample(&self, rng: &mut ChaCha8Rng) -> u64 {
        let u: f64 = rng.random();
        match self.cdf.binary_search_by(|p| p.partial_cmp(&u).unwrap()) {
            Ok(idx) | Err(idx) => idx.min(self.cdf.len() - 1) as u64,
        }
    }
}

pub fn generate_workload(kind: WorkloadKind, num_ops: usize, seed: u64) -> Vec<IoOp> {
    let mut rng = ChaCha8Rng::seed_from_u64(seed ^ (kind as u64).wrapping_mul(0x9E3779B97F4A7C15));
    let mut ops = Vec::with_capacity(num_ops);

    match kind {
        WorkloadKind::ZipfHotReads => {
            let zipf = ZipfSampler::new(32_768, 1.05);
            for _ in 0..num_ops {
                ops.push(IoOp {
                    kind: OpKind::Read,
                    block_id: zipf.sample(&mut rng),
                    queue_depth: 16,
                    compressible: true,
                });
            }
        }
        WorkloadKind::PhaseShiftLocality => {
            let zipf = ZipfSampler::new(16_384, 1.15);
            let half = num_ops / 2;
            for i in 0..num_ops {
                let base = if i < half { 0 } else { 100_000 };
                ops.push(IoOp {
                    kind: OpKind::Read,
                    block_id: base + zipf.sample(&mut rng),
                    queue_depth: 16,
                    compressible: true,
                });
            }
        }
        WorkloadKind::UniformRandomReads => {
            for _ in 0..num_ops {
                ops.push(IoOp {
                    kind: OpKind::Read,
                    block_id: rng.random_range(0..65_536),
                    queue_depth: 16,
                    compressible: false,
                });
            }
        }
        WorkloadKind::SequentialScan => {
            for i in 0..num_ops {
                ops.push(IoOp {
                    kind: OpKind::Read,
                    block_id: i as u64,
                    queue_depth: 32,
                    compressible: true,
                });
            }
        }
        WorkloadKind::MixedHotPlusScan => {
            let zipf = ZipfSampler::new(16_384, 1.10);
            let mut scan_pos: u64 = 500_000;
            for _ in 0..num_ops {
                if rng.random::<f64>() < 0.70 {
                    ops.push(IoOp {
                        kind: OpKind::Read,
                        block_id: zipf.sample(&mut rng),
                        queue_depth: 16,
                        compressible: true,
                    });
                } else {
                    ops.push(IoOp {
                        kind: OpKind::Read,
                        block_id: scan_pos,
                        queue_depth: 16,
                        compressible: true,
                    });
                    scan_pos += 1;
                }
            }
        }
        WorkloadKind::WriteHeavyBuffered => {
            let zipf = ZipfSampler::new(8_192, 1.15);
            for _ in 0..num_ops {
                let is_write = rng.random::<f64>() < 0.80;
                ops.push(IoOp {
                    kind: if is_write { OpKind::Write } else { OpKind::Read },
                    block_id: zipf.sample(&mut rng),
                    queue_depth: 16,
                    compressible: true,
                });
            }
        }
        WorkloadKind::WriteHeavySyncBarrier => {
            let zipf = ZipfSampler::new(8_192, 1.15);
            for _ in 0..num_ops {
                let is_write = rng.random::<f64>() < 0.80;
                let block_id = zipf.sample(&mut rng);
                ops.push(IoOp {
                    kind: if is_write { OpKind::Write } else { OpKind::Read },
                    block_id,
                    queue_depth: 1,
                    compressible: true,
                });
                if is_write {
                    ops.push(IoOp {
                        kind: OpKind::Flush,
                        block_id,
                        queue_depth: 1,
                        compressible: true,
                    });
                }
            }
        }
        WorkloadKind::MixedRwCompressible => {
            let zipf = ZipfSampler::new(16_384, 1.05);
            for _ in 0..num_ops {
                let is_write = rng.random::<f64>() < 0.30;
                ops.push(IoOp {
                    kind: if is_write { OpKind::Write } else { OpKind::Read },
                    block_id: zipf.sample(&mut rng),
                    queue_depth: 16,
                    compressible: true,
                });
            }
        }
        WorkloadKind::MixedRwIncompressible => {
            let zipf = ZipfSampler::new(16_384, 1.05);
            for _ in 0..num_ops {
                let is_write = rng.random::<f64>() < 0.30;
                ops.push(IoOp {
                    kind: if is_write { OpKind::Write } else { OpKind::Read },
                    block_id: zipf.sample(&mut rng),
                    queue_depth: 16,
                    compressible: false,
                });
            }
        }
    }

    ops
}
