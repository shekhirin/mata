//! The apps' study session end to end: `mata-ffi`'s exported API (the calls MataMac and
//! MataIOS make) over a real on-disk collection, with the RWKV model on the CPU reference.
//!
//! Each seed builds a random deck tree (Basic and reversed notes, per-deck new limits,
//! paused decks) and then interleaves: answering whatever the session shows next with a
//! random rating, answer-then-undo, a later undo, suspending, burying and restoring cards,
//! pausing decks, time-zone changes, model preparation, and clock jumps of seconds to days.
//!
//! Invariants, checked against the raw collection (`MataCollection::study_view`) after
//! every step, for the collection-wide session and a random deck's session:
//! - the queue (cards shown now plus learning cards spacing holds back) has no card twice,
//!   only cards in the session's decks (paused decks left out of the collection session),
//!   and each queued as what it is (new / learning or day-learning / review), never buried
//!   or suspended; held cards are learning cards;
//! - every count the apps show for it agrees: `ReviewSession::counts`, the counts on
//!   `next_card`, `study_overview`, and the deck list's row for the deck;
//! - the learning count is exactly the intraday learning cards due within the learn-ahead
//!   window plus the day-learning cards due today, however spacing splits them;
//! - the session reports done (`next_card` is `None`) only when nothing is left: no
//!   queued or held card, no learning card due now;
//! - `next_card` shows the queue's first card;
//! - an answer leaves the card in the queue the answer reported; undo restores the card
//!   exactly, and an immediate undo, once the model has caught up, the exact queue (order
//!   and recall scores) the session had before the answer;
//! - cards buried on an earlier study day are unburied once a queue is built today. A
//!   time-zone change can move the study day back; upstream then keeps `lastUnburied` at
//!   the later day and unburies only past it, so a bury counts from the latest day a queue
//!   was built on;
//! - the whole run (every queue, count and answer) replays bit-identically from its seed.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use mata_core::{Clock, DeterministicRng, Rng};
use mata_ffi::simulation::StudyView;
use mata_ffi::{
    CardInfo, CardQueue, MataCollection, NewNoteInput, QueueCounts, QueueKind, QueuedCard, Rating,
    StudyScope,
};

const BASE_MS: i64 = 1_700_000_000_000;
const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const DAY_MS: i64 = 24 * HOUR_MS;
/// Deck names the trees are drawn from; `::` nesting as Anki spells it.
const DECK_NAMES: &[&str] = &[
    "Lang",
    "Lang::Kanji",
    "Lang::Kanji::N5",
    "Lang::Vocab",
    "Geo",
];
const STEPS: u64 = 64;

/// A deliberately broken reading of the session, standing in for the bugs the invariants
/// exist to catch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// Counts taken from the cards shown now, leaving out the ones spacing holds back.
    CountsSkipHeld,
    /// The session reports done while only learning cards are left.
    FinishesWithLearningLeft,
    /// Undo reports success without restoring the card.
    UndoLost,
    /// Something outside the seed (here a process-wide counter) leaks into the run.
    Nondeterministic,
}

#[derive(Clone)]
struct SimClock(Arc<AtomicI64>);

impl Clock for SimClock {
    fn now_epoch_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// A run's collection directory, removed when the run ends.
struct RunDir(PathBuf);

impl RunDir {
    fn new(seed: u64, run: u32) -> Result<Self, String> {
        // Only the location differs between processes and threads; nothing in the run
        // reads it.
        let dir = std::env::temp_dir().join(format!(
            "mata-sim-study-{seed}-{run}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).map_err(|e| format!("clear {}: {e}", dir.display()))?;
        }
        Ok(Self(dir))
    }
}

impl Drop for RunDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn err<E: std::fmt::Debug>(ctx: &'static str) -> impl FnOnce(E) -> String {
    move |e| format!("{ctx}: {e:?}")
}

struct Run {
    seed: u64,
    fault: Option<Fault>,
    rng: DeterministicRng,
    now: Arc<AtomicI64>,
    col: Arc<MataCollection>,
    trace: Vec<String>,

