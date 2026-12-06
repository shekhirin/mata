use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use mata_core::{Clock, DeterministicClock, MataError};
use mata_sync::framing::{ORIGINAL_SIZE_HEADER_NAME, SYNC_HEADER_NAME};
use mata_sync::memory::InMemorySyncServer;
use mata_sync::{SyncEndpoint, SyncHeader, SyncRequest};

use crate::ankiconnect::{AnkiConnectGuiCallbacks, AnkiConnectSettings};
use crate::collection::{DayReviews, MataCollection};
use crate::error::MataFfiError;
use crate::scheduling::{QueueCounts, QueueKind, QueuedCard, Rating, StudyScope};
use crate::sync::{
    CollectionSyncOutcome, FeatureSupport, FullSyncDirection, HttpHeader, HttpResponse,
    ServerFeatures, StudyDaysInfo, StudyDaysSync, SyncCancellation, SyncHttpTransport,
    SyncProgress, SyncProgressListener, SyncSettings, SyncStage,
};
use crate::types::{CardFlag, CardKind, CardQueue, NewNoteInput, TagUsageInfo};

const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 86_400_000;
const DAY_SECS: i64 = 86_400;
/// 2023-11-14T22:13:20Z: fixed so day numbers are reproducible. With the default 4am
/// rollover in UTC, the next day starts at 04:00, 5h47m later.
const START_MS: i64 = 1_700_000_000_000;

#[derive(Clone)]
struct TestClock(Arc<AtomicI64>);

impl TestClock {
    fn advance_ms(&self, ms: i64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }

    fn advance_days(&self, days: i64) {
        self.advance_ms(days * DAY_MS);
    }
}

impl Clock for TestClock {
    fn now_epoch_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "mata-ffi-test-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }

    fn path(&self, sub: &str) -> PathBuf {
        self.0.join(sub)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open_at(path: PathBuf, clock: &TestClock) -> Result<MataCollection, MataFfiError> {
    MataCollection::open_with(path, Box::new(clock.clone()))
}

fn open(dir: &TempDir) -> Result<(MataCollection, TestClock), MataFfiError> {
    let clock = TestClock(Arc::new(AtomicI64::new(START_MS)));
    let col = open_at(dir.0.clone(), &clock)?;
    Ok((col, clock))
}

/// Writes the fork's same-day repeat spacing into the default preset, where AnkiWeb syncs
/// it (`other["jschoreels.rwkv"]`).
async fn set_repeat_spacing(
    col: &MataCollection,
    min_intervening_reviews: u32,
    min_elapsed_secs: u32,
) -> Result<(), MataFfiError> {
    col.worker
        .call(move |state| {
            let conn = state.col.anki_connection();
            let blob: Vec<u8> = conn
                .query_row("SELECT config FROM deck_config WHERE id = 1", [], |r| {
                    r.get(0)
                })
                .map_err(MataError::from)?;
            let mut cfg = mata_core::schema_proto::decode_deck_config(&blob)?;
            cfg.other = serde_json::to_vec(&serde_json::json!({
                "jschoreels.rwkv": {
                    "rwkv_review_min_intervening_reviews": min_intervening_reviews,
                    "rwkv_review_min_elapsed_secs": min_elapsed_secs,
                }
            }))
            .map_err(MataError::from)?;
            conn.execute(
                "UPDATE deck_config SET config = ?1 WHERE id = 1",
                [mata_core::schema_proto::encode_deck_config(&cfg)],
            )
            .map_err(MataError::from)?;
            Ok(())
        })
        .await
}

/// Anki's own queue rules, without the RWKV fork's repeat spacing (as the fork's tests do).
async fn without_repeat_spacing(col: &MataCollection) -> Result<(), MataFfiError> {
    set_repeat_spacing(col, 0, 0).await
}

async fn notetype_id(col: &MataCollection, name: &str) -> Result<i64, MataFfiError> {
    col.notetypes()
        .await?
        .into_iter()
        .find(|nt| nt.name == name)
        .map(|nt| nt.id)
        .ok_or_else(|| MataFfiError::not_found(name))
}

fn basic(deck_id: i64, notetype_id: i64, front: &str, back: &str) -> NewNoteInput {
    NewNoteInput {
        deck_id,
        notetype_id,
        fields: vec![front.to_string(), back.to_string()],
        tags: vec!["ffi".to_string()],
        allow_duplicate: false,
    }
}

async fn card(col: &MataCollection, id: i64) -> Result<crate::types::CardInfo, MataFfiError> {
    col.card(id)
        .await?
        .ok_or_else(|| MataFfiError::not_found(format!("card {id}")))
}

#[tokio::test]
async fn new_collection_has_stock_notetypes_and_survives_reopen() -> Result<(), MataFfiError> {
    let dir = TempDir::new("reopen");
    {
        let (col, _) = open(&dir)?;
        let names: Vec<String> = col.notetypes().await?.into_iter().map(|n| n.name).collect();
        assert!(names.contains(&"Basic".to_string()));
        assert!(names.contains(&"Cloze".to_string()));
        let basic_id = notetype_id(&col, "Basic").await?;
        col.add_note(basic(1, basic_id, "猫", "cat")).await?;
    }
    let (col, _) = open(&dir)?;
    let basics = col
        .notetypes()
        .await?
        .into_iter()
        .filter(|n| n.name == "Basic")
        .count();
    assert_eq!(basics, 1, "reopening must not re-add stock notetypes");
    assert_eq!(col.find_notes("猫".to_string()).await?.len(), 1);
    Ok(())
}

/// `(ivl, lastIvl, type, time)` of every revlog row, oldest first, read through a second
/// connection so the collection worker stays untouched.
fn revlog_rows(dir: &TempDir) -> Result<Vec<(i64, i64, i64, i64)>, MataFfiError> {
    let conn = mata_core::schema::open_anki_file(&dir.0.join("collection.anki2"))?;
    let mut stmt = conn
        .prepare("SELECT ivl, lastIvl, type, time FROM revlog ORDER BY id")
        .map_err(MataError::from)?;
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map_err(MataError::from)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(MataError::from)?);
    }
    Ok(out)
}

/// The default deck options: learning steps 1m 10m, then FSRS shadow review intervals.
#[tokio::test]
async fn learning_steps_then_reviews_with_undo() -> Result<(), MataFfiError> {
    let dir = TempDir::new("review");
    let (col, clock) = open(&dir)?;
    without_repeat_spacing(&col).await?;
    let deck = col.create_deck("Japanese::Vocab".to_string()).await?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let note = col
        .add_note(basic(deck, basic_id, "<b>食べる</b>", "to eat"))
        .await?;
    let card_id = note.card_ids[0];

    let rendered = col.render_card(card_id).await?;
    assert_eq!(rendered.question_html, "<b>食べる</b>");
    assert!(rendered.answer_html.contains("to eat"));

    let decks = col.decks().await?;
    let parent = decks
        .iter()
        .find(|d| d.name == "Japanese")
        .ok_or_else(|| MataFfiError::not_found("Japanese"))?;
    assert_eq!(parent.new_count, 1, "parent deck counts include subdecks");

    let session = col.review_session(parent.id).await?;
    let queue = session.queue(10).await?;
    assert_eq!(queue.len(), 1);
    assert_eq!((queue[0].card_id, queue[0].kind), (card_id, QueueKind::New));

    // Upstream: Again = first step, Hard = mean of the first two, Good = second step.
    let preview = session.preview(card_id).await?;
    assert_eq!(preview.again_secs, 60);
    assert_eq!(preview.hard_secs, 330);
    assert_eq!(preview.good_secs, 600);
    assert!(preview.easy_secs >= DAY_SECS, "Easy graduates");

    let step = session.answer(card_id, Rating::Good, 4_000).await?;
    assert_eq!(step.queue, CardQueue::Learning);
    assert_eq!(step.interval_secs, 600);
    let learning = card(&col, card_id).await?;
    assert_eq!(learning.kind, CardKind::Learning);
    // Due within the 20-minute learn-ahead window, so it is studied now.
    assert_eq!(session.queue(10).await?[0].kind, QueueKind::Learning);

    clock.advance_ms(10 * MINUTE_MS);
    let graduated = session.answer(card_id, Rating::Good, 3_000).await?;
    assert_eq!(graduated.queue, CardQueue::Review);
    assert_eq!(graduated.interval_secs % DAY_SECS, 0);
    let ivl_days = graduated.interval_secs / DAY_SECS;
    assert!(ivl_days >= 1);
    // A review card is queued by predicted recall, not by its shadow due date.
    let queued = session.queue(10).await?;
    assert!(
        queued
            .iter()
            .all(|q| q.kind == QueueKind::Review && q.retrievability.is_some_and(|r| r < 0.9))
    );

    clock.advance_days(ivl_days);
    let second = session.answer(card_id, Rating::Good, 3_000).await?;
    assert!(
        second.interval_secs > graduated.interval_secs,
        "FSRS grows on Good"
    );

    // A lapse enters relearning (10m step) and keeps a review interval for afterwards.
    clock.advance_days(second.interval_secs / DAY_SECS);
    let lapse = session.answer(card_id, Rating::Again, 2_000).await?;
    assert_eq!(
        (lapse.queue, lapse.interval_secs),
        (CardQueue::Learning, 600)
    );
    assert_eq!(card(&col, card_id).await?.kind, CardKind::Relearning);
    assert_eq!(card(&col, card_id).await?.lapses, 1);

    // Revlog rows carry upstream's encoding: (re)learning intervals as negative seconds,
    // reviews in days, `type` the state answered in, answer time capped at 60 s.
    let rows = revlog_rows(&dir)?;
    let graduated_days = graduated.interval_secs / DAY_SECS;
    let second_days = second.interval_secs / DAY_SECS;
    assert_eq!(
        rows,
        vec![
            (-600, 0, 0, 4_000),
            (graduated_days, -600, 0, 3_000),
            (second_days, graduated_days, 1, 3_000),
            (-600, second_days, 1, 2_000),
        ]
    );

    let undo = session.undo().await?;
    assert_eq!(undo.removed_revlog_id, lapse.revlog_id);
    assert_eq!(undo.card.kind, CardKind::Review);
    assert_eq!(card(&col, card_id).await?.lapses, 0);
    Ok(())
}

#[tokio::test]
async fn leech_reported_by_review_session_and_reverted_on_undo() -> Result<(), MataFfiError> {
    let dir = TempDir::new("leech");
    let (col, clock) = open(&dir)?;
    without_repeat_spacing(&col).await?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let note = col.add_note(basic(1, basic_id, "front", "back")).await?;
    let card_id = note.card_ids[0];
    let session = col.study_session(StudyScope::Collection).await?;

    // Graduate to review.
    session.answer(card_id, Rating::Easy, 2_000).await?;

    // Default preset has leech_threshold = 8, leech_action = TAG_ONLY.
    // Set lapses to 7 directly so the next Again triggers the first leech.
    {
        let conn = mata_core::schema::open_anki_file(&dir.0.join("collection.anki2"))?;
        conn.execute(
            "UPDATE cards SET lapses = 7, queue = 2, type = 2 WHERE id = ?1",
            [card_id],
        )
        .map_err(MataError::from)?;
    }
    clock.advance_days(10);
    let leeched = session.answer(card_id, Rating::Again, 2_000).await?;
    assert_eq!(leeched.leech, Some(crate::LeechAction::TagOnly));
    assert_eq!(leeched.queue, CardQueue::Learning);
    let tagged = col
        .note(note.id)
        .await?
        .ok_or_else(|| MataFfiError::not_found("note"))?;
    assert_eq!(tagged.tags, vec!["ffi".to_string(), "leech".to_string()]);

    session.undo().await?;
    let untagged = col
        .note(note.id)
        .await?
        .ok_or_else(|| MataFfiError::not_found("note"))?;
    assert_eq!(untagged.tags, vec!["ffi".to_string()]);

    // Switch deck config to SUSPEND and verify ReviewResult reports Suspend + CardQueue::Suspended.
    {
        let conn = mata_core::schema::open_anki_file(&dir.0.join("collection.anki2"))?;
        let mut cfg = mata_core::schema_proto::DeckConfigProto::default_preset();
        cfg.leech_action = mata_core::schema_proto::LEECH_ACTION_SUSPEND;
        conn.execute(
            "UPDATE deck_config SET config = ?1 WHERE id = 1",
            [mata_core::schema_proto::encode_deck_config(&cfg)],
        )
        .map_err(MataError::from)?;
    }
    let suspended = session.answer(card_id, Rating::Again, 2_000).await?;
    assert_eq!(suspended.leech, Some(crate::LeechAction::Suspend));
    assert_eq!(suspended.queue, CardQueue::Suspended);
    assert_eq!(card(&col, card_id).await?.queue, CardQueue::Suspended);

    session.undo().await?;
    assert_eq!(card(&col, card_id).await?.queue, CardQueue::Review);
    let restored = col
        .note(note.id)
        .await?
        .ok_or_else(|| MataFfiError::not_found("note"))?;
    assert_eq!(restored.tags, vec!["ffi".to_string()]);
    Ok(())
}

/// `cards.factor` follows upstream's SM-2 ease rules even though FSRS-5 and RWKV schedule:
/// Anki clients read it after sync, and a review card at 0 would get no interval growth
/// once a profile goes back to SM-2 (found by `mata-fuzz` `diff/answers`).
#[tokio::test]
async fn ease_factor_follows_upstream() -> Result<(), MataFfiError> {
    let dir = TempDir::new("ease");
    let (col, clock) = open(&dir)?;
    without_repeat_spacing(&col).await?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let note = col.add_note(basic(1, basic_id, "front", "back")).await?;
    let card_id = note.card_ids[0];
    let session = col.study_session(StudyScope::Collection).await?;
    let ease = |c: &crate::types::CardInfo| c.ease_permille;

    session.answer(card_id, Rating::Good, 3_000).await?;
    assert_eq!(
        ease(&card(&col, card_id).await?),
        0,
        "learning keeps no ease"
    );
    clock.advance_ms(10 * MINUTE_MS);
    let graduated = session.answer(card_id, Rating::Good, 3_000).await?;
    assert_eq!(ease(&card(&col, card_id).await?), 2_500, "initial ease");

    let mut expected = 2_500;
    let mut ivl = graduated.interval_secs / DAY_SECS;
    for (rating, delta) in [(Rating::Easy, 150), (Rating::Hard, -150), (Rating::Good, 0)] {
        clock.advance_days(ivl);
        let answered = session.answer(card_id, rating, 3_000).await?;
        expected += delta;
        assert_eq!(ease(&card(&col, card_id).await?), expected, "{rating:?}");
        ivl = answered.interval_secs / DAY_SECS;
    }
    // A lapse takes 200 and relearning keeps it.
    clock.advance_days(ivl);
    session.answer(card_id, Rating::Again, 3_000).await?;
    assert_eq!(ease(&card(&col, card_id).await?), expected - 200);
    clock.advance_ms(10 * MINUTE_MS);
    session.answer(card_id, Rating::Good, 3_000).await?;
    assert_eq!(ease(&card(&col, card_id).await?), expected - 200);
    let conn = mata_core::schema::open_anki_file(&dir.0.join("collection.anki2"))?;
    let factors: Vec<i64> = conn
        .prepare("SELECT factor FROM revlog ORDER BY id")
        .and_then(|mut stmt| stmt.query_map([], |r| r.get(0))?.collect())
        .map_err(MataError::from)?;
    assert_eq!(
        factors,
        vec![0, 2_500, 2_650, 2_500, 2_500, 2_300, 2_300],
        "revlog records the factor after each answer"
    );
    Ok(())
}

