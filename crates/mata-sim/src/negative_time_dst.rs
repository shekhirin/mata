//! RWKV-Instant ranking over revlog rows with negative answer times.
//!
//! A device whose clock jumped backwards mid-answer writes a negative `revlog.time`, and
//! sync carries the row everywhere. Anki's database check zeroes such rows only when run.
//!
//! Invariant: ranking over a history where any reviews carry negative durations succeeds and
//! scores every candidate exactly once with a finite recall inside the model's clamp, the
//! scores equal those of the same history with those durations at 0 ms, and the
//! incrementally advanced engine scores bit-identically to a fresh one.

use mata_core::collection::TemplateSpec;
use mata_core::{
    Collection, DeterministicClock, DeterministicRng, MataError, MataResult, NewNote, Rng,
};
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
/// `revlog.time` is a 32-bit column in Anki, so this spans every negative value it holds.
const TIME_MIN: i64 = i32::MIN as i64;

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
    let deck = col.create_deck("Times", &clock).map_err(err("deck"))?;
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
    let mut rng = DeterministicRng::from_seed(11);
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

fn set_time(col: &Collection, review_id: i64, time: i64) -> Result<(), String> {
    col.anki_connection()
        .execute(
            "UPDATE revlog SET time = ?1 WHERE id = ?2",
            (time, review_id),
        )
        .map_err(err("set revlog time"))?;
    Ok(())
}

fn bits(scores: &[CardScore]) -> Vec<(i64, u32)> {
    scores
        .iter()
        .map(|s| (s.card_id, s.retrievability.to_bits()))
        .collect()
}

fn check(seed: u64, rank: Rank) -> Result<(), String> {
    let mut rng = DeterministicRng::from_seed(seed ^ 0x7E61_0000_0000_0001);
    let bundle = sim_bundle()?;
    let cpu = sim_cpu()?;
    let config = SchedulerConfig::default();
    // Forward passes dominate; a few rounds of a small deck cover the corruption space.
    for round in 0..4 {
        let (mut col, cards) = collection(2 + rng.next_range_u64(3) as usize)?;
        let mut engine = RwkvEngine::new(bundle).map_err(err("engine"))?;
        let mut at = BASE_MS + HOUR_MS;
        for _ in 0..1 + rng.next_range_u64(10) {
            at += 1_000 + rng.next_range_u64((2 * DAY_MS) as u64) as i64;
            let card = cards[rng.next_range_u64(cards.len() as u64) as usize];
            let rating = Rating::ALL[rng.next_range_u64(4) as usize];
            review_card(&mut col, &mut engine, card, rating, at, 2_000, &config)
                .map_err(err("review"))?;
        }
        let review_ids: Vec<i64> = {
            let conn = col.anki_connection();
            let mut stmt = conn
                .prepare("SELECT id FROM revlog ORDER BY id")
                .map_err(err("revlog"))?;
            let rows = stmt.query_map([], |r| r.get(0)).map_err(err("revlog"))?;
            rows.collect::<Result<_, _>>().map_err(err("revlog"))?
        };
        // At least one corrupted row; -10 ms and above were always finite, so bias toward
        // the NaN range while still covering the edge.
        let mut corrupted = Vec::new();
        for (i, &id) in review_ids.iter().enumerate() {
            if i == 0 || rng.next_range_u64(2) == 0 {
                let time = match rng.next_range_u64(4) {
                    0 => -1 - rng.next_range_u64(10) as i64,
                    1 => TIME_MIN,
                    _ => -11 - rng.next_range_u64((-11 - TIME_MIN) as u64) as i64,
                };
                set_time(&col, id, time)?;
                corrupted.push((id, time));
            }
        }
        let now = at + rng.next_range_u64(DAY_MS as u64) as i64;
        let describe = || format!("seed {seed} round {round}: revlog times {corrupted:?}");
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
        if bits(&live) != bits(&resumed) {
            return Err(format!(
                "{}: live engine {live:?} diverged from a fresh one {resumed:?}",
                describe()
            ));
        }
        for &(id, _) in &corrupted {
            set_time(&col, id, 0)?;
        }
        let mut zeroed_engine = RwkvEngine::new(bundle).map_err(err("engine"))?;
        let zeroed = rank(&col, &mut zeroed_engine, cpu, &cards, now, &config)
            .map_err(|e| format!("{}: zeroed rank failed: {e}", describe()))?;
        if bits(&resumed) != bits(&zeroed) {
            return Err(format!(
                "{}: scored {resumed:?}, but the same history at 0 ms scores {zeroed:?}",
                describe()
            ));
        }
    }
    Ok(())
}

pub fn run_instant_negative_answer_time(seed: u64) -> Result<(), String> {
    check(seed, rank_instant)
}

/// The bug this pins: the duration input was `ln(10 + ms)` unclamped, so one revlog row
/// below -10 ms made the model refuse a non-finite feature and ranking failed for the whole
/// collection. This ranker reproduces that refusal on top of the fixed one.
pub fn canary_instant_negative_answer_time_detected() -> Result<(), String> {
    fn refuses_negative_times(
        col: &Collection,
        engine: &mut RwkvEngine,
        backend: &dyn ComputeBackend,
        cards: &[i64],
        now_ms: i64,
        config: &SchedulerConfig,
    ) -> MataResult<Vec<CardScore>> {
        let poisoned: bool = col
            .anki_connection()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM revlog WHERE time < -10)",
                [],
                |r| r.get(0),
            )
            .map_err(MataError::from)?;
        if poisoned {
            return Err(MataError::InvalidInput(
                "RWKV features: value 8 is not finite".into(),
            ));
        }
        rank_instant(col, engine, backend, cards, now_ms, config)
    }
    for seed in 0..8 {
        if check(seed, refuses_negative_times).is_err() {
            return Ok(());
        }
    }
    Err(
        "canary_instant_negative_answer_time_detected: a ranker refusing negative answer times passed"
            .into(),
    )
}