    /// The study day cards were last buried on, until they are restored.
    buried_on: Option<i64>,
    /// The latest study day a queue was built on (and so buried cards came back on).
    latest_day: i64,
    /// The latest answer and its card as it was before, while nothing else touched it.
    undoable: Option<CardInfo>,
}

fn rating(rng: &mut DeterministicRng) -> Rating {
    match rng.next_range_u64(10) {
        0..=1 => Rating::Again,
        2 => Rating::Hard,
        3..=8 => Rating::Good,
        _ => Rating::Easy,
    }
}

fn counts_of<'a>(queue: impl IntoIterator<Item = &'a QueuedCard>) -> QueueCounts {
    let mut counts = QueueCounts {
        new_count: 0,
        learn_count: 0,
        review_count: 0,
    };
    for q in queue {
        match q.kind {
            QueueKind::New => counts.new_count += 1,
            QueueKind::Learning => counts.learn_count += 1,
            QueueKind::Review => counts.review_count += 1,
        }
    }
    counts
}

fn kind_matches(kind: &QueueKind, queue: CardQueue) -> bool {
    match kind {
        QueueKind::New => queue == CardQueue::New,
        QueueKind::Learning => matches!(queue, CardQueue::Learning | CardQueue::DayLearning),
        QueueKind::Review => queue == CardQueue::Review,
    }
}

fn deck_in_scope(view: &StudyView, scope: StudyScope, deck_id: i64) -> bool {
    let name_of = |id: i64| view.decks.iter().find(|(d, _)| *d == id).map(|(_, n)| n);
    let Some(name) = name_of(deck_id) else {
        return false;
    };
    let under = |root: &str| name == root || name.starts_with(&format!("{root}::"));
    match scope {
        StudyScope::Deck { deck_id: root } => name_of(root).is_some_and(|r| under(r)),
        StudyScope::Collection => !view
            .paused
            .iter()
            .filter_map(|&p| name_of(p))
            .any(|p| under(p)),
    }
}

impl Run {
    async fn new(seed: u64, dir: &RunDir, fault: Option<Fault>) -> Result<Self, String> {
        let mut rng = DeterministicRng::from_seed(seed ^ 0x57D7_5E55_0000_0001);
        // Start anywhere in the day so rollovers land at different points of a run.
        let now = Arc::new(AtomicI64::new(
            BASE_MS + rng.next_range_u64(DAY_MS as u64) as i64,
        ));
        let col =
            MataCollection::open_simulated(dir.0.clone(), Box::new(SimClock(now.clone())), seed)
                .map_err(err("open"))?;
        let mut run = Self {
            seed,
            fault,
            rng,
            now,
            col,
            trace: Vec::new(),
            buried_on: None,
            latest_day: 0,
            undoable: None,
        };
        run.populate().await?;
        Ok(run)
    }

    async fn populate(&mut self) -> Result<(), String> {
        let mut decks = vec![1i64];
        for name in DECK_NAMES {
            if self.rng.next_range_u64(3) != 0 {
                decks.push(
                    self.col
                        .create_deck((*name).to_string())
                        .await
                        .map_err(err("create deck"))?,
                );
            }
        }
        let notetypes = self.col.notetypes().await.map_err(err("notetypes"))?;
        let by_name = |name: &str| notetypes.iter().find(|n| n.name == name).map(|n| n.id);
        let basic = by_name("Basic").ok_or("no Basic notetype")?;
        let reversed = by_name("Basic (and reversed card)").ok_or("no reversed notetype")?;
        for i in 0..4 + self.rng.next_range_u64(16) {
            let deck_id = decks[self.rng.next_range_u64(decks.len() as u64) as usize];
            let notetype_id = if self.rng.next_range_u64(3) == 0 {
                reversed
            } else {
                basic
            };
            self.col
                .add_note(NewNoteInput {
                    deck_id,
                    notetype_id,
                    fields: vec![format!("front {i}"), format!("back {i}")],
                    tags: Vec::new(),
                    allow_duplicate: false,
                })
                .await
                .map_err(err("add note"))?;
            self.tick(1_000);
        }
        for &deck in &decks {
            if self.rng.next_range_u64(3) == 0 {
                let limit = self.rng.next_range_u64(6) as u32;
                self.col
                    .set_deck_new_limit(deck, Some(limit))
                    .await
                    .map_err(err("new limit"))?;
            }
        }
        Ok(())
    }

    fn tick(&self, ms: i64) {
        self.now.fetch_add(ms, Ordering::SeqCst);
    }

    fn fail(&self, step: u64, what: String) -> String {
        format!(
            "seed {} step {step}: {what}\n  trace tail: {:?}",
            self.seed,
            &self.trace[self.trace.len().saturating_sub(6)..]
        )
    }

    async fn random_scope(&mut self, view: &StudyView) -> StudyScope {
        if self.rng.next_range_u64(2) == 0 {
            StudyScope::Collection
        } else {
            let (id, _) = view.decks[self.rng.next_range_u64(view.decks.len() as u64) as usize];
            StudyScope::Deck { deck_id: id }
        }
    }

    async fn view(&self) -> Result<StudyView, String> {
        self.col.study_view().await.map_err(err("study view"))
    }