/// The collection session studies every deck not paused; deck limits cap their subtrees,
/// and the next-day forecast renews them without touching today.
#[tokio::test]
async fn collection_scope_skips_paused_decks_and_forecasts_tomorrow() -> Result<(), MataFfiError> {
    let dir = TempDir::new("collection-scope");
    let (col, clock) = open(&dir)?;
    without_repeat_spacing(&col).await?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let japanese = col.create_deck("Japanese".to_string()).await?;
    let kaishi = col.create_deck("Japanese::Kaishi".to_string()).await?;
    let lapis = col.create_deck("Japanese::Lapis".to_string()).await?;
    let spanish = col.create_deck("Spanish".to_string()).await?;
    for (deck, n) in [(kaishi, 3), (lapis, 3), (spanish, 2)] {
        for i in 0..n {
            col.add_note(basic(deck, basic_id, &format!("{deck}-{i}"), "back"))
                .await?;
        }
    }
    let new = |c: QueueCounts| (c.new_count, c.learn_count, c.review_count);
    let overview = col.study_overview(StudyScope::Collection).await?;
    assert_eq!(new(overview.counts), (8, 0, 0));
    assert_eq!(overview.estimated_secs, None, "no answers to time yet");

    col.set_deck_new_limit(japanese, Some(4)).await?;
    let overview = col.study_overview(StudyScope::Collection).await?;
    assert_eq!(
        new(overview.counts),
        (6, 0, 0),
        "Japanese caps Kaishi + Lapis at 4"
    );
    let kaishi_alone = col
        .study_overview(StudyScope::Deck { deck_id: kaishi })
        .await?;
    assert_eq!(
        new(kaishi_alone.counts),
        (3, 0, 0),
        "upstream v3 ignores limits above the studied deck"
    );

    col.set_deck_paused(spanish, true).await?;
    assert_eq!(
        new(col.study_overview(StudyScope::Collection).await?.counts),
        (4, 0, 0)
    );
    let decks = col.decks().await?;
    let info = |id: i64| decks.iter().find(|d| d.id == id).cloned();
    let spanish_info = info(spanish).ok_or_else(|| MataFfiError::not_found("Spanish"))?;
    assert!(spanish_info.paused);
    assert_eq!(
        (spanish_info.new_count, spanish_info.card_count),
        (2, 2),
        "paused decks still study on their own"
    );
    let japanese_info = info(japanese).ok_or_else(|| MataFfiError::not_found("Japanese"))?;
    assert_eq!(
        (
            japanese_info.card_count,
            japanese_info.new_per_day,
            japanese_info.paused
        ),
        (6, Some(4), false)
    );
    assert_eq!(
        info(kaishi).and_then(|d| d.new_per_day),
        Some(20),
        "preset limit"
    );

    let session = col.study_session(StudyScope::Collection).await?;
    let first = session.queue(1).await?[0].card_id;
    session.answer(first, Rating::Good, 4_000).await?;
    let today = col.study_overview(StudyScope::Collection).await?;
    assert_eq!(new(today.counts), (3, 1, 0));
    assert_eq!(today.estimated_secs, Some(16), "4 answers at the 4 s mean");

    clock.advance_ms(MINUTE_MS);
    let tomorrow = col.next_day_counts(StudyScope::Collection).await?;
    assert_eq!(
        new(tomorrow),
        (4, 1, 0),
        "renewed limit over the 5 new cards left, plus the learning card"
    );
    assert_eq!(
        new(col.study_overview(StudyScope::Collection).await?.counts),
        (3, 1, 0),
        "a forecast leaves today alone"
    );

    col.set_deck_paused(spanish, false).await?;
    assert_eq!(
        new(col.study_overview(StudyScope::Collection).await?.counts),
        (5, 1, 0)
    );
    assert!(matches!(
        col.set_deck_paused(999, true).await,
        Err(MataFfiError::NotFound { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn learn_ahead_cards_wait_behind_new_and_due_cards() -> Result<(), MataFfiError> {
    let dir = TempDir::new("learn-ahead");
    let (col, clock) = open(&dir)?;
    without_repeat_spacing(&col).await?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let first = col
        .add_note(basic(1, basic_id, "一", "one"))
        .await?
        .card_ids[0];
    let second = col
        .add_note(basic(1, basic_id, "二", "two"))
        .await?
        .card_ids[0];
    let third = col
        .add_note(basic(1, basic_id, "三", "three"))
        .await?
        .card_ids[0];
    let session = col.review_session(1).await?;

    // Good on a new card moves it to the 10m step: inside the 20m learn-ahead window,
    // but not due yet, so the other new cards come first (upstream intraday_ahead).
    session.answer(first, Rating::Good, 1_000).await?;
    let order: Vec<(i64, QueueKind)> = session
        .queue(10)
        .await?
        .iter()
        .map(|q| (q.card_id, q.kind))
        .collect();
    assert_eq!(
        order,
        vec![
            (second, QueueKind::New),
            (third, QueueKind::New),
            (first, QueueKind::Learning),
        ]
    );

    // Once the step is due it goes ahead of the main queue (upstream intraday_now).
    clock.advance_ms(10 * MINUTE_MS);
    let queue = session.queue(10).await?;
    assert_eq!(
        (queue[0].card_id, queue[0].kind),
        (first, QueueKind::Learning)
    );
    Ok(())
}

#[tokio::test]
async fn hidden_cards_leave_the_queue_and_buried_ones_return_next_day() -> Result<(), MataFfiError>
{
    let dir = TempDir::new("card-states");
    let (col, clock) = open(&dir)?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let buried = col
        .add_note(basic(1, basic_id, "一", "one"))
        .await?
        .card_ids[0];
    let suspended = col
        .add_note(basic(1, basic_id, "二", "two"))
        .await?
        .card_ids[0];
    let flagged = col
        .add_note(basic(1, basic_id, "三", "three"))
        .await?
        .card_ids[0];
    let session = col.review_session(1).await?;
    let queued = |q: Vec<QueuedCard>| q.iter().map(|c| c.card_id).collect::<Vec<_>>();
    assert_eq!(
        queued(session.queue(10).await?),
        vec![buried, suspended, flagged]
    );

    assert_eq!(col.bury_cards(vec![buried, buried]).await?, 1);
    assert_eq!(col.suspend_cards(vec![suspended]).await?, 1);
    assert_eq!(col.set_card_flag(vec![flagged], CardFlag::Purple).await?, 1);
    assert_eq!(queued(session.queue(10).await?), vec![flagged]);
    assert_eq!(col.decks().await?[0].new_count, 1);
    assert_eq!(card(&col, buried).await?.queue, CardQueue::UserBuried);
    assert_eq!(card(&col, flagged).await?.flags, 7);

    // The next study day the buried card is back; the suspended one waits for restore.
    clock.advance_days(1);
    assert_eq!(queued(session.queue(10).await?), vec![buried, flagged]);
    assert_eq!(col.restore_cards(vec![suspended, flagged]).await?, 1);
    assert_eq!(
        queued(session.queue(10).await?),
        vec![buried, suspended, flagged]
    );
    Ok(())
}

#[tokio::test]
async fn daily_limits_follow_deck_options() -> Result<(), MataFfiError> {
    let dir = TempDir::new("limits");
    let (col, clock) = open(&dir)?;
    let basic_id = notetype_id(&col, "Basic").await?;
    for i in 0..25 {
        col.add_note(basic(1, basic_id, &format!("w{i}"), "x"))
            .await?;
    }
    // Answers get ids after the notes', which share the clock's millisecond.
    clock.advance_ms(MINUTE_MS);
    let session = col.review_session(1).await?;
    let queue = session.queue(100).await?;
    assert_eq!(
        queue.len(),
        20,
        "default options introduce 20 new cards a day"
    );

    // Introducing a card consumes today's allowance.
    session
        .answer(queue[0].card_id, Rating::Easy, 1_000)
        .await?;
    let after = session.queue(100).await?;
    assert_eq!(
        after.iter().filter(|q| q.kind == QueueKind::New).count(),
        19
    );
    assert_eq!(col.decks().await?[0].new_count, 19);
    Ok(())
}

#[tokio::test]
async fn utc_offset_moves_the_day_boundary() -> Result<(), MataFfiError> {
    let dir = TempDir::new("offset");
    let (col, clock) = open(&dir)?;
    let basic_id = notetype_id(&col, "Basic").await?;
    // One more new card than the default 20 a day, so the day's allowance shows.
    let mut cards = Vec::new();
    for i in 0..21 {
        cards.extend(
            col.add_note(basic(1, basic_id, &format!("日{i}"), "day"))
                .await?
                .card_ids,
        );
    }
    clock.advance_ms(MINUTE_MS);
    let session = col.review_session(1).await?;
    session.answer(cards[0], Rating::Easy, 1_000).await?;
    let new_today = |q: Vec<QueuedCard>| q.iter().filter(|q| q.kind == QueueKind::New).count();
    assert_eq!(
        new_today(session.queue(100).await?),
        19,
        "one of today's 20 is spent"
    );

    // 1h before the next 4am UTC rollover: still the same day in UTC...
    let rollover_ms = (START_MS / 1000 / DAY_SECS + 1) * DAY_MS + 4 * 3_600_000;
    clock.advance_ms(rollover_ms - START_MS - 3_600_000 - MINUTE_MS);
    assert_eq!(new_today(session.queue(100).await?), 19);
    // ...but in UTC+2 the rollover already happened and a new day's allowance applies.
    col.set_utc_offset(2 * 3600).await?;
    assert_eq!(
        new_today(session.queue(100).await?),
        20,
        "new day reached in UTC+2"
    );
    assert!(matches!(
        col.set_utc_offset(15 * 3600).await,
        Err(MataFfiError::InvalidInput { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn rwkv_instant_ranks_reviews_by_recall() -> Result<(), MataFfiError> {
    let dir = TempDir::new("rwkv");
    let (col, clock) = open(&dir)?;
    let info = col.model().await?;
    assert_eq!(
        info.backend,
        if cfg!(target_vendor = "apple") {
            "metal"
        } else {
            "cpu"
        }
    );
    assert_eq!(info.model_hash, crate::scheduling::SM113_MODEL_HASH);
    assert_eq!(info.label, "sm113");

    let basic_id = notetype_id(&col, "Basic").await?;
    let mut ids = Vec::new();
    for i in 0..3 {
        ids.push(
            col.add_note(basic(1, basic_id, &format!("r{i}"), "x"))
                .await?
                .card_ids[0],
        );
    }
    let instant = col.review_session(1).await?;
    for &id in &ids {
        let preview = instant.preview(id).await?;
        assert!(
            preview.easy_secs >= DAY_SECS,
            "Easy graduates with a shadow FSRS interval"
        );
        let done = instant.answer(id, Rating::Easy, 2_000).await?;
        assert_eq!(done.queue, CardQueue::Review);
        assert_eq!(done.interval_secs, preview.easy_secs);
    }

    // Years later every prediction has fallen below the 0.9 target: the cards are offered
    // weakest first.
    clock.advance_ms(3 * 365 * DAY_MS);
    let queue = instant.queue(10).await?;
    let scores: Vec<f32> = queue.iter().filter_map(|q| q.retrievability).collect();
    assert_eq!(scores.len(), queue.len());
    assert!(
        scores.windows(2).all(|w| w[0] <= w[1]),
        "ascending recall: {scores:?}"
    );
    assert!(scores.iter().all(|r| *r < 0.9));
    assert!(queue.iter().all(|q| q.kind == QueueKind::Review));

    // Undo rebuilds RWKV state from the shorter history; scoring keeps working.
    instant.undo().await?;
    instant.queue(10).await?;
    Ok(())
}

/// Deleting a deck whose cards have review history: the RWKV engine replays a revlog
/// that still names the deleted cards (Anki keeps revlog rows), and keeps listing decks
/// and studying what is left.
#[tokio::test]
async fn deck_removal_with_review_history_keeps_rwkv_working() -> Result<(), MataFfiError> {
    let dir = TempDir::new("deck-removal-rwkv");
    let (col, clock) = open(&dir)?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let doomed = col.create_deck("Doomed::Child".into()).await?;
    let kept = col.create_deck("Kept".into()).await?;
    let mut ids = Vec::new();
    for (deck, i) in [(doomed, 0), (doomed, 1), (kept, 2), (kept, 3)] {
        ids.push(
            col.add_note(basic(deck, basic_id, &format!("d{i}"), "x"))
                .await?
                .card_ids[0],
        );
    }
    // Kept cards first, so the newest undo checkpoints belong to the cards deleted below.
    let session = col.review_session(1).await?;
    for &id in ids.iter().rev() {
        session.answer(id, Rating::Easy, 2_000).await?;
    }
    clock.advance_ms(MINUTE_MS);
    let parent = col
        .decks()
        .await?
        .into_iter()
        .find(|d| d.name == "Doomed")
        .map(|d| d.id)
        .ok_or_else(|| MataFfiError::invalid("parent deck is missing"))?;
    let removed = col.remove_decks(vec![parent]).await?;
    assert_eq!(removed.removed_decks, 2);
    assert_eq!(removed.removed_cards, 2);

    clock.advance_ms(MINUTE_MS);
    let names: Vec<String> = col.decks().await?.into_iter().map(|d| d.name).collect();
    // Default is empty and has a sibling, so the list hides it as Anki's does.
    assert_eq!(names, ["Kept"]);
    col.review_session(kept).await?.queue(10).await?;
    // The deleted cards' checkpoints went with them: undo restores the last kept card.
    let undone = session.undo().await?;
    assert_eq!(undone.card.id, ids[2]);
    assert!(
        col.card(ids[0]).await?.is_none(),
        "undo must not resurrect deleted cards"
    );
    Ok(())
}

/// RWKV-Instant's same-day repeat spacing (the fork's defaults: 5 other answers and 30 s).
/// A card answered Again relearns with a 10-minute step, which learn-ahead would offer at
/// once; spacing holds it back until both minimums are met.
#[tokio::test]
async fn answered_card_waits_for_repeat_spacing() -> Result<(), MataFfiError> {
    let dir = TempDir::new("repeat-spacing");
    let (col, clock) = open(&dir)?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let mut ids = Vec::new();
    for i in 0..7 {
        ids.push(
            col.add_note(basic(1, basic_id, &format!("語{i}"), "word"))
                .await?
                .card_ids[0],
        );
    }
    let session = col.review_session(1).await?;
    // Graduate every card, then let years pass so the review cards are all due again.
    for &id in &ids {
        session.answer(id, Rating::Easy, 2_000).await?;
        clock.advance_ms(2_000);
    }
    clock.advance_ms(3 * 365 * DAY_MS);
    // Unstudied new cards keep the queue from emptying, which would relax the spacing.
    for i in 0..3 {
        col.add_note(basic(1, basic_id, &format!("新{i}"), "new"))
            .await?;
    }
    let queued = |queue: Vec<QueuedCard>, id: i64| queue.iter().any(|q| q.card_id == id);

    let first = ids[0];
    session.answer(first, Rating::Again, 2_000).await?;
    clock.advance_ms(MINUTE_MS);
    assert!(
        !queued(session.queue(10).await?, first),
        "no other answers yet"
    );
    without_repeat_spacing(&col).await?;
    assert!(
        queued(session.queue(10).await?, first),
        "only spacing holds it back"
    );
    set_repeat_spacing(&col, 5, 30).await?;
    for &id in &ids[1..5] {
        session.answer(id, Rating::Good, 2_000).await?;
        clock.advance_ms(2_000);
    }
    assert!(
        !queued(session.queue(10).await?, first),
        "4 other answers < 5"
    );
    session.answer(ids[5], Rating::Good, 2_000).await?;
    assert!(
        queued(session.queue(10).await?, first),
        "5 other answers and > 30 s"
    );

    // The 30 s minimum on its own.
    set_repeat_spacing(&col, 0, 30).await?;
    let second = ids[6];
    session.answer(second, Rating::Again, 2_000).await?;
    clock.advance_ms(29_000);
    assert!(!queued(session.queue(10).await?, second), "29 s < 30 s");
    clock.advance_ms(1_000);
    assert!(queued(session.queue(10).await?, second), "30 s");
    Ok(())
}

/// A learning card spacing holds back is still left today, so the learning count shown
/// with each card stays put while it waits, instead of rising after an answer to an
/// unrelated review card once spacing releases it.
#[tokio::test]
async fn held_learning_card_stays_in_the_learning_count() -> Result<(), MataFfiError> {
    let dir = TempDir::new("held-learning-count");
    let (col, clock) = open(&dir)?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let mut ids = Vec::new();
    // Enough cards that some review is always offered: spacing also holds back the reviews
    // graduated last.
    for i in 0..12 {
        ids.push(
            col.add_note(basic(1, basic_id, &format!("語{i}"), "word"))
                .await?
                .card_ids[0],
        );
    }
    let session = col.review_session(1).await?;
    for &id in &ids {
        session.answer(id, Rating::Easy, 2_000).await?;
        clock.advance_ms(2_000);
    }
    clock.advance_ms(3 * 365 * DAY_MS);

    let held = ids[0];
    session.answer(held, Rating::Again, 2_000).await?;
    clock.advance_ms(MINUTE_MS);
    let mut shown = session
        .next_card()
        .await?
        .ok_or_else(|| MataFfiError::not_found("reviews are left"))?;
    assert_ne!(shown.queued.card_id, held, "spacing holds it back");
    assert!(
        !session.queue(100).await?.iter().any(|q| q.card_id == held),
        "spacing holds it back"
    );
    assert_eq!(
        shown.counts.learn_count, 1,
        "the held card is still left today"
    );
    // Good answers to other review cards until spacing releases the held card (after five,
    // or sooner once no review is left to show). None moves the learning count, the one
    // that releases it included.
    let mut answered = 0;
    while shown.queued.card_id != held {
        assert_eq!(shown.queued.kind, QueueKind::Review);
        assert!(answered < 5, "released after at most 5 other answers");
        session
            .answer(shown.queued.card_id, Rating::Good, 2_000)
            .await?;
        answered += 1;
        clock.advance_ms(2_000);
        shown = session
            .next_card()
            .await?
            .ok_or_else(|| MataFfiError::not_found("cards are left"))?;
        assert_eq!(shown.counts.learn_count, 1, "after {answered} Good answers");
    }
    assert!(answered > 0);
    // Answered, it graduates: nothing is left in learning.
    session.answer(held, Rating::Good, 2_000).await?;
    let next = session
        .next_card()
        .await?
        .ok_or_else(|| MataFfiError::not_found("reviews are left"))?;
    assert_eq!(next.counts.learn_count, 0);
    Ok(())
}

/// A lone card answered Easy is not offered straight back: the fork's spacing waits for
/// other answers, and with no other card to answer, a review card simply waits.
#[tokio::test]
async fn lone_review_card_is_not_repeated_at_once() -> Result<(), MataFfiError> {
    let dir = TempDir::new("lone-card");
    let (col, clock) = open(&dir)?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let id = col
        .add_note(basic(1, basic_id, "本", "book"))
        .await?
        .card_ids[0];
    let session = col.review_session(1).await?;
    session.answer(id, Rating::Easy, 2_000).await?;
    clock.advance_ms(MINUTE_MS);
    assert!(session.queue(10).await?.is_empty());
    Ok(())
}

/// Spacing holds a learning card back even when its step is due, and falls back to time
/// only when nothing else could be shown (the fork's relaxed learning guard).
#[tokio::test]
async fn learning_card_spacing_relaxes_when_nothing_else_is_left() -> Result<(), MataFfiError> {
    let dir = TempDir::new("learning-spacing");
    let (col, clock) = open(&dir)?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let a = col
        .add_note(basic(1, basic_id, "一", "one"))
        .await?
        .card_ids[0];
    let b = col
        .add_note(basic(1, basic_id, "二", "two"))
        .await?
        .card_ids[0];
    let session = col.review_session(1).await?;
    session.answer(a, Rating::Again, 1_000).await?;
    clock.advance_ms(MINUTE_MS);
    // a's 1-minute step is due, but only b could be answered in between: b comes first.
    let order: Vec<i64> = session.queue(10).await?.iter().map(|q| q.card_id).collect();
    assert_eq!(order, vec![b]);
    session.answer(b, Rating::Easy, 1_000).await?;
    // Nothing else is left, so a no longer waits for answers that cannot come.
    let order: Vec<i64> = session.queue(10).await?.iter().map(|q| q.card_id).collect();
    assert_eq!(order, vec![a]);
    Ok(())
}

/// With upstream's "Allow same day review for (re)learning steps" off, a review card answered
/// today is not offered again until tomorrow.
#[tokio::test]
async fn same_day_reviews_off_waits_for_tomorrow() -> Result<(), MataFfiError> {
    let dir = TempDir::new("same-day-off");
    let (col, clock) = open(&dir)?;
    without_repeat_spacing(&col).await?;
    col.worker
        .call(|state| {
            state
                .col
                .anki_connection()
                .execute(
                    "INSERT OR REPLACE INTO config (key, usn, mtime_secs, val) VALUES ('fsrsShortTermWithStepsEnabled', 0, 0, CAST('false' AS BLOB))",
                    [],
                )
                .map_err(MataError::from)?;
            Ok(())
        })
        .await?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let id = col
        .add_note(basic(1, basic_id, "本", "book"))
        .await?
        .card_ids[0];
    let session = col.review_session(1).await?;
    session.answer(id, Rating::Easy, 2_000).await?;
    clock.advance_ms(MINUTE_MS);
    assert!(session.queue(10).await?.is_empty(), "answered today");
    clock.advance_ms(3 * 365 * DAY_MS);
    assert!(
        session.queue(10).await?.iter().any(|q| q.card_id == id),
        "a later day"
    );
    Ok(())
}

/// The built-in model is the trained SM113, not random weights: a card's predicted recall
/// falls between a minute and three years after its answer. With a single answer and no
/// other history the model is cold (0.85 then 0.81 at the pinned weights), so both
/// predictions sit below the 0.9 target; spacing is off so the card is queued each time.
#[tokio::test]
async fn sm113_recall_falls_with_time() -> Result<(), MataFfiError> {
    let dir = TempDir::new("rwkv-sm113");
    let (col, clock) = open(&dir)?;
    without_repeat_spacing(&col).await?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let id = col
        .add_note(basic(1, basic_id, "本", "book"))
        .await?
        .card_ids[0];
    let session = col.review_session(1).await?;
    let preview = session.preview(id).await?;
    assert!(preview.good_secs <= preview.easy_secs);
    session.answer(id, Rating::Easy, 2_000).await?;
    let recall = |queue: Vec<QueuedCard>| {
        queue
            .iter()
            .find(|q| q.card_id == id)
            .and_then(|q| q.retrievability)
            .unwrap_or_else(|| panic!("card is queued with a prediction: {queue:?}"))
    };
    clock.advance_ms(MINUTE_MS);
    let fresh = recall(session.queue(10).await?);
    clock.advance_ms(3 * 365 * DAY_MS);
    let forgotten = recall(session.queue(10).await?);
    assert!(forgotten < fresh, "fresh {fresh}, years later {forgotten}");
    Ok(())
}

// ---- sync ------------------------------------------------------------------------------

/// Routes HTTP requests into `mata-sync`'s in-memory server (same request path as
/// `mata-server`), keeping its clock on the client's.
struct MemoryHttp {
    server: Mutex<InMemorySyncServer>,
    clock: TestClock,
}

impl MemoryHttp {
    fn new(clock: &TestClock) -> Result<Self, MataFfiError> {
        let mut server = InMemorySyncServer::new(DeterministicClock::new(START_MS), 11, 1);
        server
            .add_user("alice", "secret")
            .map_err(|e| MataFfiError::invalid(e.to_string()))?;
        Ok(Self {
            server: Mutex::new(server),
            clock: clock.clone(),
        })
    }
}

impl SyncHttpTransport for MemoryHttp {
    fn post(
        &self,
        url: String,
        headers: Vec<HttpHeader>,
        body: Vec<u8>,
    ) -> Result<HttpResponse, MataFfiError> {
        let path = url
            .split_once("//")
            .and_then(|(_, rest)| rest.split_once('/'))
            .map(|(_, path)| path)
            .unwrap_or_default();
        let endpoint = SyncEndpoint::from_path(path)
            .ok_or_else(|| MataFfiError::invalid(format!("unknown endpoint {path}")))?;
        let header = headers
            .iter()
            .find(|h| h.name == SYNC_HEADER_NAME)
            .map(|h| SyncHeader::parse(&h.value))
            .transpose()
            .map_err(|e| MataFfiError::invalid(e.to_string()))?;
        let mut server = self
            .server
            .lock()
            .map_err(|_| MataFfiError::unavailable("server lock poisoned"))?;
        server.clock = DeterministicClock::new(self.clock.now_epoch_ms());
        let response = server.handle(SyncRequest {
            endpoint,
            header,
            body,
        });
        Ok(HttpResponse {
            status: response.status,
            headers: response
                .original_size
                .map(|size| HttpHeader {
                    name: ORIGINAL_SIZE_HEADER_NAME.to_string(),
                    value: size.to_string(),
                })
                .into_iter()
                .collect(),
            body: response.body,
        })
    }
}

#[derive(Default)]
struct Stages(Mutex<Vec<SyncStage>>);

impl SyncProgressListener for Stages {
    fn on_progress(&self, progress: SyncProgress) {
        if let Ok(mut stages) = self.0.lock()
            && stages.last() != Some(&progress.stage)
        {
            stages.push(progress.stage);
        }
    }
}

const ENDPOINT: &str = "https://sync.test/";

#[tokio::test]
async fn sync_full_then_incremental_with_media() -> Result<(), MataFfiError> {
    let dir = TempDir::new("sync");
    let clock = TestClock(Arc::new(AtomicI64::new(START_MS)));
    // Collections created at distinct moments get distinct schema stamps (`col.scm`),
    // which is what makes a first sync require a full one.
    let a = open_at(dir.path("a"), &clock)?;
    clock.advance_ms(1_000);
    let b = open_at(dir.path("b"), &clock)?;
    clock.advance_ms(1_000);
    let http: Arc<dyn SyncHttpTransport> = Arc::new(MemoryHttp::new(&clock)?);

    assert!(matches!(
        crate::sync_login(
            ENDPOINT.into(),
            "alice".into(),
            "wrong".into(),
            Some(http.clone())
        )
        .await,
        Err(MataFfiError::Auth { .. })
    ));
    let host_key = crate::sync_login(
        ENDPOINT.into(),
        "alice".into(),
        "secret".into(),
        Some(http.clone()),
    )
    .await?;
    let settings = SyncSettings {
        endpoint: ENDPOINT.to_string(),
        host_key,
        sync_media: true,
    };

    let basic_id = notetype_id(&a, "Basic").await?;
    a.add_note(basic(1, basic_id, "海", "sea")).await?;
    a.store_media("sea.mp3".to_string(), vec![1, 2, 3]).await?;

    // Fresh server: schemas differ, and only an upload would keep data.
    let first = a
        .sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    assert_eq!(
        first.collection,
        CollectionSyncOutcome::FullSyncRequired {
            upload_ok: true,
            download_ok: false
        }
    );
    let stages = Arc::new(Stages::default());
    let up = a
        .full_sync(
            settings.clone(),
            FullSyncDirection::Upload,
            Some(http.clone()),
            Some(stages.clone()),
            None,
        )
        .await?;
    assert!(up.media_synced);
    let seen = stages.0.lock().map(|s| s.clone()).unwrap_or_default();
    assert!(seen.contains(&SyncStage::FullUpload) && seen.contains(&SyncStage::Media));
    assert_eq!(seen.last(), Some(&SyncStage::Finished));

    clock.advance_ms(1_000);
    let b_first = b
        .sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    assert!(matches!(
        b_first.collection,
        CollectionSyncOutcome::FullSyncRequired {
            download_ok: true,
            ..
        }
    ));
    b.full_sync(
        settings.clone(),
        FullSyncDirection::Download,
        Some(http.clone()),
        None,
        None,
    )
    .await?;
    assert_eq!(b.find_notes("海".to_string()).await?.len(), 1);
    assert_eq!(b.media("sea.mp3".to_string()).await?, Some(vec![1, 2, 3]));

    // Incremental both ways.
    clock.advance_ms(1_000);
    a.add_note(basic(1, basic_id, "山", "mountain")).await?;
    let a_sync = a
        .sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    assert!(matches!(
        a_sync.collection,
        CollectionSyncOutcome::Synced { .. }
    ));
    clock.advance_ms(1_000);
    let b_sync = b
        .sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    assert!(matches!(
        b_sync.collection,
        CollectionSyncOutcome::Synced { .. }
    ));
    assert_eq!(b.find_notes("山".to_string()).await?.len(), 1);

    // Edited in place by another app under the same name: the media index hashes it
    // and media sync carries it over.
    std::fs::write(
        std::path::Path::new(&a.media_directory()).join("sea.mp3"),
        [4, 5, 6],
    )?;
    clock.advance_ms(1_000);
    a.sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    assert_eq!(a.media("sea.mp3".to_string()).await?, Some(vec![4, 5, 6]));
    clock.advance_ms(1_000);
    b.sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    assert_eq!(b.media("sea.mp3".to_string()).await?, Some(vec![4, 5, 6]));
    clock.advance_ms(1_000);
    let again = b
        .sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    assert_eq!(again.collection, CollectionSyncOutcome::NoChanges);
    Ok(())
}

/// A collection without cards on both sides counts as empty to Anki's meta, but a full
/// sync would still throw away one side's decks and notetypes: a field change there goes
/// through the layer like any other (issue 112).
#[tokio::test]
async fn field_change_without_cards_syncs_through_the_layer() -> Result<(), MataFfiError> {
    let dir = TempDir::new("sync-empty-schema");
    let clock = TestClock(Arc::new(AtomicI64::new(START_MS)));
    let a = open_at(dir.path("a"), &clock)?;
    clock.advance_ms(1_000);
    let b = open_at(dir.path("b"), &clock)?;
    clock.advance_ms(1_000);
    let http: Arc<dyn SyncHttpTransport> = Arc::new(MemoryHttp::new(&clock)?);
    let settings = SyncSettings {
        endpoint: ENDPOINT.to_string(),
        host_key: crate::sync_login(
            ENDPOINT.into(),
            "alice".into(),
            "secret".into(),
            Some(http.clone()),
        )
        .await?,
        sync_media: false,
    };
    // A fresh server and a new collection: the layer has nothing in common to replay,
    // so the user still picks a full sync.
    let fresh = b
        .sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    assert!(
        matches!(
            fresh.collection,
            CollectionSyncOutcome::FullSyncRequired { .. }
        ),
        "{:?}",
        fresh.collection
    );
    clock.advance_ms(1_000);
    let basic_id = notetype_id(&a, "Basic").await?;
    let note = a.add_note(basic(1, basic_id, "海", "sea")).await?;
    a.full_sync(
        settings.clone(),
        FullSyncDirection::Upload,
        Some(http.clone()),
        None,
        None,
    )
    .await?;
    clock.advance_ms(1_000);
    b.full_sync(
        settings.clone(),
        FullSyncDirection::Download,
        Some(http.clone()),
        None,
        None,
    )
    .await?;
    clock.advance_ms(1_000);
    a.delete_notes(vec![note.id]).await?;
    a.sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    clock.advance_ms(1_000);
    b.sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    assert!(b.find_notes("海".to_string()).await?.is_empty());

    clock.advance_ms(1_000);
    a.add_field(basic_id, "Reading".to_string(), 1).await?;
    let pushed = a
        .sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    assert!(
        matches!(pushed.collection, CollectionSyncOutcome::Synced { .. }),
        "{:?}",
        pushed.collection
    );
    clock.advance_ms(1_000);
    let pulled = b
        .sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    assert!(
        matches!(pulled.collection, CollectionSyncOutcome::Synced { .. }),
        "{:?}",
        pulled.collection
    );
    let names: Vec<String> = b
        .notetype_fields(basic_id)
        .await?
        .into_iter()
        .map(|f| f.name)
        .collect();
    assert_eq!(names, ["Front", "Reading", "Back"]);
    Ok(())
}

#[tokio::test]
async fn sync_cancellation_and_transport_errors() -> Result<(), MataFfiError> {
    let dir = TempDir::new("sync-cancel");
    let (col, clock) = open(&dir)?;
    let http: Arc<dyn SyncHttpTransport> = Arc::new(MemoryHttp::new(&clock)?);
    let host_key = crate::sync_login(
        ENDPOINT.into(),
        "alice".into(),
        "secret".into(),
        Some(http.clone()),
    )
    .await?;
    let settings = SyncSettings {
        endpoint: ENDPOINT.to_string(),
        host_key,
        sync_media: false,
    };
    let cancel = SyncCancellation::new();
    cancel.cancel();
    assert!(matches!(
        col.sync(settings.clone(), Some(http.clone()), None, Some(cancel))
            .await,
        Err(MataFfiError::Cancelled { .. })
    ));

    // The built-in transport refuses HTTPS rather than sending credentials in clear text.
    assert!(matches!(
        crate::sync_login(ENDPOINT.into(), "alice".into(), "secret".into(), None).await,
        Err(MataFfiError::Unsupported { .. })
    ));
    // Plain HTTP to a closed port is a network error.
    assert!(matches!(
        crate::sync_login("http://127.0.0.1:9/".into(), "a".into(), "b".into(), None).await,
        Err(MataFfiError::Network { .. })
    ));
    assert!(matches!(
        col.sync(
            SyncSettings {
                endpoint: "ftp://x".into(),
                ..settings
            },
            None,
            None,
            None
        )
        .await,
        Err(MataFfiError::InvalidInput { .. })
    ));
    Ok(())
}

/// Anki's own servers (here the in-memory one, which answers `/mata/v1/backup-*` 404 as
/// they do) have no backup to report.
#[tokio::test]
async fn backup_status_is_unsupported_without_a_mata_server() -> Result<(), MataFfiError> {
    let clock = TestClock(Arc::new(AtomicI64::new(START_MS)));
    let http: Arc<dyn SyncHttpTransport> = Arc::new(MemoryHttp::new(&clock)?);
    let host_key = crate::sync_login(
        ENDPOINT.into(),
        "alice".into(),
        "secret".into(),
        Some(http.clone()),
    )
    .await?;
    let settings = SyncSettings {
        endpoint: ENDPOINT.to_string(),
        host_key,
        sync_media: false,
    };
    assert_eq!(
        crate::sync_backup_status(settings.clone(), Some(http.clone())).await?,
        crate::BackupReport::Unsupported
    );
    Ok(())
}

/// The workspace's `mata-server` binary (`MATA_SERVER_BIN`, else `target/{debug,fast}`).
fn mata_server_bin() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("MATA_SERVER_BIN") {
        return Some(PathBuf::from(path));
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let target = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| root.join("target"));
    ["debug", "fast"]
        .iter()
        .map(|profile| target.join(profile).join("mata-server"))
        .find(|p| p.exists())
}

struct Child(std::process::Child);

impl Drop for Child {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Real HTTP against a spawned `mata-server`, with the account provisioned through its
/// admin CLI and the built-in plain-HTTP transport (as a LAN server would be used).
#[tokio::test]
async fn sync_over_http_with_mata_server() -> Result<(), MataFfiError> {
    use std::process::{Command, Stdio};
    let Some(bin) = mata_server_bin() else {
        eprintln!("SKIP: build mata-server first (cargo build -p mata-server)");
        return Ok(());
    };
    let dir = TempDir::new("sync-http");
    let data = dir.path("server");
    let mut add = Command::new(&bin)
        .args(["user", "add", "alice", "--data-dir"])
        .arg(&data)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    add.stdin
        .take()
        .ok_or_else(|| MataFfiError::unavailable("no stdin"))?
        .write_all(b"secret\n")?;
    assert!(add.wait()?.success(), "mata-server user add failed");

    let port = std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port();
    let _server = Child(
        Command::new(&bin)
            .args(["--bind", &format!("127.0.0.1:{port}"), "--data-dir"])
            .arg(&data)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let endpoint = format!("http://127.0.0.1:{port}/");
    for _ in 0..100 {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // The server checks clock skew against real time.
    let a_dir = TempDir::new("sync-http-a");
    let b_dir = TempDir::new("sync-http-b");
    let a = MataCollection::open(a_dir.0.to_string_lossy().into_owned())?;
    std::thread::sleep(std::time::Duration::from_millis(5));
    let b = MataCollection::open(b_dir.0.to_string_lossy().into_owned())?;
    let host_key =
        crate::sync_login(endpoint.clone(), "alice".into(), "secret".into(), None).await?;
    let settings = SyncSettings {
        endpoint,
        host_key,
        sync_media: true,
    };
    // A Mata server answers for accounts without a backup too, and turns away a decision
    // on a snapshot it does not hold.
    match crate::sync_backup_status(settings.clone(), None).await? {
        crate::BackupReport::Status { info } => {
            assert_eq!(info.phase, crate::BackupPhase::NotConfigured)
        }
        other => panic!("backup status from mata-server: {other:?}"),
    }
    assert_eq!(
        crate::sync_resolve_backup(
            settings.clone(),
            "0".repeat(64),
            crate::BackupResolution::Keep,
            None
        )
        .await?,
        crate::BackupDecision::Superseded
    );
    let basic_id = notetype_id(&a, "Basic").await?;
    a.add_note(basic(1, basic_id, "川", "river")).await?;
    a.store_media("river.png".to_string(), vec![9, 9]).await?;
    match a.sync(settings.clone(), None, None, None).await?.collection {
        CollectionSyncOutcome::FullSyncRequired {
            upload_ok: true, ..
        } => {
            a.full_sync(
                settings.clone(),
                FullSyncDirection::Upload,
                None,
                None,
                None,
            )
            .await?;
        }
        other => panic!("first sync to an empty server: {other:?}"),
    }
    match b.sync(settings.clone(), None, None, None).await?.collection {
        CollectionSyncOutcome::FullSyncRequired {
            download_ok: true, ..
        } => {
            b.full_sync(
                settings.clone(),
                FullSyncDirection::Download,
                None,
                None,
                None,
            )
            .await?;
        }
        other => panic!("new device against a populated server: {other:?}"),
    }
    assert_eq!(b.find_notes("川".to_string()).await?.len(), 1);
    assert_eq!(b.media("river.png".to_string()).await?, Some(vec![9, 9]));
    a.add_note(basic(1, basic_id, "池", "pond")).await?;
    assert!(matches!(
        a.sync(settings.clone(), None, None, None).await?.collection,
        CollectionSyncOutcome::Synced { .. }
    ));
    b.sync(settings, None, None, None).await?;
    assert_eq!(b.find_notes("池".to_string()).await?.len(), 1);
    Ok(())
}

// ---- misc ------------------------------------------------------------------------------

#[tokio::test]
async fn cloze_cards_render_per_ordinal() -> Result<(), MataFfiError> {
    let dir = TempDir::new("cloze");
    let (col, _) = open(&dir)?;
    let cloze_id = notetype_id(&col, "Cloze").await?;
    let note = col
        .add_note(NewNoteInput {
            deck_id: 1,
            notetype_id: cloze_id,
            fields: vec![
                "{{c1::東京}} is the capital of {{c2::Japan}}".to_string(),
                String::new(),
            ],
            tags: vec![],
            allow_duplicate: false,
        })
        .await?;
    // Holds whether or not mata-core generates one card per cloze number.
    assert!(!note.card_ids.is_empty());
    for id in &note.card_ids {
        let card = card(&col, *id).await?;
        let rendered = col.render_card(*id).await?;
        assert!(rendered.is_cloze);
        assert_eq!(rendered.cloze_ordinal, u32::try_from(card.ordinal + 1).ok());
        assert!(
            rendered.question_html.contains("[...]"),
            "{}",
            rendered.question_html
        );
    }
    Ok(())
}

#[tokio::test]
async fn media_and_tags_roundtrip() -> Result<(), MataFfiError> {
    let dir = TempDir::new("media");
    let (col, _) = open(&dir)?;
    col.store_media("audio.mp3".to_string(), vec![1, 2, 3])
        .await?;
    assert_eq!(
        col.media("audio.mp3".to_string()).await?,
        Some(vec![1, 2, 3])
    );
    assert_eq!(col.media_names().await?, vec!["audio.mp3".to_string()]);
    assert!(col.delete_media("audio.mp3".to_string()).await?);
    assert!(!col.delete_media("audio.mp3".to_string()).await?);
    col.store_media("cat.png".to_string(), vec![1]).await?;
    // One file on APFS: refused rather than silently overwriting cat.png.
    assert!(matches!(
        col.store_media("Cat.png".to_string(), vec![2]).await,
        Err(MataFfiError::InvalidInput { .. })
    ));
    assert_eq!(col.media("cat.png".to_string()).await?, Some(vec![1]));
    assert!(col.delete_media("cat.png".to_string()).await?);
    col.store_media("Cat.png".to_string(), vec![2]).await?;
    assert!(col.delete_media("Cat.png".to_string()).await?);
    assert!(matches!(
        col.store_media("../escape.mp3".to_string(), vec![0]).await,
        Err(MataFfiError::InvalidInput { .. })
    ));

    let basic_id = notetype_id(&col, "Basic").await?;
    let note = col.add_note(basic(1, basic_id, "a", "b")).await?;
    col.add_tags(vec![note.id], vec!["jlpt::n5".to_string()])
        .await?;
    assert!(col.tags().await?.contains(&"jlpt::n5".to_string()));
    col.remove_tags(vec![note.id], vec!["jlpt::n5".to_string()])
        .await?;
    col.add_tags(vec![note.id], vec!["Vocab::N5".to_string()])
        .await?;
    assert_eq!(
        col.rename_tag("vocab".to_string(), "jlpt".to_string())
            .await?,
        1
    );
    assert_eq!(
        col.note(note.id).await?.map(|n| n.tags),
        Some(vec!["ffi".to_string(), "jlpt::N5".to_string()])
    );
    let usage = col.tag_usage().await?;
    assert!(usage.contains(&TagUsageInfo {
        name: "jlpt".to_string(),
        note_count: 1
    }));
    assert_eq!(
        col.clear_unused_tags().await?,
        0,
        "jlpt is the parent of jlpt::N5"
    );
    assert_eq!(col.delete_tags(vec!["JLPT".to_string()]).await?, 1);
    assert!(
        !col.tags()
            .await?
            .iter()
            .any(|t| t.to_lowercase().starts_with("jlpt"))
    );
    let updated = col
        .update_note_fields(note.id, vec!["c".to_string(), "d".to_string()])
        .await?;
    assert_eq!(updated.fields, vec!["c".to_string(), "d".to_string()]);
    let deleted = col.delete_notes(vec![note.id]).await?;
    assert_eq!(deleted.deleted_notes, 1);
    assert!(col.note(note.id).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn typed_errors() -> Result<(), MataFfiError> {
    let dir = TempDir::new("errors");
    let (col, _) = open(&dir)?;
    assert!(matches!(
        col.render_card(42).await,
        Err(MataFfiError::NotFound { .. })
    ));
    assert!(matches!(
        col.review_session(999).await,
        Err(MataFfiError::NotFound { .. })
    ));
    let basic_id = notetype_id(&col, "Basic").await?;
    col.add_note(basic(1, basic_id, "dup", "x")).await?;
    assert!(col.add_note(basic(1, basic_id, "dup", "y")).await.is_err());
    Ok(())
}

#[derive(Default)]
struct RecordingGui(Mutex<Vec<String>>);

impl AnkiConnectGuiCallbacks for RecordingGui {
    fn gui_browse(&self, query: String, _card_ids: Vec<i64>) {
        if let Ok(mut calls) = self.0.lock() {
            calls.push(format!("browse:{query}"));
        }
    }

    fn gui_add_cards(&self, _note_id: Option<i64>) {
        if let Ok(mut calls) = self.0.lock() {
            calls.push("add".to_string());
        }
    }
}

fn post(addr: &str, body: &str) -> std::io::Result<serde_json::Value> {
    let mut stream = TcpStream::connect(addr)?;
    write!(
        stream,
        "POST / HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw)?;
    let (_, json) = raw
        .split_once("\r\n\r\n")
        .ok_or_else(|| std::io::Error::other("no HTTP body"))?;
    serde_json::from_str(json).map_err(std::io::Error::other)
}

#[tokio::test]
async fn ankiconnect_shares_the_collection_worker() -> Result<(), MataFfiError> {
    let dir = TempDir::new("ankiconnect");
    let (col, _) = open(&dir)?;
    let gui = Arc::new(RecordingGui::default());
    let server = col.start_anki_connect(
        AnkiConnectSettings {
            bind_address: "127.0.0.1:0".to_string(),
            api_key: None,
            allowed_origins: vec![],
        },
        Some(gui.clone()),
    )?;
    let addr = server.bound_address();
    let call = |body: &'static str| {
        let addr = addr.clone();
        async move {
            tokio::task::spawn_blocking(move || post(&addr, body))
                .await
                .map_err(|e| MataFfiError::unavailable(e.to_string()))?
                .map_err(MataFfiError::from)
        }
    };
    assert_eq!(
        call(r#"{"action":"version","version":6}"#).await?["result"],
        6
    );
    let added = call(
        r#"{"action":"addNote","version":6,"params":{"note":{"deckName":"Default","modelName":"Basic","fields":{"Front":"犬","Back":"dog"}}}}"#,
    )
    .await?;
    assert!(added["error"].is_null(), "{added}");
    assert_eq!(col.find_notes("犬".to_string()).await?.len(), 1);
    call(r#"{"action":"guiBrowse","version":6,"params":{"query":"犬"}}"#).await?;
    let calls = gui.0.lock().map(|c| c.clone()).unwrap_or_default();
    assert_eq!(calls, vec!["browse:犬".to_string()]);
    server.stop().await?;
    assert!(!server.is_running());
    // The freed ephemeral port may be handed straight to a test running in parallel, so
    // "nothing listens" is not reliable; what must hold is that *this* server is gone.
    if TcpStream::connect(&addr).is_ok() {
        assert!(
            call(r#"{"action":"version","version":6}"#).await.is_err(),
            "AnkiConnect still answers after stop"
        );
    }
    Ok(())
}

#[tokio::test]
async fn html_notetypes_persist_across_reopen() -> Result<(), MataFfiError> {
    let dir = TempDir::new("html-notetypes");
    let basic_id;
    {
        let (col, _) = open(&dir)?;
        let basic = col
            .notetypes()
            .await?
            .into_iter()
            .find(|nt| nt.name == "Basic")
            .ok_or_else(|| MataFfiError::not_found("Basic"))?;
        assert_eq!(basic.field_ids.len(), basic.fields.len());
        basic_id = basic.id;
        col.set_notetype_html(basic_id, true).await?;
        assert!(
            col.set_notetype_html(-1, true).await.is_err(),
            "unknown notetype"
        );
    }
    let (col, _) = open(&dir)?;
    assert_eq!(col.html_notetypes().await?, vec![basic_id]);
    col.set_notetype_html(basic_id, false).await?;
    assert!(col.html_notetypes().await?.is_empty());
    Ok(())
}

/// A vocab note renders natively even when its template is broken, and carries its model.
#[tokio::test]
async fn vocab_notes_render_with_their_model() -> Result<(), MataFfiError> {
    let dir = TempDir::new("vocab");
    let (col, _) = open(&dir)?;
    let server = col.start_anki_connect(
        AnkiConnectSettings {
            bind_address: "127.0.0.1:0".to_string(),
            api_key: None,
            allowed_origins: vec![],
        },
        None,
    )?;
    let addr = server.bound_address();
    let created = tokio::task::spawn_blocking(move || {
        post(
            &addr,
            r#"{"action":"createModel","version":6,"params":{"modelName":"Lapis","inOrderFields":["Expression","MainDefinition"],"cardTemplates":[{"Name":"Mining","Front":"{{Expression}}","Back":"{{NoSuchField}}"}]}}"#,
        )
    })
    .await
    .map_err(|e| MataFfiError::unavailable(e.to_string()))?
    .map_err(MataFfiError::from)?;
    assert!(created["error"].is_null(), "{created}");
    server.stop().await?;

    let lapis = notetype_id(&col, "Lapis").await?;
    let note = col
        .add_note(NewNoteInput {
            deck_id: 1,
            notetype_id: lapis,
            fields: vec![
                "犬".to_string(),
                r#"<li data-dictionary="J"><ul data-sc-content="glossary"><li>dog</li></ul></li>"#
                    .to_string(),
            ],
            tags: vec![],
            allow_duplicate: false,
        })
        .await?;
    let refresh = col.refresh_vocab_models(10).await?;
    assert_eq!((refresh.parsed, refresh.remaining), (1, false));

    let rendered = col.render_card(note.card_ids[0]).await?;
    let model = rendered
        .vocab_json
        .ok_or_else(|| MataFfiError::not_found("vocab model"))?;
    assert!(model.contains(r#""glosses":["dog"]"#), "{model}");
    assert!(
        rendered
            .template_error
            .is_some_and(|e| e.contains("NoSuchField"))
    );
    assert!(rendered.question_html.is_empty() && rendered.answer_html.is_empty());

    let basic_id = notetype_id(&col, "Basic").await?;
    let plain = col.add_note(basic(1, basic_id, "猫", "cat")).await?;
    let rendered = col.render_card(plain.card_ids[0]).await?;
    assert_eq!((rendered.vocab_json, rendered.template_error), (None, None));
    Ok(())
}

/// Lapis' back template prints `{{Tags}}`; special fields must render, not fail the card.
#[tokio::test]
async fn templates_render_special_fields() -> Result<(), MataFfiError> {
    let dir = TempDir::new("special-fields");
    let (col, _) = open(&dir)?;
    let server = col.start_anki_connect(
        AnkiConnectSettings {
            bind_address: "127.0.0.1:0".to_string(),
            api_key: None,
            allowed_origins: vec![],
        },
        None,
    )?;
    let addr = server.bound_address();
    let created = tokio::task::spawn_blocking(move || {
        post(
            &addr,
            r#"{"action":"createModel","version":6,"params":{"modelName":"Mining","inOrderFields":["Word"],"cardTemplates":[{"Name":"Recognition","Front":"{{Word}}","Back":"{{Tags}}|{{Type}}|{{Deck}}|{{Subdeck}}|{{Card}}|{{CardFlag}}"}]}}"#,
        )
    })
    .await
    .map_err(|e| MataFfiError::unavailable(e.to_string()))?
    .map_err(MataFfiError::from)?;
    assert!(created["error"].is_null(), "{created}");
    server.stop().await?;

    let deck = col.create_deck("日本語::Mining".to_string()).await?;
    let mining = notetype_id(&col, "Mining").await?;
    let note = col
        .add_note(NewNoteInput {
            deck_id: deck,
            notetype_id: mining,
            fields: vec!["読書".to_string()],
            tags: vec!["n5".to_string(), "noun".to_string()],
            allow_duplicate: false,
        })
        .await?;
    let rendered = col.render_card(note.card_ids[0]).await?;
    assert_eq!(rendered.question_html, "読書");
    assert_eq!(
        rendered.answer_html,
        "n5 noun|Mining|日本語::Mining|Mining|Recognition|flag0"
    );
    Ok(())
}

/// Records the `traceparent` of every request, by endpoint, on its way to `MemoryHttp`.
struct TracedHttp {
    inner: MemoryHttp,
    seen: Mutex<Vec<(String, Option<String>)>>,
}

impl TracedHttp {
    /// The requests since the last call: one operation's.
    fn take(&self) -> Vec<(String, Option<String>)> {
        self.seen
            .lock()
            .map(|mut seen| std::mem::take(&mut *seen))
            .unwrap_or_default()
    }
}

impl SyncHttpTransport for TracedHttp {
    fn post(
        &self,
        url: String,
        headers: Vec<HttpHeader>,
        body: Vec<u8>,
    ) -> Result<HttpResponse, MataFfiError> {
        let trace = headers
            .iter()
            .find(|h| h.name == crate::sync::TraceParent::HEADER)
            .map(|h| h.value.clone());
        if let Ok(mut seen) = self.seen.lock() {
            seen.push((url.clone(), trace));
        }
        self.inner.post(url, headers, body)
    }
}

/// The one trace id an operation's requests share, checking each is a well-formed,
/// sampled W3C traceparent.
fn one_trace(requests: &[(String, Option<String>)]) -> String {
    assert!(!requests.is_empty(), "the operation sent requests");
    let ids: BTreeSet<String> = requests
        .iter()
        .map(|(url, trace)| {
            let trace = trace
                .as_deref()
                .unwrap_or_else(|| panic!("{url} without traceparent"));
            let parts: Vec<&str> = trace.split('-').collect();
            assert_eq!(parts.len(), 4, "{trace}");
            assert_eq!((parts[0], parts[3]), ("00", "01"), "{trace}");
            assert_eq!((parts[1].len(), parts[2].len()), (32, 16), "{trace}");
            assert!(
                parts[1..3].iter().all(|p| p
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))),
                "{trace}"
            );
            parts[1].to_string()
        })
        .collect();
    assert_eq!(ids.len(), 1, "one operation, one trace: {requests:?}");
    ids.into_iter().next().unwrap_or_default()
}

#[tokio::test]
async fn each_sync_is_one_trace_media_included() -> Result<(), MataFfiError> {
    let dir = TempDir::new("sync-trace");
    let clock = TestClock(Arc::new(AtomicI64::new(START_MS)));
    let col = open_at(dir.path("a"), &clock)?;
    let traced = Arc::new(TracedHttp {
        inner: MemoryHttp::new(&clock)?,
        seen: Mutex::new(Vec::new()),
    });
    let http: Arc<dyn SyncHttpTransport> = traced.clone();
    let settings = SyncSettings {
        sync_media: true,
        ..logged_in(&http).await?
    };
    let login = one_trace(&traced.take());

    let basic_id = notetype_id(&col, "Basic").await?;
    col.add_note(basic(1, basic_id, "海", "sea")).await?;
    col.store_media("sea.mp3".to_string(), vec![1, 2, 3])
        .await?;
    col.full_sync(
        settings.clone(),
        FullSyncDirection::Upload,
        Some(http.clone()),
        None,
        None,
    )
    .await?;
    let upload_requests = traced.take();
    assert!(
        upload_requests
            .iter()
            .any(|(url, _)| url.contains("/msync/")),
        "the upload synced media too: {upload_requests:?}"
    );
    let upload = one_trace(&upload_requests);

    clock.advance_ms(1_000);
    col.add_note(basic(1, basic_id, "山", "mountain")).await?;
    let report = col
        .sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    assert!(report.media_synced);
    let incremental = one_trace(&traced.take());

    let ids = BTreeSet::from([login, upload, incremental]);
    assert_eq!(ids.len(), 3, "every operation starts its own trace");
    Ok(())
}

// ---- study days ------------------------------------------------------------------------

/// Upstream's servers route only `/sync` and `/msync`.
struct AnkiOnlyHttp(MemoryHttp);

impl SyncHttpTransport for AnkiOnlyHttp {
    fn post(
        &self,
        url: String,
        headers: Vec<HttpHeader>,
        body: Vec<u8>,
    ) -> Result<HttpResponse, MataFfiError> {
        if url.contains("/mata/") {
            return Ok(HttpResponse {
                status: 404,
                headers: Vec::new(),
                body: b"Not Found".to_vec(),
            });
        }
        self.0.post(url, headers, body)
    }
}

async fn logged_in(http: &Arc<dyn SyncHttpTransport>) -> Result<SyncSettings, MataFfiError> {
    let host_key = crate::sync_login(
        ENDPOINT.into(),
        "alice".into(),
        "secret".into(),
        Some(http.clone()),
    )
    .await?;
    Ok(SyncSettings {
        endpoint: ENDPOINT.to_string(),
        host_key,
        sync_media: false,
    })
}

/// Two devices with three due reviews: both record only after a sync shows the server
/// shares study days, and each then holds the fewest left either saw.
#[tokio::test]
async fn study_days_record_and_meet_through_a_mata_server() -> Result<(), MataFfiError> {
    let dir = TempDir::new("study-days");
    let clock = TestClock(Arc::new(AtomicI64::new(START_MS)));
    let a = open_at(dir.path("a"), &clock)?;
    clock.advance_ms(1_000);
    let b = open_at(dir.path("b"), &clock)?;
    let http: Arc<dyn SyncHttpTransport> = Arc::new(MemoryHttp::new(&clock)?);
    let settings = logged_in(&http).await?;
    without_repeat_spacing(&a).await?;
    let basic_id = notetype_id(&a, "Basic").await?;
    let a_session = a.review_session(1).await?;
    for i in 0..3 {
        let id = a
            .add_note(basic(1, basic_id, &format!("q{i}"), "a"))
            .await?
            .card_ids[0];
        a_session.answer(id, Rating::Easy, 1_000).await?;
    }
    clock.advance_ms(3 * 365 * DAY_MS);
    a.prepare_scheduler(None).await?;
    let collection = a.study_session(StudyScope::Collection).await?;
    assert_eq!(collection.counts().await?.review_count, 3);
    assert_eq!(
        a.study_days().await?,
        None,
        "no server known to share them yet"
    );
    assert_eq!(
        a.server_features().await?.study_days,
        FeatureSupport::Unknown
    );

    a.sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    let up = a
        .full_sync(
            settings.clone(),
            FullSyncDirection::Upload,
            Some(http.clone()),
            None,
            None,
        )
        .await?;
    assert_eq!(up.study_days, StudyDaysSync::Exchanged);
    assert_eq!(
        a.server_features().await?,
        ServerFeatures {
            study_days: FeatureSupport::Supported,
            study_days_error: None
        }
    );
    b.sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    b.full_sync(
        settings.clone(),
        FullSyncDirection::Download,
        Some(http.clone()),
        None,
        None,
    )
    .await?;
    b.prepare_scheduler(None).await?;

    // a sees all three left; b studies one away (an answer re-ranks every review, so the
    // others may leave the queue with it).
    assert_eq!(collection.counts().await?.review_count, 3);
    let b_session = b.study_session(StudyScope::Collection).await?;
    let card = b_session.queue(1).await?[0].card_id;
    b_session.answer(card, Rating::Good, 1_000).await?;
    let b_left = b_session.counts().await?.review_count;
    assert!(b_left < 3);
    let left = |days: Option<StudyDaysInfo>| {
        days.map(|d| d.records.iter().map(|r| r.cards_left).collect::<Vec<_>>())
    };
    assert_eq!(left(a.study_days().await?), Some(vec![3]));
    assert_eq!(left(b.study_days().await?), Some(vec![b_left]));
    let b_sync = b
        .sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    assert_eq!(b_sync.study_days, StudyDaysSync::Exchanged);
    a.sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    assert_eq!(a.study_days().await?, b.study_days().await?);
    assert_eq!(left(a.study_days().await?), Some(vec![b_left]));

    a.forget_study_days().await?;
    assert_eq!(
        (a.study_days().await?, a.server_features().await?.study_days),
        (None, FeatureSupport::Unknown)
    );
    Ok(())
}

#[tokio::test]
async fn anki_servers_turn_study_days_off() -> Result<(), MataFfiError> {
    let dir = TempDir::new("study-days-anki");
    let clock = TestClock(Arc::new(AtomicI64::new(START_MS)));
    let col = open_at(dir.path("a"), &clock)?;
    clock.advance_ms(1_000);
    let http: Arc<dyn SyncHttpTransport> = Arc::new(AnkiOnlyHttp(MemoryHttp::new(&clock)?));
    let settings = logged_in(&http).await?;
    let basic_id = notetype_id(&col, "Basic").await?;
    col.add_note(basic(1, basic_id, "海", "sea")).await?;
    col.sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    let up = col
        .full_sync(
            settings.clone(),
            FullSyncDirection::Upload,
            Some(http.clone()),
            None,
            None,
        )
        .await?;
    assert_eq!(up.study_days, StudyDaysSync::Unsupported);
    assert_eq!(
        col.server_features().await?.study_days,
        FeatureSupport::Unsupported
    );
    col.study_session(StudyScope::Collection)
        .await?
        .counts()
        .await?;
    assert_eq!(col.study_days().await?, None);
    Ok(())
}

// ---- AnkiWeb host redirect -------------------------------------------------------------

/// AnkiWeb's behaviour: `meta` sent anywhere but the account's sync host answers 308
/// Permanent Redirect with that host as `Location` (a base URL, not the meta URL).
struct AnkiWebHttp {
    inner: MemoryHttp,
    home: String,
    urls: Mutex<Vec<String>>,
}

impl SyncHttpTransport for AnkiWebHttp {
    fn post(
        &self,
        url: String,
        headers: Vec<HttpHeader>,
        body: Vec<u8>,
    ) -> Result<HttpResponse, MataFfiError> {
        if let Ok(mut urls) = self.urls.lock() {
            urls.push(url.clone());
        }
        if url.ends_with("/sync/meta") && !url.starts_with(&self.home) {
            return Ok(HttpResponse {
                status: 308,
                headers: vec![HttpHeader {
                    name: "Location".to_string(),
                    value: self.home.clone(),
                }],
                body: Vec::new(),
            });
        }
        self.inner.post(url, headers, body)
    }
}

#[tokio::test]
async fn sync_follows_ankiweb_host_redirect_and_reports_it() -> Result<(), MataFfiError> {
    const HOME: &str = "https://sync7.test/";
    let dir = TempDir::new("redirect");
    let clock = TestClock(Arc::new(AtomicI64::new(START_MS)));
    let col = open_at(dir.path("a"), &clock)?;
    clock.advance_ms(1_000);
    let web = Arc::new(AnkiWebHttp {
        inner: MemoryHttp::new(&clock)?,
        home: HOME.to_string(),
        urls: Mutex::new(Vec::new()),
    });
    let http: Arc<dyn SyncHttpTransport> = web.clone();
    let host_key = crate::sync_login(
        ENDPOINT.into(),
        "alice".into(),
        "secret".into(),
        Some(http.clone()),
    )
    .await?;
    let mut settings = SyncSettings {
        endpoint: ENDPOINT.to_string(),
        host_key,
        sync_media: true,
    };
    let basic_id = notetype_id(&col, "Basic").await?;
    col.add_note(basic(1, basic_id, "海", "sea")).await?;
    col.store_media("sea.mp3".to_string(), vec![7]).await?;

    // First contact: meta is redirected, the full-sync choice carries the new host.
    let first = col
        .sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    assert!(matches!(
        first.collection,
        CollectionSyncOutcome::FullSyncRequired { .. }
    ));
    assert_eq!(first.new_endpoint.as_deref(), Some(HOME));

    // The app persists it; the full sync and its media sync then talk to the home host only.
    settings.endpoint = HOME.to_string();
    let mark = web.urls.lock().map(|u| u.len()).unwrap_or_default();
    let up = col
        .full_sync(
            settings.clone(),
            FullSyncDirection::Upload,
            Some(http.clone()),
            None,
            None,
        )
        .await?;
    assert!(up.media_synced);
    assert_eq!(up.new_endpoint, None);
    let later: Vec<String> = web
        .urls
        .lock()
        .map(|u| u[mark..].to_vec())
        .unwrap_or_default();
    assert!(later.iter().any(|u| u.contains("/msync/")), "{later:?}");
    assert!(later.iter().all(|u| u.starts_with(HOME)), "{later:?}");

    // Within one sync, everything after the redirect (incl. media) goes to the new host.
    settings.endpoint = ENDPOINT.to_string();
    clock.advance_ms(1_000);
    col.add_note(basic(1, basic_id, "山", "mountain")).await?;
    let mark = web.urls.lock().map(|u| u.len()).unwrap_or_default();
    let again = col
        .sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    assert!(matches!(
        again.collection,
        CollectionSyncOutcome::Synced { .. }
    ));
    assert!(again.media_synced);
    assert_eq!(again.new_endpoint.as_deref(), Some(HOME));
    let later: Vec<String> = web
        .urls
        .lock()
        .map(|u| u[mark..].to_vec())
        .unwrap_or_default();
    assert!(later[0].starts_with(ENDPOINT) && later[0].ends_with("/sync/meta"));
    assert!(later[1..].iter().all(|u| u.starts_with(HOME)), "{later:?}");
    Ok(())
}

#[tokio::test]
async fn sync_refuses_redirect_that_drops_tls() -> Result<(), MataFfiError> {
    let dir = TempDir::new("redirect-downgrade");
    let clock = TestClock(Arc::new(AtomicI64::new(START_MS)));
    let col = open_at(dir.path("a"), &clock)?;
    let http: Arc<dyn SyncHttpTransport> = Arc::new(AnkiWebHttp {
        inner: MemoryHttp::new(&clock)?,
        home: "http://sync7.test/".to_string(),
        urls: Mutex::new(Vec::new()),
    });
    let host_key = crate::sync_login(
        ENDPOINT.into(),
        "alice".into(),
        "secret".into(),
        Some(http.clone()),
    )
    .await?;
    let settings = SyncSettings {
        endpoint: ENDPOINT.to_string(),
        host_key,
        sync_media: false,
    };
    match col.sync(settings, Some(http), None, None).await {
        Err(MataFfiError::Sync { message }) => assert!(message.contains("insecure"), "{message}"),
        other => panic!("expected a refused redirect, got {other:?}"),
    }
    Ok(())
}

#[test]
fn http_errors_are_summarised_for_users() {
    let nginx = "<html>\r\n<head><title>405 Not Allowed</title></head>\r\n<body>\r\n<center><h1>405 Not Allowed</h1></center>\r\n<hr><center>nginx</center>\r\n</body>\r\n</html>";
    assert_eq!(
        crate::sync::http_summary(405, nginx),
        "Server answered 405 Not Allowed"
    );
    assert_eq!(
        crate::sync::http_summary(502, nginx),
        "Server error 502 — try again later"
    );
    assert_eq!(
        crate::sync::http_summary(409, "no session"),
        "Server answered 409: no session"
    );
    assert_eq!(crate::sync::http_summary(400, ""), "Server answered 400");
    let long = "x".repeat(500);
    let summary = crate::sync::http_summary(400, &long);
    assert!(
        summary.ends_with('…') && summary.chars().count() < 240,
        "{summary}"
    );
}

/// Wraps [`MemoryHttp`] and blocks the first media download until released, like a
/// large media folder on a slow connection.
struct StallingMediaHttp {
    inner: MemoryHttp,
    entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl SyncHttpTransport for StallingMediaHttp {
    fn post(
        &self,
        url: String,
        headers: Vec<HttpHeader>,
        body: Vec<u8>,
    ) -> Result<HttpResponse, MataFfiError> {
        if url.ends_with("msync/downloadFiles") {
            let entered = self.entered.lock().ok().and_then(|mut e| e.take());
            if let Some(entered) = entered {
                let _ = entered.send(());
                if let Ok(release) = self.release.lock() {
                    let _ = release.recv();
                }
            }
        }
        self.inner.post(url, headers, body)
    }
}

/// Regression: opening a deck while media syncs (e.g. after a full download from
/// AnkiWeb) hung until every media file had arrived, because media sync held the
/// collection worker for its whole duration.
#[tokio::test]
async fn collection_stays_usable_while_media_syncs() -> Result<(), MataFfiError> {
    let dir = TempDir::new("media-busy");
    let clock = TestClock(Arc::new(AtomicI64::new(START_MS)));
    let a = open_at(dir.path("a"), &clock)?;
    clock.advance_ms(1_000);
    let b = Arc::new(open_at(dir.path("b"), &clock)?);
    clock.advance_ms(1_000);

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let stalling = Arc::new(StallingMediaHttp {
        inner: MemoryHttp::new(&clock)?,
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(release_rx),
    });
    let http: Arc<dyn SyncHttpTransport> = stalling.clone();
    let host_key = crate::sync_login(
        ENDPOINT.into(),
        "alice".into(),
        "secret".into(),
        Some(http.clone()),
    )
    .await?;
    let settings = SyncSettings {
        endpoint: ENDPOINT.to_string(),
        host_key,
        sync_media: true,
    };

    let basic_id = notetype_id(&a, "Basic").await?;
    a.add_note(basic(1, basic_id, "猫", "cat")).await?;
    a.store_media("cat.mp3".to_string(), vec![7; 16]).await?;
    a.sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    a.full_sync(
        settings.clone(),
        FullSyncDirection::Upload,
        Some(http.clone()),
        None,
        None,
    )
    .await?;

    clock.advance_ms(1_000);
    let downloading = {
        let (b, settings, http) = (b.clone(), settings.clone(), http.clone());
        tokio::spawn(async move {
            b.full_sync(
                settings,
                FullSyncDirection::Download,
                Some(http),
                None,
                None,
            )
            .await
        })
    };
    // Wait (off the runtime) until B's sync is stuck fetching media.
    tokio::task::spawn_blocking(move || entered_rx.recv())
        .await
        .map_err(|e| MataFfiError::unavailable(e.to_string()))?
        .map_err(|e| MataFfiError::unavailable(e.to_string()))?;

    // The collection part is done: decks and the downloaded note must be readable now.
    let decks = tokio::time::timeout(std::time::Duration::from_secs(2), b.decks()).await;
    let notes =
        tokio::time::timeout(std::time::Duration::from_secs(2), b.find_notes("猫".into())).await;
    let _ = release_tx.send(());
    let report = downloading
        .await
        .map_err(|e| MataFfiError::unavailable(e.to_string()))??;

    assert!(decks.is_ok(), "decks() blocked while media was syncing");
    assert!(
        !decks
            .map_err(|_| MataFfiError::unavailable("timeout"))??
            .is_empty()
    );
    assert_eq!(
        notes
            .map_err(|_| MataFfiError::unavailable("timeout"))??
            .len(),
        1
    );
    assert!(report.media_synced);
    assert_eq!(b.media("cat.mp3".to_string()).await?, Some(vec![7; 16]));
    Ok(())
}

#[derive(Default)]
struct PrepareProgress(Mutex<Vec<(u64, u64)>>);

impl crate::scheduling::SchedulerPrepareListener for PrepareProgress {
    fn on_progress(&self, replayed: u64, total: u64) {
        if let Ok(mut seen) = self.0.lock() {
            seen.push((replayed, total));
        }
    }
}

/// Opening cards on a freshly downloaded collection must not wait for the RWKV replay:
/// RWKV-Instant serves calendar order until `prepare_scheduler` finishes, then ranks, and
/// ranks again after every answer, since an answer moves the states other cards read.
#[tokio::test]
async fn instant_queue_falls_back_until_prepared_and_reranks_after_answers()
-> Result<(), MataFfiError> {
    let dir = TempDir::new("rwkv-cold");
    let (col, clock) = open(&dir)?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let mut ids = Vec::new();
    for i in 0..30 {
        ids.push(
            col.add_note(basic(1, basic_id, &format!("c{i}"), "x"))
                .await?
                .card_ids[0],
        );
    }
    // Enough history that the replay spans several slices (more than one deadline check).
    let session = col.review_session(1).await?;
    for round in 0..3 {
        for &id in &ids {
            session
                .answer(
                    id,
                    if round == 0 {
                        Rating::Easy
                    } else {
                        Rating::Good
                    },
                    1_500,
                )
                .await?;
        }
        clock.advance_ms(40 * DAY_SECS * 1_000);
    }
    // Past every interval so far, so all of them are due by the calendar too.
    clock.advance_ms(3 * 365 * DAY_MS);
    // A collection that arrives with history the model has not replayed, as after a
    // full-sync download: the RWKV cache in mata_state.db is gone.
    drop(session);
    drop(col);
    std::fs::remove_file(dir.path("mata_state.db"))?;
    let col = open_at(dir.0.clone(), &clock)?;

    let instant = col.review_session(1).await?;
    let cold = instant.queue(100).await?;
    assert!(!cold.is_empty());
    assert!(
        cold.iter()
            .filter(|q| q.kind == QueueKind::Review)
            .all(|q| q.retrievability.is_none()),
        "reviews come in calendar order while the replay is pending"
    );

    let progress = Arc::new(PrepareProgress::default());
    assert!(
        col.prepare_scheduler(Some(progress.clone())).await?,
        "the replay is reported, so the apps reload counts read in calendar order"
    );
    if let Ok(seen) = progress.0.lock() {
        assert!(
            seen.windows(2)
                .all(|w| w[0].0 <= w[1].0 && w[0].1 == w[1].1)
        );
    }
    assert!(
        !col.prepare_scheduler(None).await?,
        "a model already in sync replays nothing"
    );

    let ranked = instant.queue(100).await?;
    let reviews: Vec<&QueuedCard> = ranked
        .iter()
        .filter(|q| q.kind == QueueKind::Review)
        .collect();
    assert!(reviews.iter().all(|q| q.retrievability.is_some()));
    let counts = instant.counts().await?;
    assert_eq!(counts, QueueCounts::of(&ranked)?);
    let deck_counts = col.decks().await?;
    assert_eq!(
        deck_counts
            .iter()
            .find(|d| d.id == 1)
            .map(|d| d.review_count),
        Some(counts.review_count),
        "the deck list counts reviews the way the RWKV-Instant session queues them"
    );
    let Some(first) = reviews.first() else {
        return Ok(()); // random weights may predict everything above target
    };
    let answered = first.card_id;
    let before = rank_all(&col).await?;
    instant.answer(answered, Rating::Good, 1_000).await?;
    let after = rank_all(&col).await?;
    assert!(
        after
            .iter()
            .any(|(id, r)| *id != answered && before.get(id).is_some_and(|b| b != r)),
        "an answer re-ranks the other cards: the model states they read moved"
    );
    let after_queue = instant.queue(100).await?;
    assert_eq!(instant.counts().await?, QueueCounts::of(&after_queue)?);

    // Answers are followed as appended rows, not re-read: the result must still equal a
    // replay of the whole history by a collection whose RWKV cache is gone.
    for &id in reviews.iter().skip(1).take(3).map(|q| &q.card_id) {
        instant.answer(id, Rating::Again, 2_000).await?;
    }
    let followed = rank_all(&col).await?;
    drop(instant);
    drop(col);
    std::fs::remove_file(dir.path("mata_state.db"))?;
    let col = open_at(dir.0.clone(), &clock)?;
    col.prepare_scheduler(None).await?;
    assert_eq!(rank_all(&col).await?, followed);
    Ok(())
}

/// The review cards a fresh RWKV-Instant session queues, with their predicted recall.
async fn rank_all(col: &MataCollection) -> Result<BTreeMap<i64, f32>, MataFfiError> {
    let session = col.review_session(1).await?;
    Ok(session
        .queue(u32::MAX)
        .await?
        .into_iter()
        .filter_map(|q| q.retrievability.map(|r| (q.card_id, r)))
        .collect())
}

/// `next_card` is the five calls a study screen used to make per card, in one round trip.
#[tokio::test]
async fn next_card_matches_the_separate_calls() -> Result<(), MataFfiError> {
    let dir = TempDir::new("next-card");
    let (col, clock) = open(&dir)?;
    let basic_id = notetype_id(&col, "Basic").await?;
    for i in 0..3 {
        col.add_note(basic(1, basic_id, &format!("n{i}"), "x"))
            .await?;
    }
    clock.advance_ms(MINUTE_MS);
    let session = col.review_session(1).await?;
    let Some(next) = session.next_card().await? else {
        panic!("three new cards are due");
    };
    let queue = session.queue(u32::MAX).await?;
    assert_eq!(Some(&next.queued), queue.first());
    assert_eq!(next.counts, QueueCounts::of(&queue)?);
    assert_eq!(next.counts, session.counts().await?);
    assert_eq!(
        Some(next.card.clone()),
        col.card(next.queued.card_id).await?
    );
    assert_eq!(next.rendered, col.render_card(next.queued.card_id).await?);
    assert_eq!(next.preview, session.preview(next.queued.card_id).await?);

    for q in queue {
        session.answer(q.card_id, Rating::Easy, 1_000).await?;
        clock.advance_ms(1_000);
    }
    // Graduated cards come back only if the model already puts them below target recall.
    let next = session.next_card().await?;
    assert!(next.is_none_or(|n| n.queued.kind == QueueKind::Review && n.queued.retrievability.is_some()));
    Ok(())
}

/// Days before tracking come from the review log; tracked days from what devices saw.
#[tokio::test]
async fn cards_left_prefer_recorded_days_and_rebuild_the_rest() -> Result<(), MataFfiError> {
    let dir = TempDir::new("cards-left");
    let (col, clock) = open(&dir)?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let card = col.add_note(basic(1, basic_id, "一", "n")).await?.card_ids[0];
    let session = col.review_session(1).await?;
    // Again leaves it in a learning step, still owed at the day's end.
    session.answer(card, Rating::Again, 1_000).await?;
    clock.advance_days(1);
    let start = START_MS / 1000;
    let day = |n: i64| start - 3600 + n * DAY_SECS;
    let starts: Vec<i64> = (0..=3).map(day).collect();
    let civil = |n: i64| ((day(n) + 3600) / DAY_SECS) as i32;
    let civil_days: Vec<i32> = (0..3).map(civil).collect();
    let rebuilt = col.cards_left(starts.clone(), civil_days.clone()).await?;
    assert_eq!(rebuilt[0], Some(1), "{rebuilt:?}");

    // Tracking from the second day: its record wins, the third has none.
    let tracked = mata_core::StudyDays {
        since: mata_core::StudyDay(civil(1)),
        records: vec![mata_core::StudyDayRecord {
            day: mata_core::StudyDay(civil(1)),
            cards_left: 7,
            observed_at_ms: START_MS,
        }],
    };
    col.worker
        .call(move |state| {
            let sidecar = state.col.sidecar();
            sidecar.set_study_days_server(&mata_core::StudyDaysServer {
                endpoint: ENDPOINT.to_string(),
                support: mata_core::ServerSupport::Supported,
                last_error: None,
            })?;
            sidecar.merge_study_days(&tracked)?;
            Ok(())
        })
        .await?;
    assert_eq!(
        col.cards_left(starts.clone(), civil_days).await?,
        vec![rebuilt[0], Some(7), None]
    );
    assert!(matches!(
        col.cards_left(starts, vec![civil(0)]).await,
        Err(MataFfiError::InvalidInput { .. })
    ));
    Ok(())
}

/// A deck counts only its own cards' answers and what they still owe.
#[tokio::test]
async fn deck_statistics_cover_only_the_decks_cards() -> Result<(), MataFfiError> {
    let dir = TempDir::new("deck-stats");
    let (col, clock) = open(&dir)?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let kanji = col.create_deck("Kanji".into()).await?;
    let sub = col.create_deck("Kanji::N5".into()).await?;
    let other = col.create_deck("Other".into()).await?;
    let in_sub = col
        .add_note(basic(sub, basic_id, "一", "n"))
        .await?
        .card_ids[0];
    let elsewhere = col
        .add_note(basic(other, basic_id, "二", "n"))
        .await?
        .card_ids[0];
    let session = col.review_session(1).await?;
    session.answer(in_sub, Rating::Again, 1_500).await?;
    session.answer(elsewhere, Rating::Again, 2_000).await?;
    session.answer(elsewhere, Rating::Again, 3_000).await?;
    clock.advance_days(1);
    let start = START_MS / 1000;
    let starts: Vec<i64> = (0..=2).map(|n| start - 3600 + n * DAY_SECS).collect();
    let none = DayReviews {
        reviews: 0,
        answer_ms: 0,
    };
    assert_eq!(
        col.daily_reviews(starts.clone()).await?,
        vec![
            DayReviews {
                reviews: 3,
                answer_ms: 6_500
            },
            none
        ]
    );
    assert_eq!(
        col.deck_daily_reviews(kanji, starts.clone()).await?,
        vec![
            DayReviews {
                reviews: 1,
                answer_ms: 1_500
            },
            none
        ]
    );
    assert_eq!(
        col.deck_daily_reviews(other, starts.clone()).await?,
        vec![
            DayReviews {
                reviews: 2,
                answer_ms: 5_000
            },
            none
        ]
    );
    // Each deck's card is still in its learning step at the day's end.
    assert_eq!(col.deck_cards_left(kanji, starts.clone()).await?[0], 1);
    assert_eq!(col.deck_cards_left(other, starts.clone()).await?[0], 1);
    assert!(matches!(
        col.deck_daily_reviews(-5, starts).await,
        Err(MataFfiError::NotFound { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn daily_reviews_follow_the_callers_day_starts() -> Result<(), MataFfiError> {
    let dir = TempDir::new("activity");
    let (col, clock) = open(&dir)?;
    assert_eq!(col.rollover_hour().await?, 4);
    let basic_id = notetype_id(&col, "Basic").await?;
    let mut cards = Vec::new();
    for word in ["一", "二", "三"] {
        cards.extend(col.add_note(basic(1, basic_id, word, "n")).await?.card_ids);
    }
    let session = col.review_session(1).await?;
    // 22:13 UTC: two answers, then one two days later.
    session.answer(cards[0], Rating::Again, 1_000).await?;
    session.answer(cards[1], Rating::Good, 4_000).await?;
    clock.advance_days(2);
    // Longer than the default options' 60-second cap, which upstream records instead.
    session.answer(cards[2], Rating::Good, 90_000).await?;

    let start = START_MS / 1000;
    let day = |n: i64| start - 3600 + n * DAY_SECS;
    let days = |reviews: &[(u32, u64)]| -> Vec<DayReviews> {
        reviews
            .iter()
            .map(|&(reviews, answer_ms)| DayReviews { reviews, answer_ms })
            .collect()
    };
    assert_eq!(
        col.daily_reviews((0..=4).map(day).collect()).await?,
        days(&[(2, 5_000), (0, 0), (1, 60_000), (0, 0)])
    );
    // Boundaries off the 24-hour grid (as across a DST change) are taken as given.
    let short_first = vec![day(0) + 3600 + 60, day(1), day(3)];
    assert_eq!(
        col.daily_reviews(short_first).await?,
        days(&[(0, 0), (1, 60_000)])
    );

    for bad in [
        vec![],
        vec![day(0)],
        vec![day(1), day(0)],
        vec![day(0), day(0)],
    ] {
        assert!(matches!(
            col.daily_reviews(bad).await,
            Err(MataFfiError::InvalidInput { .. })
        ));
    }
    assert!(matches!(
        col.daily_reviews(vec![0, i64::MAX]).await,
        Err(MataFfiError::InvalidInput { .. })
    ));
    Ok(())
}

async fn set_bury_new(col: &MataCollection, bury_new: bool) -> Result<(), MataFfiError> {
    col.worker
        .call(move |state| {
            let conn = state.col.anki_connection();
            let blob: Vec<u8> = conn
                .query_row("SELECT config FROM deck_config WHERE id = 1", [], |r| {
                    r.get(0)
                })
                .map_err(MataError::from)?;
            let mut cfg = mata_core::schema_proto::decode_deck_config(&blob)?;
            cfg.bury_new = bury_new;
            conn.execute(
                "UPDATE deck_config SET config = ?1 WHERE id = 1",
                [mata_core::schema_proto::encode_deck_config(&cfg)],
            )
            .map_err(MataError::from)?;
            Ok(())
        })
        .await
}

async fn link(
    col: &MataCollection,
    src: i64,
    dst: i64,
    kind: mata_core::format::links::LinkKind,
) -> Result<(), MataFfiError> {
    col.worker
        .call(move |state| {
            state.col.link_notes(src, dst, kind, state.clock.as_ref())?;
            Ok(())
        })
        .await
}

#[tokio::test]
async fn linked_siblings_bury_and_prerequisites_hold_new_cards_back() -> Result<(), MataFfiError> {
    use mata_core::format::links::LinkKind;
    let dir = TempDir::new("links");
    let (col, clock) = open(&dir)?;
    without_repeat_spacing(&col).await?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let mut notes = Vec::new();
    let mut cards = Vec::new();
    for front in ["a", "b", "c", "d"] {
        let added = col.add_note(basic(1, basic_id, front, "x")).await?;
        notes.push(added.id);
        cards.push(added.card_ids[0]);
    }
    let [a, b, c, d] = [cards[0], cards[1], cards[2], cards[3]];
    link(&col, notes[1], notes[0], LinkKind::Sibling).await?;
    link(&col, notes[2], notes[3], LinkKind::Prerequisite).await?;
    let session = col.review_session(1).await?;
    let queued = |q: Vec<QueuedCard>| q.iter().map(|c| c.card_id).collect::<Vec<_>>();

    // c waits for d; without the preset's bury option linked siblings both show.
    assert_eq!(queued(session.queue(10).await?), vec![a, b, d]);
    set_bury_new(&col, true).await?;
    assert_eq!(queued(session.queue(10).await?), vec![a, d]);

    // An answer buries its siblings for the rest of the day, and a prerequisite that
    // graduates to review lets its dependant in.
    clock.advance_ms(MINUTE_MS);
    session.answer(a, Rating::Easy, 1_000).await?;
    let after_a = queued(session.queue(10).await?);
    assert!(
        after_a.contains(&d) && !after_a.contains(&b) && !after_a.contains(&c),
        "{after_a:?}"
    );
    clock.advance_ms(MINUTE_MS);
    session.answer(d, Rating::Easy, 1_000).await?;
    let after_d = queued(session.queue(10).await?);
    assert!(after_d.contains(&c) && !after_d.contains(&b), "{after_d:?}");
    assert_eq!(card(&col, d).await?.kind, CardKind::Review);
    assert_eq!(
        card(&col, b).await?.queue,
        CardQueue::New,
        "burying writes nothing Anki would sync"
    );

    // The next day a is no longer answered today, but its review shows before new cards
    // and, as upstream's queue builder does, keeps burying its new sibling.
    clock.advance_days(1);
    assert_eq!(queued(session.queue(10).await?), vec![d, a, c]);
    set_bury_new(&col, false).await?;
    assert_eq!(queued(session.queue(10).await?), vec![d, a, b, c]);
    Ok(())
}

/// New cards studied today count against the shared daily review budget for further new
/// cards without blocking due reviews, and a card forgotten/reset and re-introduced today
/// still counts as a new card introduction.
#[tokio::test]
async fn new_cards_respect_shared_review_limit_and_reset_markers() -> Result<(), MataFfiError> {
    let dir = TempDir::new("shared-limits");
    let (col, clock) = open(&dir)?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let mut cards = Vec::new();
    for i in 0..10 {
        cards.push(
            col.add_note(basic(1, basic_id, &format!("n{i}"), "x"))
                .await?
                .card_ids[0],
        );
    }
    // Set new_per_day = 20, reviews_per_day = 3 on the default preset.
    col.worker
        .call(|state| {
            let conn = state.col.anki_connection();
            let blob: Vec<u8> = conn
                .query_row("SELECT config FROM deck_config WHERE id = 1", [], |r| {
                    r.get(0)
                })
                .map_err(MataError::from)?;
            let mut cfg = mata_core::schema_proto::decode_deck_config(&blob)?;
            cfg.new_per_day = 20;
            cfg.reviews_per_day = 3;
            let encoded = mata_core::schema_proto::encode_deck_config(&cfg);
            conn.execute("UPDATE deck_config SET config = ?1 WHERE id = 1", [encoded])
                .map_err(MataError::from)?;
            Ok(())
        })
        .await?;
    clock.advance_ms(MINUTE_MS);
    let session = col.review_session(1).await?;
    let new_count = |q: Vec<QueuedCard>| q.iter().filter(|c| c.kind == QueueKind::New).count();
    assert_eq!(new_count(session.queue(100).await?), 3);

    // Answering 3 new cards exhausts the shared review limit of 3 for further new cards.
    for &id in &cards[..3] {
        session.answer(id, Rating::Easy, 1_000).await?;
        clock.advance_ms(1_000);
    }
    assert_eq!(
        new_count(session.queue(100).await?),
        0,
        "new cards studied today must count against the shared review limit"
    );

    // Next day: forget/reset cards[0] (creating a type=4, ease=0, factor=0 marker) and
    // re-study it as new. It must count toward new_done despite its earlier revlog row.
    clock.advance_days(1);
    let reset_id = clock.now_epoch_ms();
    let card0 = cards[0];
    col.worker
        .call(move |state| {
            let conn = state.col.anki_connection();
            conn.execute(
                "UPDATE cards SET type = 0, queue = 0, ivl = 0, reps = 0, left = 0 WHERE id = ?1",
                [card0],
            )
            .map_err(MataError::from)?;
            conn.execute(
                "INSERT INTO revlog (id, cid, usn, ease, ivl, lastIvl, factor, time, type)
                 VALUES (?1, ?2, -1, 0, 0, 0, 0, 0, 4)",
                (reset_id, card0),
            )
            .map_err(MataError::from)?;
            Ok(())
        })
        .await?;
    clock.advance_ms(MINUTE_MS);
    let before = new_count(session.queue(100).await?);
    assert!(before >= 2, "expected at least 2 new cards, got {before}");
    session.answer(card0, Rating::Easy, 1_000).await?;
    clock.advance_ms(1_000);
    assert_eq!(
        new_count(session.queue(100).await?),
        before - 1,
        "re-introducing a forgotten card must decrement today's new allowance"
    );
    Ok(())
}

/// A lone learning card answered Again must not end the session during `min_elapsed_secs`:
/// when nothing else is left, the session still offers it (preferring cards past
/// `min_elapsed_secs` first).
#[tokio::test]
async fn lone_learning_card_does_not_finish_session_during_min_elapsed_secs()
-> Result<(), MataFfiError> {
    let dir = TempDir::new("lone-learning-elapsed");
    let (col, clock) = open(&dir)?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let a = col
        .add_note(basic(1, basic_id, "一", "one"))
        .await?
        .card_ids[0];
    clock.advance_ms(MINUTE_MS);
    let session = col.review_session(1).await?;
    // Default repeat spacing is 5 intervening reviews and 30 s elapsed.
    session.answer(a, Rating::Again, 1_000).await?;
    // Immediately after answering (0 s elapsed < 30 s), no other card exists.
    let next = session
        .next_card()
        .await?
        .ok_or_else(|| MataFfiError::not_found("lone learning card must stay in queue"))?;
    assert_eq!(next.queued.card_id, a);
    assert_eq!(next.queued.kind, QueueKind::Learning);
    Ok(())
}

/// Queue building stays healthy when a synced review's timestamp is ahead of the local clock.
#[tokio::test]
async fn queue_succeeds_when_clock_lags_behind_synced_review() -> Result<(), MataFfiError> {
    let dir = TempDir::new("clock-skew");
    let (col, clock) = open(&dir)?;
    without_repeat_spacing(&col).await?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let a = col
        .add_note(basic(1, basic_id, "前", "front"))
        .await?
        .card_ids[0];
    let b = col
        .add_note(basic(1, basic_id, "後", "back"))
        .await?
        .card_ids[0];
    let session = col.review_session(1).await?;
    session.answer(a, Rating::Easy, 1_000).await?;
    clock.advance_ms(1_000);
    session.answer(b, Rating::Easy, 1_000).await?;
    // Advance 5 days and answer `a`, then step clock back 3 days (simulating synced future
    // review from a fast-clock peer).
    clock.advance_days(5);
    session.answer(a, Rating::Good, 1_000).await?;
    clock.advance_ms(-3 * DAY_MS);
    let queue = session.queue(10).await?;
    assert!(
        queue
            .iter()
            .filter_map(|q| q.retrievability)
            .all(f32::is_finite)
    );
    Ok(())
}

/// After an undo on a collection with more than one rebuild slice (>64 reviews),
/// `prepare_scheduler` rebuilds cleanly and restores RWKV-Instant ranking.
#[tokio::test]
async fn undo_and_prepare_scheduler_restore_instant_ranking() -> Result<(), MataFfiError> {
    let dir = TempDir::new("undo-rebuild");
    let (col, clock) = open(&dir)?;
    without_repeat_spacing(&col).await?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let mut ids = Vec::new();
    for i in 0..30 {
        ids.push(
            col.add_note(basic(1, basic_id, &format!("u{i}"), "x"))
                .await?
                .card_ids[0],
        );
    }
    let session = col.review_session(1).await?;
    for round in 0..3 {
        for &id in &ids {
            session
                .answer(
                    id,
                    if round == 0 {
                        Rating::Easy
                    } else {
                        Rating::Good
                    },
                    1_000,
                )
                .await?;
            clock.advance_ms(1_000);
        }
        clock.advance_days(40);
    }
    clock.advance_days(365);
    col.prepare_scheduler(None).await?;
    session.answer(ids[0], Rating::Good, 1_000).await?;
    session.undo().await?;
    col.prepare_scheduler(None).await?;
    let queue = session.queue(100).await?;
    let reviews: Vec<_> = queue
        .iter()
        .filter(|q| q.kind == QueueKind::Review)
        .collect();
    assert!(!reviews.is_empty());
    assert!(
        reviews.iter().all(|q| q.retrievability.is_some()),
        "RWKV-Instant must be active after undo + prepare_scheduler"
    );
    Ok(())
}

#[tokio::test]
async fn review_step_counts_record_undo_and_sync() -> Result<(), MataFfiError> {
    let dir = TempDir::new("step-counts");
    let clock = TestClock(Arc::new(AtomicI64::new(START_MS)));
    let a = open_at(dir.path("a"), &clock)?;
    clock.advance_ms(1_000);
    let b = open_at(dir.path("b"), &clock)?;
    let http: Arc<dyn SyncHttpTransport> = Arc::new(MemoryHttp::new(&clock)?);
    let settings = logged_in(&http).await?;
    without_repeat_spacing(&a).await?;
    let basic_id = notetype_id(&a, "Basic").await?;

    let mut ids = Vec::new();
    for i in 0..3 {
        ids.push(
            a.add_note(basic(1, basic_id, &format!("sc{i}"), "ans"))
                .await?
                .card_ids[0],
        );
    }
    a.prepare_scheduler(None).await?;
    let col_session = a.study_session(StudyScope::Collection).await?;

    // Answer card 0 as Good (moves to learning) and check recorded counts match the queue.
    let r0 = col_session.answer(ids[0], Rating::Good, 1_000).await?;
    let c0 = col_session.counts().await?;
    clock.advance_ms(1_000);

    // Answer card 1 as Easy (graduates) and check recorded counts match the queue.
    let r1 = col_session.answer(ids[1], Rating::Easy, 1_000).await?;
    let c1 = col_session.counts().await?;
    clock.advance_ms(1_000);

    let recorded = a.review_step_counts(0, i64::MAX).await?;
    assert_eq!(
        recorded,
        vec![
            crate::ReviewStepCounts {
                revlog_id: r0.revlog_id,
                new_count: c0.new_count,
                learn_count: c0.learn_count,
                review_count: c0.review_count,
            },
            crate::ReviewStepCounts {
                revlog_id: r1.revlog_id,
                new_count: c1.new_count,
                learn_count: c1.learn_count,
                review_count: c1.review_count,
            },
        ]
    );

    // Undoing r1 drops its step count atomically.
    col_session.undo().await?;
    let after_undo = a.review_step_counts(0, i64::MAX).await?;
    assert_eq!(after_undo.len(), 1);
    assert_eq!(after_undo[0].revlog_id, r0.revlog_id);

    // Syncing through a Mata server replicates step counts to device B.
    a.sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    a.full_sync(
        settings.clone(),
        FullSyncDirection::Upload,
        Some(http.clone()),
        None,
        None,
    )
    .await?;
    b.sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    b.full_sync(
        settings.clone(),
        FullSyncDirection::Download,
        Some(http.clone()),
        None,
        None,
    )
    .await?;
    assert_eq!(b.review_step_counts(0, i64::MAX).await?, after_undo);

    // A subsequent delta sync carries new step counts from B back to A.
    b.prepare_scheduler(None).await?;
    let b_session = b.study_session(StudyScope::Collection).await?;
    clock.advance_ms(1_000);
    let r2 = b_session.answer(ids[2], Rating::Easy, 1_000).await?;
    let c2 = b_session.counts().await?;
    b.sync(settings.clone(), Some(http.clone()), None, None)
        .await?;
    a.sync(settings.clone(), Some(http.clone()), None, None)
        .await?;

    let expected = vec![
        after_undo[0],
        crate::ReviewStepCounts {
            revlog_id: r2.revlog_id,
            new_count: c2.new_count,
            learn_count: c2.learn_count,
            review_count: c2.review_count,
        },
    ];
    assert_eq!(a.review_step_counts(0, i64::MAX).await?, expected);
    assert_eq!(b.review_step_counts(0, i64::MAX).await?, expected);
    Ok(())
}

#[tokio::test]
async fn study_steps_sum_deck_subtrees_and_mark_answers_in_scope() -> Result<(), MataFfiError> {
    let dir = TempDir::new("study-steps");
    let clock = TestClock(Arc::new(AtomicI64::new(START_MS)));
    let col = open_at(dir.path("a"), &clock)?;
    without_repeat_spacing(&col).await?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let japanese = col.create_deck("Japanese".to_string()).await?;
    let kaishi = col.create_deck("Japanese::Kaishi".to_string()).await?;
    let spanish = col.create_deck("Spanish".to_string()).await?;
    let add = async |deck: i64, front: &str| -> Result<i64, MataFfiError> {
        Ok(col
            .add_note(basic(deck, basic_id, front, "ans"))
            .await?
            .card_ids[0])
    };
    let k0 = add(kaishi, "k0").await?;
    let k1 = add(kaishi, "k1").await?;
    let s0 = add(spanish, "s0").await?;
    add(spanish, "s1").await?;
    col.prepare_scheduler(None).await?;
    let session = col.study_session(StudyScope::Collection).await?;
    let japanese_scope = StudyScope::Deck { deck_id: japanese };
    let spanish_scope = StudyScope::Deck { deck_id: spanish };

    let mut answers = Vec::new();
    for (card, rating) in [(k0, Rating::Good), (s0, Rating::Again), (k1, Rating::Easy)] {
        let result = session.answer(card, rating, 1_000).await?;
        let japanese_left = col.study_overview(japanese_scope).await?.counts;
        let spanish_left = col.study_overview(spanish_scope).await?.counts;
        answers.push((
            result.revlog_id,
            session.counts().await?,
            japanese_left,
            spanish_left,
        ));
        clock.advance_ms(1_000);
    }

    let collection = col.study_steps(StudyScope::Collection, 0, i64::MAX).await?;
    let expected: Vec<_> = answers
        .iter()
        .zip([3, 1, 4])
        .map(|(&(id, left, _, _), rating)| crate::StudyStep {
            answered_at_ms: id,
            rating,
            in_scope: true,
            left: Some(left),
        })
        .collect();
    assert_eq!(collection, expected);

    // Spanish answers still step the Japanese queue (shared model state), so they stay in
    // the deck's chart, marked as answered elsewhere.
    let japanese_steps = col.study_steps(japanese_scope, 0, i64::MAX).await?;
    let in_scope: Vec<_> = japanese_steps.iter().map(|s| s.in_scope).collect();
    assert_eq!(in_scope, [true, false, true]);
    let left: Vec<_> = japanese_steps.iter().map(|s| s.left).collect();
    assert_eq!(left, answers.iter().map(|a| Some(a.2)).collect::<Vec<_>>());
    let spanish_steps = col.study_steps(spanish_scope, 0, i64::MAX).await?;
    let left: Vec<_> = spanish_steps.iter().map(|s| s.left).collect();
    assert_eq!(left, answers.iter().map(|a| Some(a.3)).collect::<Vec<_>>());
    for steps in [&japanese_steps, &spanish_steps] {
        for (step, sum) in steps.iter().zip(&answers) {
            assert_eq!(step.answered_at_ms, sum.0);
        }
    }

    // A window only returns what it covers, and an inverted one is refused.
    let middle = col
        .study_steps(StudyScope::Collection, answers[1].0, answers[2].0)
        .await?;
    assert_eq!(middle, expected[1..2]);
    assert!(col.study_steps(StudyScope::Collection, 2, 1).await.is_err());
    Ok(())
}

/// Regression: undoing a review must rewind `RwkvEngine` in place instead of starting a
/// full history rebuild that causes the immediate `next_card` call to fall back to
/// calendar-due order (different card and sharply lower review count).
#[tokio::test]
async fn undo_keeps_rwkv_instant_queue_and_returns_same_card() -> Result<(), MataFfiError> {
    let dir = TempDir::new("undo-rwkv-rewind");
    let clock = TestClock(Arc::new(AtomicI64::new(START_MS)));
    let col = open_at(dir.path("col"), &clock)?;
    let basic_id = notetype_id(&col, "Basic").await?;

    // More than REBUILD_ROWS_PER_CHECK (64) reviews so a fallback rebuild cannot finish
    // within a single zero-duration `next_card` call.
    let mut card_ids = Vec::with_capacity(70);
    for i in 0..70 {
        clock.advance_ms(10);
        let note = col
            .add_note(basic(1, basic_id, &format!("q{i}"), &format!("a{i}")))
            .await?;
        card_ids.push(note.card_ids[0]);
    }
    col.prepare_scheduler(None).await?;
    let session = col.study_session(StudyScope::Collection).await?;
    for &cid in &card_ids {
        clock.advance_ms(1_000);
        session.answer(cid, Rating::Easy, 1_000).await?;
    }

    // Advance 30 days so RWKV-Instant recall drops below target retention, while pushing
    // calendar `due` far into the future so calendar-due order has 0 reviews.
    clock.advance_ms(30 * DAY_MS);
    col.worker
        .call(|state| {
            state
                .col
                .anki_connection()
                .execute("UPDATE cards SET due = 10000 WHERE queue = 2", [])
                .map_err(mata_core::MataError::from)?;
            Ok(())
        })
        .await?;

    let before = session
        .next_card()
        .await?
        .ok_or_else(|| MataFfiError::not_found("RWKV-Instant due review"))?;
    assert!(
        before.queued.retrievability.is_some(),
        "expected RWKV-Instant ranked review before answer"
    );
    assert!(
        before.counts.review_count > 10,
        "expected many RWKV-due reviews, got {}",
        before.counts.review_count
    );

    clock.advance_ms(2_000);
    session.answer(before.card.id, Rating::Good, 2_000).await?;
    clock.advance_ms(1_000);
    let undone = session.undo().await?;
    assert_eq!(undone.card.id, before.card.id);

    // Immediately after undo (no `prepare_scheduler` call), the queue must still be
    // RWKV-Instant ranked, return the same card, and preserve the review count.
    let after = session
        .next_card()
        .await?
        .ok_or_else(|| MataFfiError::not_found("RWKV-Instant due review after undo"))?;
    assert_eq!(after.card.id, before.card.id);
    assert!(
        after.queued.retrievability.is_some(),
        "queue fell back to calendar order after undo"
    );
    assert_eq!(after.counts.review_count, before.counts.review_count);
    Ok(())
}

/// Undo across every kind of answer the study screen produces (new, learning, relearning
/// and review cards, all four ratings, single and multi-level undo, with the deck list,
/// overview and flag calls the app interleaves) must bring back exactly the card and
/// counts shown before the answer, still RWKV-Instant ranked, without a history rebuild.
#[tokio::test]
async fn undo_restores_queue_across_answer_kinds() -> Result<(), MataFfiError> {
    let dir = TempDir::new("undo-answer-kinds");
    let clock = TestClock(Arc::new(AtomicI64::new(START_MS)));
    let col = open_at(dir.path("col"), &clock)?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let mut card_ids = Vec::new();
    for i in 0..110 {
        clock.advance_ms(10);
        let note = col
            .add_note(basic(1, basic_id, &format!("q{i}"), &format!("a{i}")))
            .await?;
        card_ids.push(note.card_ids[0]);
    }
    col.prepare_scheduler(None).await?;
    let session = col.study_session(StudyScope::Collection).await?;
    for &cid in &card_ids[..90] {
        clock.advance_ms(1_000);
        session.answer(cid, Rating::Easy, 1_000).await?;
    }
    clock.advance_ms(20 * DAY_MS);

    let ratings = [Rating::Again, Rating::Hard, Rating::Good, Rating::Easy];
    let mut lcg: u64 = 0x5EED;
    let mut next = move |n: u64| {
        lcg = lcg.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (lcg >> 33) % n
    };
    let mut undos = 0;
    for step in 0..80 {
        clock.advance_ms(1_000 + next(60_000) as i64);
        // Rank afresh now: a ranking from earlier in the learn-ahead window is reused
        // otherwise, and its recall would differ from the post-undo one in the last bits.
        col.worker
            .call(|state| {
                state.instant_ranking = None;
                Ok(())
            })
            .await?;
        let Some(before) = session.next_card().await? else {
            break;
        };
        if next(4) == 0 {
            col.set_card_flag(vec![before.card.id], crate::types::CardFlag::Red)
                .await?;
        }
        if next(4) == 0 {
            col.decks().await?;
            col.study_overview(StudyScope::Collection).await?;
        }
        let levels = match next(6) {
            0 => 2,
            1 | 2 => 1,
            _ => 0,
        };
        session
            .answer(before.card.id, ratings[next(4) as usize], 1_000)
            .await?;
        let mut answered = 1;
        if levels == 2
            && let Some(second) = session.next_card().await?
        {
            session
                .answer(second.card.id, ratings[next(4) as usize], 1_000)
                .await?;
            answered = 2;
        }
        session.next_card().await?;
        if next(3) == 0 {
            col.decks().await?;
        }
        if levels == 0 {
            continue;
        }
        for _ in 0..answered {
            session.undo().await?;
            undos += 1;
        }
        let after = session
            .next_card()
            .await?
            .ok_or_else(|| MataFfiError::not_found(format!("step {step}: empty after undo")))?;
        let rebuilding = col
            .worker
            .call(|state| Ok(state.rwkv_rebuild.is_some()))
            .await?;
        assert!(!rebuilding, "step {step}: undo started a history rebuild");
        assert_eq!(
            (after.card.id, after.counts, after.queued.kind),
            (before.card.id, before.counts, before.queued.kind),
            "step {step}: undo of {answered} answer(s) did not restore the queue"
        );
        assert_eq!(
            after.queued.retrievability.map(f32::to_bits),
            before.queued.retrievability.map(f32::to_bits),
            "step {step}: recall changed after undo"
        );
    }
    assert!(undos > 20, "only {undos} undos exercised");
    Ok(())
}

#[tokio::test]
async fn empty_cards_report_and_removal() -> Result<(), MataFfiError> {
    let dir = TempDir::new("empty-cards");
    let (col, _) = open(&dir)?;
    let cloze_id = notetype_id(&col, "Cloze").await?;
    let input = |text: &str| NewNoteInput {
        deck_id: 1,
        notetype_id: cloze_id,
        fields: vec![text.to_string(), String::new()],
        tags: vec![],
        allow_duplicate: false,
    };
    let two = col.add_note(input("{{c1::a}} {{c2::b}}")).await?;
    let one = col.add_note(input("{{c1::c}}")).await?;
    col.update_note_fields(two.id, vec!["{{c2::b}}".to_string(), String::new()])
        .await?;
    col.update_note_fields(one.id, vec!["plain".to_string(), String::new()])
        .await?;

    let report = col.empty_cards().await?;
    assert_eq!(report.len(), 2);
    assert_eq!(report[0].note_id, two.id);
    assert_eq!(report[0].notetype_name, "Cloze");
    assert_eq!(report[0].card_names, vec!["Cloze 1".to_string()]);
    assert!(!report[0].will_delete_note);
    assert_eq!(report[1].sort_field, "plain");
    assert!(report[1].will_delete_note);

    let removal = col.remove_empty_cards(true).await?;
    assert_eq!((removal.removed_cards, removal.removed_notes), (1, 0));
    assert!(col.note(one.id).await?.is_some(), "kept with its only card");
    let removal = col.remove_empty_cards(false).await?;
    assert_eq!((removal.removed_cards, removal.removed_notes), (1, 1));
    assert!(col.note(one.id).await?.is_none());
    assert!(col.empty_cards().await?.is_empty());
    Ok(())
}

async fn record_replay_checkpoints(col: &MataCollection) -> Result<(), MataFfiError> {
    col.worker
        .call(|state| {
            state
                .col
                .sidecar()
                .set_study_days_server(&mata_core::StudyDaysServer {
                    endpoint: ENDPOINT.to_string(),
                    support: mata_core::ServerSupport::Supported,
                    last_error: None,
                })?;
            Ok(())
        })
        .await
}

async fn replay_checkpoints(
    col: &MataCollection,
) -> Result<Vec<mata_core::ReplayCheckpoint>, MataFfiError> {
    col.worker
        .call(|state| Ok(state.col.sidecar().replay_checkpoints()?))
        .await
}

async fn snapshot(
    col: &MataCollection,
    dir: &TempDir,
    name: &str,
) -> Result<(PathBuf, PathBuf), MataFfiError> {
    std::fs::create_dir_all(&dir.0)?;
    let anki = dir.path(&format!("{name}.anki2"));
    let layer = dir.path(&format!("{name}.mata"));
    let (a, l) = (anki.clone(), layer.clone());
    col.worker
        .call(move |state| {
            mata_core::export_sqlite_file(&state.col, &a)?;
            mata_core::export_layer_file(&state.col, &l)?;
            Ok(())
        })
        .await?;
    Ok((anki, layer))
}

/// Everything the server's replay job reads from the device's collection.
async fn replay_inputs(
    col: &MataCollection,
    after: i64,
) -> Result<
    (
        Vec<crate::replay::LoggedAnswer>,
        Vec<mata_core::ReplayCheckpoint>,
        crate::replay::CollectionSummary,
    ),
    MataFfiError,
> {
    col.worker
        .call(move |state| {
            Ok((
                crate::replay::answers_after(&state.col, after)?,
                state.col.sidecar().replay_checkpoints()?,
                crate::replay::summary(&state.col)?,
            ))
        })
        .await
}

async fn replay_on_copy(
    copy: Arc<crate::replay::ReplayCopy>,
    col: &MataCollection,
) -> Result<crate::replay::ReplayRun, MataFfiError> {
    let after = {
        let copy = Arc::clone(&copy);
        tokio::task::spawn_blocking(move || copy.last_revlog_id())
            .await
            .map_err(|e| MataFfiError::unavailable(e.to_string()))??
    };
    let (answers, checkpoints, live) = replay_inputs(col, after).await?;
    tokio::task::spawn_blocking(move || copy.replay(answers, checkpoints, live))
        .await
        .map_err(|e| MataFfiError::unavailable(e.to_string()))?
}

/// Answers a few cards from the collection-wide queue, returning the revlog ids.
async fn study(
    col: &MataCollection,
    clock: &TestClock,
    ratings: &[Rating],
) -> Result<Vec<i64>, MataFfiError> {
    let session = col.study_session(StudyScope::Collection).await?;
    let mut ids = Vec::new();
    for rating in ratings {
        let Some(next) = session.next_card().await? else {
            break;
        };
        clock.advance_ms(7_000);
        ids.push(
            session
                .answer(next.card.id, *rating, 4_000)
                .await?
                .revlog_id,
        );
    }
    Ok(ids)
}

#[tokio::test]
async fn answers_record_replay_checkpoints_and_undo_drops_them() -> Result<(), MataFfiError> {
    let dir = TempDir::new("replay-checkpoints");
    let (col, clock) = open(&dir)?;
    let basic_id = notetype_id(&col, "Basic").await?;
    for i in 0..4 {
        col.add_note(basic(1, basic_id, &format!("f{i}"), "b"))
            .await?;
    }
    study(&col, &clock, &[Rating::Good]).await?;
    assert!(
        replay_checkpoints(&col).await?.is_empty(),
        "no checkpoints without a study-days server"
    );

    record_replay_checkpoints(&col).await?;
    let ids = study(&col, &clock, &[Rating::Again, Rating::Good, Rating::Easy]).await?;
    let stored = replay_checkpoints(&col).await?;
    assert_eq!(stored.iter().map(|c| c.revlog_id).collect::<Vec<_>>(), ids);
    for c in &stored {
        c.validate()
            .map_err(|e| MataFfiError::unavailable(e.to_string()))?;
    }

    let session = col.study_session(StudyScope::Collection).await?;
    let undone = session.undo().await?;
    assert_eq!(undone.removed_revlog_id, ids[2]);
    assert_eq!(
        replay_checkpoints(&col)
            .await?
            .iter()
            .map(|c| c.revlog_id)
            .collect::<Vec<_>>(),
        ids[..2].to_vec()
    );
    Ok(())
}

#[tokio::test]
async fn replay_copy_reproduces_the_device_across_days_offsets_and_pauses()
-> Result<(), MataFfiError> {
    let dir = TempDir::new("replay-copy");
    let (col, clock) = open(&dir)?;
    without_repeat_spacing(&col).await?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let other = col.create_deck("Other".to_string()).await?;
    for i in 0..6 {
        col.add_note(basic(1, basic_id, &format!("d{i}"), "b"))
            .await?;
        col.add_note(basic(other, basic_id, &format!("o{i}"), "b"))
            .await?;
    }
    record_replay_checkpoints(&col).await?;
    let scratch = TempDir::new("replay-copy-scratch");
    let (anki, layer) = snapshot(&col, &scratch, "seed").await?;
    let copy = {
        let copy_dir = scratch.path("copy");
        tokio::task::spawn_blocking(move || -> Result<_, MataFfiError> {
            let copy = crate::replay::ReplayCopy::open(copy_dir)?;
            copy.seed(&anki, &layer)?;
            Ok(Arc::new(copy))
        })
        .await
        .map_err(|e| MataFfiError::unavailable(e.to_string()))??
    };

    use Rating::{Again, Easy, Good, Hard};
    study(&col, &clock, &[Good, Again, Good, Hard, Easy, Good, Again]).await?;
    let first = replay_on_copy(Arc::clone(&copy), &col).await?;
    assert!(first.stopped.is_none(), "{:?}", first.stopped);
    assert!(first.in_step);
    assert_eq!(first.replayed, 7);

    col.set_utc_offset(9 * 3600).await?;
    clock.advance_ms(30 * MINUTE_MS);
    study(&col, &clock, &[Good, Good, Again]).await?;
    col.set_deck_paused(other, true).await?;
    clock.advance_days(1);
    study(&col, &clock, &[Good, Hard, Good, Again, Good]).await?;
    col.set_deck_paused(other, false).await?;
    col.set_utc_offset(-5 * 3600).await?;
    clock.advance_days(3);
    study(&col, &clock, &[Good, Good, Easy, Again, Good, Good]).await?;

    let device = replay_checkpoints(&col).await?;
    let second = replay_on_copy(Arc::clone(&copy), &col).await?;
    assert!(second.stopped.is_none(), "{:?}", second.stopped);
    assert!(second.in_step, "the copy ends where the device is");
    // Every checkpoint is judged; the first run's ones, which nobody deleted, come too late.
    assert_eq!(second.checks.len(), device.len());
    let late = second
        .checks
        .iter()
        .filter(|c| {
            c.verdict == mata_core::ReplayVerdict::NotComparable(mata_core::NotComparable::Late)
        })
        .count();
    assert_eq!(late, first.checks.len());
    let others: Vec<_> = second
        .checks
        .iter()
        .filter(|c| matches!(c.verdict, mata_core::ReplayVerdict::NotComparable(why) if why != mata_core::NotComparable::Late))
        .map(|c| (c.device.revlog_id, c.verdict))
        .collect();
    assert!(
        others.is_empty(),
        "every replayed answer is comparable: {others:?}"
    );
    let mismatches: Vec<_> = second
        .checks
        .iter()
        .filter(|c| matches!(c.verdict, mata_core::ReplayVerdict::Mismatch))
        .collect();
    assert!(mismatches.is_empty(), "{mismatches:#?}");
    assert!(
        second
            .checks
            .iter()
            .any(|c| c.verdict == mata_core::ReplayVerdict::Match),
        "{:#?}",
        second.checks
    );
    Ok(())
}

#[tokio::test]
async fn replay_flags_a_device_count_it_cannot_reproduce() -> Result<(), MataFfiError> {
    let dir = TempDir::new("replay-mismatch");
    let (col, clock) = open(&dir)?;
    let basic_id = notetype_id(&col, "Basic").await?;
    for i in 0..5 {
        col.add_note(basic(1, basic_id, &format!("m{i}"), "b"))
            .await?;
    }
    record_replay_checkpoints(&col).await?;
    let scratch = TempDir::new("replay-mismatch-scratch");
    let (anki, layer) = snapshot(&col, &scratch, "seed").await?;
    let copy_dir = scratch.path("copy");
    let copy = tokio::task::spawn_blocking(move || -> Result<_, MataFfiError> {
        let copy = crate::replay::ReplayCopy::open(copy_dir)?;
        copy.seed(&anki, &layer)?;
        Ok(Arc::new(copy))
    })
    .await
    .map_err(|e| MataFfiError::unavailable(e.to_string()))??;
    let ids = study(&col, &clock, &[Rating::Good, Rating::Again, Rating::Good]).await?;
    col.worker
        .call(|state| {
            let sidecar = state.col.sidecar();
            let mut stored = sidecar.replay_checkpoints()?;
            stored[1].new_count += 2;
            sidecar.put_replay_checkpoints(&stored)?;
            Ok(())
        })
        .await?;

    let run = replay_on_copy(copy, &col).await?;
    let verdicts: Vec<_> = run
        .checks
        .iter()
        .map(|c| (c.device.revlog_id, c.verdict))
        .collect();
    assert_eq!(
        verdicts,
        vec![
            (ids[0], mata_core::ReplayVerdict::Match),
            (ids[1], mata_core::ReplayVerdict::Mismatch),
            (ids[2], mata_core::ReplayVerdict::Match),
        ]
    );
    assert!(
        run.in_step,
        "a wrong count leaves the replayed collection alone"
    );
    Ok(())
}
