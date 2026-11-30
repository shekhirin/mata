/// Deterministic time source injected into core crates.
/// Never call `SystemTime::now()` or `Instant::now()` directly in deterministic code.
pub trait Clock {
    fn now_epoch_ms(&self) -> i64;

    fn now_epoch_secs(&self) -> i64 {
        self.now_epoch_ms() / 1_000
    }
}

/// Deterministic pseudorandom number source injected into core crates.
pub trait Rng {
    fn next_u64(&mut self) -> u64;

    fn next_range_u64(&mut self, bound: u64) -> u64 {
        assert!(bound > 0, "rng bound must be strictly positive");
        self.next_u64() % bound
    }
}

/// Deterministic Anki-compatible millisecond ID generator (strictly monotonic).
pub trait IdGenerator {
    fn next_id(&mut self, clock: &dyn Clock) -> i64;
}

#[derive(Debug, Clone)]
pub struct DeterministicClock {
    now_ms: i64,
}

impl DeterministicClock {
    pub fn new(start_epoch_ms: i64) -> Self {
        assert!(start_epoch_ms >= 0, "clock epoch_ms must be non-negative");
        Self {
            now_ms: start_epoch_ms,
        }
    }

    pub fn advance_ms(&mut self, delta_ms: i64) {
        assert!(delta_ms >= 0, "clock advance delta_ms must be non-negative");
        let Some(next) = self.now_ms.checked_add(delta_ms) else {
            panic!("deterministic clock overflow");
        };
        self.now_ms = next;
    }
}

impl Clock for DeterministicClock {
    fn now_epoch_ms(&self) -> i64 {
        self.now_ms
    }
}

/// SplitMix64 PRNG — fast, zero-dependency, bit-identical across all platforms.
#[derive(Debug, Clone)]
pub struct DeterministicRng {
    state: u64,
}

impl DeterministicRng {
    pub fn from_seed(seed: u64) -> Self {
        Self { state: seed }
    }
}

impl Rng for DeterministicRng {
    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

#[derive(Debug, Default, Clone)]
pub struct MonotonicIdGenerator {
    last_id: i64,
}

impl MonotonicIdGenerator {
    pub fn ensure_floor(&mut self, floor_id: i64) {
        if floor_id > self.last_id {
            self.last_id = floor_id;
        }
    }
}

impl IdGenerator for MonotonicIdGenerator {
    fn next_id(&mut self, clock: &dyn Clock) -> i64 {
        let candidate = clock.now_epoch_ms();
        let next = if candidate > self.last_id {
            candidate
        } else {
            let Some(incremented) = self.last_id.checked_add(1) else {
                panic!("monotonic id generator overflow");
            };
            incremented
        };
        assert!(
            next > self.last_id,
            "generated id must be strictly increasing"
        );
        self.last_id = next;
        next
    }
}