    /// Checks every invariant for `scope` and returns its queue (shown, then held).
    async fn check(
        &mut self,
        step: u64,
        scope: StudyScope,
    ) -> Result<(Vec<QueuedCard>, Vec<QueuedCard>), String> {
        let session = self
            .col
            .study_session(scope)
            .await
            .map_err(err("study session"))?;
        let (cards, held) = self
            .col
            .study_queue(scope)
            .await
            .map_err(err("study queue"))?;
        let view = self.view().await?;
        let card = |id: i64| view.cards.iter().find(|c| c.id == id);
        let mut seen = BTreeSet::new();
        for (q, is_held) in cards
            .iter()
            .map(|q| (q, false))
            .chain(held.iter().map(|q| (q, true)))
        {
            if !seen.insert(q.card_id) {
                return Err(self.fail(step, format!("{scope:?} queues card {} twice", q.card_id)));
            }
            let c = card(q.card_id)
                .ok_or_else(|| self.fail(step, format!("queued card {} is gone", q.card_id)))?;
            if !deck_in_scope(&view, scope, c.deck_id) {
                return Err(self.fail(step, format!("{scope:?} queues {c:?} from outside it")));
            }
            if !kind_matches(&q.kind, c.queue) || (is_held && q.kind != QueueKind::Learning) {
                return Err(self.fail(
                    step,
                    format!("{scope:?} queues {c:?} as {:?} (held: {is_held})", q.kind),
                ));
            }
        }

        let total = counts_of(cards.iter().chain(&held));
        let mut counts = session.counts().await.map_err(err("counts"))?;
        let mut next = session.next_card().await.map_err(err("next card"))?;
        match self.fault {
            Some(Fault::CountsSkipHeld) => {
                counts = counts_of(&cards);
                if let Some(n) = next.as_mut() {
                    n.counts = counts;
                }
            }
            Some(Fault::FinishesWithLearningLeft)
                if cards.iter().all(|q| q.kind == QueueKind::Learning) =>
            {
                next = None;
            }
            _ => {}
        }
        let overview = self
            .col
            .study_overview(scope)
            .await
            .map_err(err("overview"))?
            .counts;
        let mut shown = vec![("session", counts), ("overview", overview)];
        if let Some(n) = &next {
            shown.push(("next card", n.counts));
        }
        if let StudyScope::Deck { deck_id } = scope
            && let Some(row) = self
                .col
                .decks()
                .await
                .map_err(err("decks"))?
                .into_iter()
                .find(|d| d.id == deck_id)
        {
            shown.push((
                "deck list",
                QueueCounts {
                    new_count: row.new_count,
                    learn_count: row.learn_count,
                    review_count: row.review_count,
                },
            ));
        }
        for (what, c) in &shown {
            if *c != total {
                return Err(self.fail(
                    step,
                    format!("{scope:?}: {what} shows {c:?}, the queue holds {total:?}"),
                ));
            }
        }

        let now_secs = view.now_ms.div_euclid(1000);
        let learning_due: Vec<&CardInfo> = view
            .cards
            .iter()
            .filter(|c| deck_in_scope(&view, scope, c.deck_id))
            .filter(|c| match c.queue {
                CardQueue::Learning => c.due <= now_secs + view.learn_ahead_secs,
                CardQueue::DayLearning => c.due <= view.today,
                _ => false,
            })
            .collect();
        if counts.learn_count as usize != learning_due.len() {
            return Err(self.fail(
                step,
                format!(
                    "{scope:?}: learning count {} but {} learning cards are due: {learning_due:?}",
                    counts.learn_count,
                    learning_due.len()
                ),
            ));
        }
        match &next {
            None => {
                let due_now = learning_due.iter().any(|c| match c.queue {
                    CardQueue::Learning => c.due <= now_secs,
                    _ => true,
                });
                if !cards.is_empty() || !held.is_empty() || due_now {
                    return Err(self.fail(
                        step,
                        format!(
                            "{scope:?} reports done with {cards:?} queued, {held:?} held, \
                             learning due {learning_due:?}"
                        ),
                    ));
                }
            }
            Some(n) => {
                if cards.first().map(|q| q.card_id) != Some(n.queued.card_id) {
                    return Err(self.fail(
                        step,
                        format!(
                            "{scope:?} shows {:?}, its queue starts {:?}",
                            n.queued,
                            cards.first()
                        ),
                    ));
                }
            }
        }

        if let Some(day) = self.buried_on
            && view.today > day
            && let Some(c) = view
                .cards
                .iter()
                .find(|c| matches!(c.queue, CardQueue::UserBuried | CardQueue::SchedulerBuried))
        {
            return Err(self.fail(
                step,
                format!(
                    "{c:?} is still buried on day {}, buried on day {day}",
                    view.today
                ),
            ));
        }

        self.latest_day = self.latest_day.max(view.today);

        let mut line = format!("{step} day {} {scope:?} {total:?} q=", view.today);
        for q in cards.iter().chain(&held) {
            line.push_str(&format!(
                "{}:{:?}:{:?},",
                q.card_id,
                q.kind,
                q.retrievability.map(f32::to_bits)
            ));
        }
        if self.fault == Some(Fault::Nondeterministic) {
            static LEAK: AtomicU64 = AtomicU64::new(0);
            line.push_str(&format!(" leak={}", LEAK.fetch_add(1, Ordering::SeqCst)));
        }
        self.trace.push(line);
        Ok((cards, held))
    }

