#![cfg(target_vendor = "apple")]

use mata_metal::{MetalBackend, max_abs_diff};
use mata_scheduler::{
    ComputeBackend, CpuBackend, Head, MataError, StateBatch, WeightPackage, model,
};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../e2e/fixtures/rwkv");

fn package(name: &str) -> WeightPackage {
    let bytes = std::fs::read(format!("{FIXTURES}/synthetic_{name}.bin")).unwrap_or_default();
    assert!(!bytes.is_empty(), "missing fixture synthetic_{name}.bin");
    match WeightPackage::from_bytes(&bytes) {
        Ok(p) => p,
        Err(e) => panic!("fixture {name} failed to load: {e}"),
    }
}

fn backends(name: &str) -> (CpuBackend, MetalBackend) {
    let cpu = CpuBackend::new(package(name));
    let metal = match MetalBackend::new(package(name)) {
        Ok(m) => m,
        Err(e) => panic!("Metal backend unavailable: {e}"),
    };
    (cpu, metal)
}

fn elapsed(n: usize) -> Vec<f32> {
    (0..n)
        .map(|i| [0.0, 1e-5, 0.5, 3.0, 30.0, 10_000.0][i % 6] + i as f32 * 0.01)
        .collect()
}

#[test]
fn zero_state_parity_all_formats_and_heads() {
    for (name, tol) in [("f32", 1e-4_f32), ("int8", 1e-3), ("t24", 1e-3)] {
        let (cpu, metal) = backends(name);
        for n in [1_usize, 31, 257, 1025] {
            let days = elapsed(n);
            for head in [Head::Instant, Head::Curve] {
                let c = cpu
                    .predict(StateBatch::Zero, &days, head)
                    .unwrap_or_default();
                let m = metal
                    .predict(StateBatch::Zero, &days, head)
                    .unwrap_or_default();
                assert_eq!(c.len(), n);
                let diff = max_abs_diff(&c, &m);
                assert!(diff <= tol, "{name} {head:?} n={n}: diff {diff} > {tol}");
            }
        }
    }
}

#[test]
fn explicit_state_parity() {
    let (cpu, metal) = backends("f32");
    let n = 97;
    let len = model::state_len(cpu.weights());
    let states: Vec<f32> = (0..n * len)
        .map(|i| ((i * 7919) % 2001) as f32 / 1000.0 - 1.0)
        .collect();
    let days = elapsed(n);
    let c = cpu
        .predict(StateBatch::Explicit(&states), &days, Head::Instant)
        .unwrap_or_default();
    let m = metal
        .predict(StateBatch::Explicit(&states), &days, Head::Instant)
        .unwrap_or_default();
    assert_eq!(c.len(), n);
    assert!(max_abs_diff(&c, &m) <= 1e-4);
}

#[test]
fn repeated_dispatches_are_bit_identical() {
    let (_, metal) = backends("t24");
    let days = elapsed(300);
    let first = metal
        .score_batch(&(0..300).collect::<Vec<_>>(), &days)
        .unwrap_or_default();
    assert_eq!(first.len(), 300);
    for _ in 0..10 {
        let next = metal
            .score_batch(&(0..300).collect::<Vec<_>>(), &days)
            .unwrap_or_default();
        assert_eq!(next, first);
    }
}

#[test]
fn rejects_invalid_batches_before_dispatch() {
    let (_, metal) = backends("f32");
    assert!(metal.score_batch(&[], &[]).is_ok_and(|s| s.is_empty()));
    assert!(matches!(
        metal.score_batch(&[1, 2], &[1.0]),
        Err(MataError::InvalidInput(_))
    ));
    assert!(matches!(
        metal.score_batch(&[1], &[f32::NEG_INFINITY]),
        Err(MataError::InvalidInput(_))
    ));
    assert!(matches!(
        metal.score_batch(&[1], &[-1.0]),
        Err(MataError::InvalidInput(_))
    ));
    let huge = mata_scheduler::SCORE_BATCH_MAX + 1;
    assert!(matches!(
        metal.score_batch(&vec![0; huge], &vec![1.0; huge]),
        Err(MataError::BoundExceeded { .. })
    ));
}
