//! Deterministic entry points and read-only views for `mata-sim`'s study-session scenarios,
//! behind the `simulation` feature (app builds never compile it).
//!
//! The scenarios drive the same exported API the apps call; this module only fixes what the
//! apps take from the device (entropy, the Metal backend) and lets a checker read the raw
//! state the queue was built from, without building a queue itself.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use mata_core::{Clock, MataError, ReplayCheckpoint};

use crate::collection::MataCollection;
use crate::error::{FfiResult, MataFfiError};
use crate::replay::{self, CollectionSummary, LoggedAnswer};
use crate::scheduling::{self, BackendChoice, QueuedCard, StudyScope};
use crate::types::CardInfo;

/// The collection's raw study state at the worker's current time.
#[derive(Debug, Clone, PartialEq)]
pub struct StudyView {
    pub now_ms: i64,
    /// Anki's study day (`SchedTiming::days_elapsed`), what interday learning `due` counts.
    pub today: i64,
    pub learn_ahead_secs: i64,
    /// Every card, by id.
    pub cards: Vec<CardInfo>,
    /// Every deck as (id, name).
    pub decks: Vec<(i64, String)>,
    pub paused: BTreeSet<i64>,
}

impl MataCollection {
    /// Opens (or creates) a collection whose ids come from `seed` and whose model runs on
    /// the CPU reference, so a run replays bit-identically on any host.
    pub fn open_simulated(
        directory: PathBuf,
        clock: Box<dyn Clock + Send>,
        seed: u64,
    ) -> FfiResult<Arc<Self>> {
        Ok(Arc::new(Self::open_configured(
            directory,
            clock,
            Some(seed),
            BackendChoice::Cpu,
        )?))
    }

    pub async fn study_view(&self) -> FfiResult<StudyView> {
        self.worker
            .call(|state| {
                let now_ms = state.clock.now_epoch_ms();
                let timing = scheduling::timing(state, now_ms)?;
                let ids: Vec<i64> = {
                    let mut stmt = state
                        .col
                        .anki_connection()
                        .prepare("SELECT id FROM cards ORDER BY id")
                        .map_err(MataError::from)?;
                    stmt.query_map([], |row| row.get(0))
                        .map_err(MataError::from)?
                        .collect::<Result<_, _>>()
                        .map_err(MataError::from)?
                };
                let mut cards = Vec::with_capacity(ids.len());
                for id in ids {
                    let record = state
                        .col
                        .get_card(id)?
                        .ok_or_else(|| MataFfiError::not_found(format!("card {id}")))?;
                    cards.push(CardInfo::try_from(record)?);
                }
                Ok(StudyView {
                    now_ms,
                    today: timing.days_elapsed,
                    learn_ahead_secs: scheduling::learn_ahead_secs(&state.col)?,
                    cards,
                    decks: state
                        .col
                        .list_decks()?
                        .into_iter()
                        .map(|d| (d.id, d.name))
                        .collect(),
                    paused: state.col.sidecar().paused_decks()?.into_iter().collect(),
                })
            })
            .await
    }

    /// The queue a session over `scope` builds now: the cards it may show, in order, and
    /// the learning cards repeat spacing holds back.
    pub async fn study_queue(
        &self,
        scope: StudyScope,
    ) -> FfiResult<(Vec<QueuedCard>, Vec<QueuedCard>)> {
        self.worker
            .call(move |state| {
                let now = state.clock.now_epoch_ms();
                let queue = scheduling::build_queue(state, scope, now)?;
                Ok((queue.cards, queue.held))
            })
            .await
    }

    /// Has the device record replay checkpoints, as it does once a Mata server took its
    /// study days.
    pub async fn record_replay_checkpoints(&self, endpoint: String) -> FfiResult<()> {
        self.worker
            .call(move |state| {
                state
                    .col
                    .sidecar()
                    .set_study_days_server(&mata_core::StudyDaysServer {
                        endpoint,
                        support: mata_core::ServerSupport::Supported,
                        last_error: None,
                    })?;
                Ok(())
            })
            .await
    }

    /// What a sync hands the server's replay: the answers after `after`, the checkpoints
    /// waiting to be sent, and where the collection stands.
    pub async fn replay_inputs(
        &self,
        after: i64,
    ) -> FfiResult<(Vec<LoggedAnswer>, Vec<ReplayCheckpoint>, CollectionSummary)> {
        self.worker
            .call(move |state| {
                Ok((
                    replay::answers_after(&state.col, after)?,
                    state.col.sidecar().replay_checkpoints()?,
                    replay::summary(&state.col)?,
                ))
            })
            .await
    }

    /// What a sync does once the server stored the checkpoints.
    pub async fn forget_replay_checkpoints(&self, revlog_ids: Vec<i64>) -> FfiResult<()> {
        self.worker
            .call(move |state| {
                state.col.sidecar().delete_replay_checkpoints(&revlog_ids)?;
                Ok(())
            })
            .await
    }

    /// The collection as the two files a [`ReplayCopy`](replay::ReplayCopy) seeds from.
    pub async fn snapshot_files(&self, anki: PathBuf, layer: PathBuf) -> FfiResult<()> {
        self.worker
            .call(move |state| {
                mata_core::export_sqlite_file(&state.col, &anki)?;
                mata_core::export_layer_file(&state.col, &layer)?;
                Ok(())
            })
            .await
    }
}