    async fn undo(&mut self, step: u64) -> Result<(), String> {
        let Some(before) = self.undoable.take() else {
            return Ok(());
        };
        let session = self
            .col
            .study_session(StudyScope::Collection)
            .await
            .map_err(err("session"))?;
        if self.fault != Some(Fault::UndoLost) {
            let undone = session.undo().await.map_err(err("undo"))?;
            if undone.card.id != before.id {
                return Err(self.fail(
                    step,
                    format!(
                        "undo restored card {}, the last answer was {}",
                        undone.card.id, before.id
                    ),
                ));
            }
        }
        let after = self.view().await?;
        let restored = after.cards.iter().find(|c| c.id == before.id);
        if restored != Some(&before) {
            return Err(self.fail(
                step,
                format!("undo left {restored:?}, the card was {before:?}"),
            ));
        }
        self.trace.push(format!("{step} undo {}", before.id));
        Ok(())
    }

    /// Answers what `scope` shows next; with `undo_now`, undoes it at once and expects the
    /// session exactly as it was.
    async fn answer(&mut self, step: u64, scope: StudyScope, undo_now: bool) -> Result<(), String> {
        if undo_now {
            // Past the ranking cache's window (`RankingCache`, one learn-ahead span), so
            // the queue below is ranked now and the rebuild after the undo must match it
            // bit for bit.
            let view = self.view().await?;
            self.tick(view.learn_ahead_secs * 1000 + 1);
            self.col
                .prepare_scheduler(None)
                .await
                .map_err(err("prepare"))?;
        }
        let (before, held_before) = self.check(step, scope).await?;
        let Some(first) = before.first() else {
            return Ok(());
        };
        let card_id = first.card_id;
        let view = self.view().await?;
        let snapshot = view
            .cards
            .iter()
            .find(|c| c.id == card_id)
            .cloned()
            .ok_or_else(|| self.fail(step, format!("card {card_id} is gone")))?;
        let rating = rating(&mut self.rng);
        let session = self
            .col
            .study_session(scope)
            .await
            .map_err(err("session"))?;
        let ms = 1_000 + self.rng.next_range_u64(20_000) as u32;
        let result = session
            .answer(card_id, rating, ms)
            .await
            .map_err(err("answer"))?;
        let after = self.view().await?;
        let card = after.cards.iter().find(|c| c.id == card_id);
        if card.map(|c| c.queue) != Some(result.queue)
            || card.map(|c| c.reps) != Some(snapshot.reps + 1)
        {
            return Err(self.fail(
                step,
                format!("answered {card_id} {rating:?}: reported {result:?}, card is {card:?}"),
            ));
        }
        self.trace.push(format!(
            "{step} answer {card_id} {rating:?} -> {:?} due {} ivl {}",
            result.queue, result.due, result.interval_secs
        ));
        self.undoable = Some(snapshot);
        if undo_now {
            self.undo(step).await?;
            self.col
                .prepare_scheduler(None)
                .await
                .map_err(err("prepare"))?;
            let (cards, held) = self.check(step, scope).await?;
            if cards != before || held != held_before {
                return Err(self.fail(
                    step,
                    format!(
                        "{scope:?} after answer+undo is {cards:?} / {held:?}, was \
                         {before:?} / {held_before:?}"
                    ),
                ));
            }
        }
        Ok(())
    }

