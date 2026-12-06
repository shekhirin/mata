//! RWKV-Instant ranking under clock skew between devices.
//!
//! A peer whose clock runs ahead syncs reviews timestamped in this device's future, so the
//! local clock can sit days behind the latest answer in `revlog`.
//!
//! Invariant: ranking at any local time, behind or ahead of the newest review, succeeds and
//! scores every candidate exactly once with a finite recall inside the model's clamp; and
//! the incrementally advanced engine scores bit-identically to a fresh one.

use mata_core::collection::TemplateSpec;
use mata_core::{Collection, DeterministicClock, DeterministicRng, MataResult, NewNote, Rng};
use mata_scheduler::{
    CardScore, ComputeBackend, Rating, RwkvEngine, SchedulerConfig, rank_instant, review_card,
};

use crate::sync_dst::{sim_bundle, sim_cpu};

const BASE_MS: i64 = 1_700_000_000_000;
const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;
/// The instant head's clamp (`CardScore::retrievability`).
const RECALL_MIN: f32 = 1e-5;
const RECALL_MAX: f32 = 1.0 - 1e-5;

type Rank = fn(
    &Collection,
    &mut RwkvEngine,
    &dyn ComputeBackend,
    &[i64],
    i64,
    &SchedulerConfig,
) -> MataResult<Vec<CardScore>>;

fn err<E: std::fmt::Display>(ctx: &str) -> impl FnOnce(E) -> String + '_ {
    move |e| format!("{ctx}: {e}")
}

fn collection(cards: usize) -> Result<(Collection, Vec<i64>), String> {
    let clock = DeterministicClock::new(BASE_MS);
    let mut col = Collection::open_in_memory(&clock).map_err(err("open"))?;
    let deck = col.create_deck("Skew", &clock).map_err(err("deck"))?;
    let nt = col
        .create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".into(),
                qfmt: "{{Front}}".into(),
                afmt: "{{Back}}".into(),
            }],
            &clock,
        )
        .map_err(err("notetype"))?;
    let mut rng = DeterministicRng::from_seed(7);
    let mut ids = Vec::with_capacity(cards);
    for i in 0..cards {
        let fields = [format!("w{i}"), format!("m{i}")];
        let (_, added) = col
            .add_note(
                &NewNote {
                    deck_id: deck.id,
                    notetype_id: nt.id,
                    fields: &fields,
                    tags: &[],
                    allow_duplicate: true,
                },
                &DeterministicClock::new(BASE_MS + i as i64),
                &mut rng,
            )
            .map_err(err("add note"))?;
        ids.push(added.first().ok_or("note added no card")?.id);
    }
    Ok((col, ids))
}

fn check(seed: u64, rank: Rank) -> Result<(), String> {
    let mut rng = DeterministicRng::from_seed(seed ^ 0x5CE3_0000_0000_0001);
    let bundle = sim_bundle()?;
    let cpu = sim_cpu()?;
    let config = SchedulerConfig::default();
    // Forward passes dominate; a few rounds of a small deck cover the skew space.
    for round in 0..4 {
        let (mut col, cards) = collection(2 + rng.next_range_u64(3) as usize)?;
        let mut engine = RwkvEngine::new(bundle).map_err(err("engine"))?;
        let mut at = BASE_MS + HOUR_MS;
        for _ in 0..1 + rng.next_range_u64(10) {
            // Gaps of up to three days: same-day repeats and day rollovers both occur.
            at += 1_000 + rng.next_range_u64((3 * DAY_MS) as u64) as i64;
            let card = cards[rng.next_range_u64(cards.len() as u64) as usize];
            let rating = Rating::ALL[rng.next_range_u64(4) as usize];
            review_card(&mut col, &mut engine, card, rating, at, 2_000, &config)
                .map_err(err("review"))?;
        }
        // Anywhere from just after the cards were created to a day past the newest review:
        // mostly behind it, as on a device whose clock lags a peer's.
        let now = BASE_MS + 1 + rng.next_range_u64((at - BASE_MS + DAY_MS) as u64) as i64;
        let describe = || format!("seed {seed} round {round}: now {now}, newest review {at}");
        let live = rank(&col, &mut engine, cpu, &cards, now, &config)
            .map_err(|e| format!("{}: rank failed: {e}", describe()))?;
        let mut ids: Vec<i64> = live.iter().map(|s| s.card_id).collect();
        ids.sort_unstable();
        if ids != cards {
            return Err(format!(
                "{}: ranked {ids:?}, expected {cards:?}",
                describe()
            ));
        }
        if let Some(bad) = live
            .iter()
            .find(|s| !(RECALL_MIN..=RECALL_MAX).contains(&s.retrievability))
        {
            return Err(format!("{}: card scored {bad:?}", describe()));
        }
        let mut fresh = RwkvEngine::new(bundle).map_err(err("engine"))?;
        let resumed = rank(&col, &mut fresh, cpu, &cards, now, &config)
            .map_err(|e| format!("{}: fresh rank failed: {e}", describe()))?;
        let bits = |s: &[CardScore]| -> Vec<(i64, u32)> {
            s.iter()
                .map(|s| (s.card_id, s.retrievability.to_bits()))
                .collect()
        };
        if bits(&live) != bits(&resumed) {
            return Err(format!(
                "{}: live engine {live:?} diverged from a fresh one {resumed:?}",
                describe()
            ));
        }
    }
    Ok(())
}

pub fn run_instant_clock_skew(seed: u64) -> Result<(), String> {
    check(seed, rank_instant)
}

/// The bug this pins: ranking refused whenever the local clock lagged a synced review,
/// which emptied the review queue on every device behind a fast peer.
pub fn canary_instant_clock_skew_refused_detected() -> Result<(), String> {
    fn refuses_lagging_clock(
        col: &Collection,
        engine: &mut RwkvEngine,
        backend: &dyn ComputeBackend,
        cards: &[i64],
        now_ms: i64,
        config: &SchedulerConfig,
    ) -> MataResult<Vec<CardScore>> {
        let newest: i64 = col
            .anki_connection()
            .query_row("SELECT COALESCE(MAX(id), 0) FROM revlog", [], |r| r.get(0))
            .map_err(mata_core::MataError::from)?;
        if now_ms < newest {
            return Err(mata_core::MataError::InvalidInput(format!(
                "now {now_ms} is before the newest review {newest}"
            )));
        }
        rank_instant(col, engine, backend, cards, now_ms, config)
    }
    for seed in 0..8 {
        if check(seed, refuses_lagging_clock).is_err() {
            return Ok(());
        }
    }
    Err(
        "canary_instant_clock_skew_refused_detected: a ranker refusing lagging clocks passed"
            .into(),
    )
}
