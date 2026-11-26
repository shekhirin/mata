use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use mata_core::Clock;

use crate::ankiconnect::{AnkiConnectGuiCallbacks, AnkiConnectSettings};
use crate::collection::MataCollection;
use crate::error::MataFfiError;
use crate::review::{Rating, SchedulerKind};
use crate::types::{CardKind, CardQueue, NewNoteInput};

const DAY_MS: i64 = 86_400_000;
/// 2023-11-14T22:13:20Z: fixed so day numbers are reproducible.
const START_MS: i64 = 1_700_000_000_000;

#[derive(Clone)]
struct TestClock(Arc<AtomicI64>);

impl TestClock {
    fn advance_days(&self, days: i64) {
        self.0.fetch_add(days * DAY_MS, Ordering::SeqCst);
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
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open(dir: &TempDir) -> Result<(MataCollection, TestClock), MataFfiError> {
    let clock = TestClock(Arc::new(AtomicI64::new(START_MS)));
    let col = MataCollection::open_with(dir.0.clone(), Box::new(clock.clone()))?;
    Ok((col, clock))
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

#[tokio::test]
async fn add_render_review_undo() -> Result<(), MataFfiError> {
    let dir = TempDir::new("review");
    let (col, clock) = open(&dir)?;
    let deck = col.create_deck("Japanese::Vocab".to_string()).await?;
    let basic_id = notetype_id(&col, "Basic").await?;
    let note = col
        .add_note(basic(deck, basic_id, "<b>食べる</b>", "to eat"))
        .await?;
    assert_eq!(note.card_ids.len(), 1);
    let card_id = note.card_ids[0];

    let rendered = col.render_card(card_id).await?;
    assert_eq!(rendered.question_html, "<b>食べる</b>");
    assert!(rendered.answer_html.contains("to eat"));
    assert!(rendered.answer_html.contains("<hr id=answer>"));
    assert!(!rendered.is_cloze);
    assert_eq!(rendered.fields[0].name, "Front");
    assert!(rendered.css.contains(".card"));

    let decks = col.decks().await?;
    let parent = decks
        .iter()
        .find(|d| d.name == "Japanese")
        .ok_or_else(|| MataFfiError::not_found("Japanese"))?;
    assert_eq!(parent.new_count, 1, "parent deck counts include subdecks");

    let parent_id = parent.id;
    let session = col
        .review_session(
            parent_id,
            SchedulerKind::Fsrs5 {
                desired_retention: 0.9,
            },
        )
        .await?;
    assert_eq!(session.queue(10).await?, vec![card_id]);

    let preview = session.preview(card_id).await?;
    assert!(preview.again_days <= preview.hard_days);
    assert!(preview.hard_days <= preview.good_days);
    assert!(preview.good_days <= preview.easy_days);

    let first = session.answer(card_id, Rating::Good, 4_000).await?;
    assert_eq!(first.interval_days, preview.good_days);
    let card = col
        .card(card_id)
        .await?
        .ok_or_else(|| MataFfiError::not_found("card"))?;
    assert_eq!(card.kind, CardKind::Review);
    assert_eq!(card.queue, CardQueue::Review);
    assert_eq!(card.interval_days, first.interval_days);
    assert!(
        session.queue(10).await?.is_empty(),
        "answered card is not due today"
    );

    clock.advance_days(first.interval_days);
    assert_eq!(
        session.queue(10).await?,
        vec![card_id],
        "due again after the interval"
    );
    let second = session.answer(card_id, Rating::Good, 3_000).await?;
    assert!(
        second.interval_days > first.interval_days,
        "FSRS grows intervals on Good"
    );

    let undo = session.undo().await?;
    assert_eq!(undo.removed_revlog_id, second.revlog_id);
    assert_eq!(undo.card.interval_days, first.interval_days);
    let restored = col
        .card(card_id)
        .await?
        .ok_or_else(|| MataFfiError::not_found("card"))?;
    assert_eq!(restored.interval_days, first.interval_days);
    assert_eq!(restored.reps, 1);
    Ok(())
}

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
    // mata-core currently creates one card per template, not one per cloze number, so only
    // c1 exists today; this checks the FFI side (ordinal mapping, masking) for every card.
    assert!(!note.card_ids.is_empty());
    for id in &note.card_ids {
        let card = col
            .card(*id)
            .await?
            .ok_or_else(|| MataFfiError::not_found("card"))?;
        let rendered = col.render_card(*id).await?;
        assert!(rendered.is_cloze);
        assert_eq!(rendered.cloze_ordinal, u32::try_from(card.ordinal + 1).ok());
        assert!(
            rendered.question_html.contains("[...]"),
            "{}",
            rendered.question_html
        );
        assert!(rendered.answer_html.contains("東京"));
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
        col.review_session(
            1,
            SchedulerKind::Fsrs5 {
                desired_retention: 1.5
            }
        )
        .await,
        Err(MataFfiError::InvalidInput { .. })
    ));
    assert!(matches!(
        col.review_session(
            999,
            SchedulerKind::Fsrs5 {
                desired_retention: 0.9
            }
        )
        .await,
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
    assert!(server.is_running());
    let addr = server.bound_address();

    let addr_clone = addr.clone();
    let version = tokio::task::spawn_blocking(move || {
        post(&addr_clone, r#"{"action":"version","version":6}"#)
    })
    .await
    .map_err(|e| MataFfiError::unavailable(e.to_string()))??;
    assert_eq!(version["result"], 6);
    assert!(version["error"].is_null());

    let addr_clone = addr.clone();
    let added = tokio::task::spawn_blocking(move || {
        post(
            &addr_clone,
            r#"{"action":"addNote","version":6,"params":{"note":{"deckName":"Default","modelName":"Basic","fields":{"Front":"犬","Back":"dog"}}}}"#,
        )
    })
    .await
    .map_err(|e| MataFfiError::unavailable(e.to_string()))??;
    assert!(added["error"].is_null(), "{added}");
    assert_eq!(
        col.find_notes("犬".to_string()).await?.len(),
        1,
        "AnkiConnect writes are visible to the app"
    );

    let addr_clone = addr.clone();
    tokio::task::spawn_blocking(move || {
        post(
            &addr_clone,
            r#"{"action":"guiBrowse","version":6,"params":{"query":"犬"}}"#,
        )
    })
    .await
    .map_err(|e| MataFfiError::unavailable(e.to_string()))??;
    let calls = gui.0.lock().map(|c| c.clone()).unwrap_or_default();
    assert_eq!(calls, vec!["browse:犬".to_string()]);

    server.stop().await?;
    assert!(!server.is_running());
    server.stop().await?;
    assert!(
        TcpStream::connect(&addr).is_err(),
        "port released after stop"
    );
    Ok(())
}

#[tokio::test]
async fn sync_is_reported_unsupported() -> Result<(), MataFfiError> {
    struct Ignore;
    impl crate::sync::SyncProgressListener for Ignore {
        fn on_progress(&self, _progress: crate::sync::SyncProgress) {}
    }
    let dir = TempDir::new("sync");
    let (col, _) = open(&dir)?;
    let settings = crate::sync::SyncSettings {
        endpoint: "https://sync.example".to_string(),
        username: "u".to_string(),
        password: "p".to_string(),
    };
    assert!(matches!(
        col.sync(settings, Arc::new(Ignore)).await,
        Err(MataFfiError::Unsupported { .. })
    ));
    Ok(())
}