    async fn step(&mut self, step: u64) -> Result<(), String> {
        let view = self.view().await?;
        let scope = self.random_scope(&view).await;
        match self.rng.next_range_u64(100) {
            0..=54 => {
                self.answer(step, scope, false).await?;
                // Mostly seconds to minutes between answers, as in a session.
                let gap = 1_000 + self.rng.next_range_u64((10 * MINUTE_MS) as u64) as i64;
                self.tick(gap);
            }
            55..=64 => self.answer(step, scope, true).await?,
            65..=69 => self.undo(step).await?,
            70..=77 => {
                // Hours to a day and a half (same-day gaps and rollovers), or up to two
                // weeks, so review intervals come due and RWKV ranks them.
                let span = if self.rng.next_range_u64(2) == 0 {
                    36 * HOUR_MS
                } else {
                    14 * DAY_MS
                };
                let gap = HOUR_MS + self.rng.next_range_u64(span as u64) as i64;
                self.tick(gap);
                self.trace.push(format!("{step} clock"));
            }
            78..=80 => {
                let offset = (self.rng.next_range_u64(53) as i32 - 24) * 1_800;
                self.col
                    .set_utc_offset(offset)
                    .await
                    .map_err(err("utc offset"))?;
                self.trace.push(format!("{step} utc {offset}"));
            }
            81..=88 => {
                let Some(c) = view
                    .cards
                    .get(self.rng.next_range_u64(view.cards.len().max(1) as u64) as usize)
                else {
                    return Ok(());
                };
                let ids = vec![c.id];
                let op = self.rng.next_range_u64(3);
                match op {
                    0 => {
                        self.col.bury_cards(ids).await.map_err(err("bury"))?;
                        self.buried_on
                            .get_or_insert(view.today.max(self.latest_day));
                    }
                    1 => {
                        self.col.suspend_cards(ids).await.map_err(err("suspend"))?;
                    }
                    _ => {
                        self.col.restore_cards(ids).await.map_err(err("restore"))?;
                    }
                }
                if self.undoable.as_ref().is_some_and(|u| u.id == c.id) {
                    self.undoable = None;
                }
                self.trace.push(format!("{step} card-op {op} {}", c.id));
            }
            89..=93 => {
                let (deck, _) =
                    view.decks[self.rng.next_range_u64(view.decks.len() as u64) as usize];
                let paused = !view.paused.contains(&deck);
                self.col
                    .set_deck_paused(deck, paused)
                    .await
                    .map_err(err("pause"))?;
                self.trace.push(format!("{step} pause {deck} {paused}"));
            }
            _ => {
                self.col
                    .prepare_scheduler(None)
                    .await
                    .map_err(err("prepare"))?;
                self.trace.push(format!("{step} prepare"));
            }
        }
        // Every step ends with both sessions checked.
        self.check(step, StudyScope::Collection).await?;
        let view = self.view().await?;
        let scope = self.random_scope(&view).await;
        self.check(step, scope).await?;
        // Burying is only pending until the day it was done on is over.
        if self.buried_on.is_some_and(|day| view.today > day) {
            self.buried_on = None;
        }
        Ok(())
    }
}

async fn run_once(seed: u64, run: u32, fault: Option<Fault>) -> Result<Vec<String>, String> {
    let dir = RunDir::new(seed, run)?;
    let mut sim = Run::new(seed, &dir, fault).await?;
    for step in 0..STEPS {
        sim.step(step).await?;
    }
    Ok(sim.trace)
}

fn check(seed: u64, fault: Option<Fault>) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .map_err(err("runtime"))?;
    runtime.block_on(async {
        let first = run_once(seed, 0, fault).await?;
        let second = run_once(seed, 1, fault).await?;
        if let Some(i) = (0..first.len().max(second.len())).find(|&i| first.get(i) != second.get(i))
        {
            return Err(format!(
                "seed {seed}: replay diverged at trace line {i}: {:?} vs {:?}",
                first.get(i),
                second.get(i)
            ));
        }
        Ok(())
    })
}

pub fn run_study_session(seed: u64) -> Result<(), String> {
    check(seed, None)
}

fn canary(name: &str, fault: Fault) -> Result<(), String> {
    for seed in 0..8 {
        if check(seed, Some(fault)).is_err() {
            return Ok(());
        }
    }
    Err(format!("{name}: {fault:?} passed 8 seeds"))
}

pub fn canary_study_session_counts_skip_held_detected() -> Result<(), String> {
    canary(
        "study_session_counts_skip_held_detected",
        Fault::CountsSkipHeld,
    )
}

pub fn canary_study_session_finishes_early_detected() -> Result<(), String> {
    canary(
        "study_session_finishes_early_detected",
        Fault::FinishesWithLearningLeft,
    )
}

pub fn canary_study_session_undo_lost_detected() -> Result<(), String> {
    canary("study_session_undo_lost_detected", Fault::UndoLost)
}

pub fn canary_study_session_nondeterminism_detected() -> Result<(), String> {
    canary(
        "study_session_nondeterminism_detected",
        Fault::Nondeterministic,
    )
}
