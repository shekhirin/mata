use std::collections::BTreeMap;

use mata_core::collection::TemplateSpec;
use mata_core::package::fixtures::{
    build_corrupt_media_sha1_apkg, build_path_traversal_apkg, build_zstd_bomb_apkg,
};
use mata_core::{
    ChunkCursor, Clock, Collection, DeterministicClock, DeterministicRng, InMemoryMediaStore,
    MataError, MediaStore, NewNote, PackageFormat, RenderContext, ReviewCommit, ReviewKind,
    RevlogInterval, Rng, RwkvStateRecord, SEARCH_DEPTH_MAX, TEMPLATE_DEPTH_MAX, apply_changes,
    apply_chunk, apply_graves, compute_field_checksum, compute_sanity_counts, export_apkg_bytes,
    export_sqlite_bytes, extract_changes_since_usn, extract_chunk, extract_graves_since_usn,
    import_apkg_bytes, mark_synced, render_template, replace_from_sqlite_bytes, verify_schema_v18,
};

/// A seeded simulation; `name` is the stable handle used by `--scenario` and replay lines.
pub struct Scenario {
    pub name: &'static str,
    pub run: fn(u64) -> Result<(), String>,
}

/// A deliberately injected fault; succeeds only when our invariants catch it.
pub struct Canary {
    pub name: &'static str,
    pub run: fn() -> Result<(), String>,
}

pub const SCENARIOS: &[Scenario] = &[
    Scenario {
        name: "collection_determinism",
        run: run_collection_determinism,
    },
    Scenario {
        name: "templates",
        run: run_template_scenarios,
    },
    Scenario {
        name: "sidecar_isolation",
        run: run_sidecar_isolation,
    },
    Scenario {
        name: "apkg_roundtrip",
        run: run_apkg_roundtrip_scenario,
    },
    Scenario {
        name: "review_undo_rwkv",
        run: run_review_undo_rwkv_scenario,
    },
    Scenario {
        name: "search_parity",
        run: run_search_parity_scenario,
    },
    Scenario {
        name: "sync_delta_sanity",
        run: run_sync_delta_sanity_scenario,
    },
    Scenario {
        name: "multi_device_sync",
        run: crate::sync_dst::run_multi_device_sync,
    },
    Scenario {
        name: "vocab_models",
        run: crate::vocab_dst::run_vocab_models,
    },
    Scenario {
        name: "study_days",
        run: crate::study_days_dst::run_study_days,
    },
    Scenario {
        name: "study_days_sync",
        run: crate::study_days_dst::run_study_days_sync,
    },
    Scenario {
        name: "layer_sync",
        run: crate::layer_dst::run_layer_sync,
    },
    Scenario {
        name: "media_index_sync",
        run: crate::media_dst::run_media_index_sync,
    },
    Scenario {
        name: "layer_sync_http",
        run: crate::layer_dst::run_layer_sync_http,
    },
    Scenario {
        name: "layer_hostile_http",
        run: crate::layer_dst::run_layer_hostile_http,
    },
    Scenario {
        name: "ankiweb_backup",
        run: crate::backup_dst::run_ankiweb_backup,
    },
    Scenario {
        name: "backup_approval",
        run: crate::backup_approval_dst::run_backup_approval,
    },
    Scenario {
        name: "repeat_spacing",
        run: crate::spacing_dst::run_repeat_spacing,
    },
    Scenario {
        name: "learning_count",
        run: crate::spacing_dst::run_learning_count,
    },
    Scenario {
        name: "idle_release",
        run: crate::spacing_dst::run_idle_release,
    },
    Scenario {
        name: "daily_limits",
        run: crate::limits_dst::run_daily_limits,
    },
    Scenario {
        name: "instant_clock_skew",
        run: crate::instant_skew_dst::run_instant_clock_skew,
    },
    Scenario {
        name: "instant_negative_answer_time",
        run: crate::negative_time_dst::run_instant_negative_answer_time,
    },
    Scenario {
        name: "scheduler_replay_report",
        run: crate::replay_report_dst::run_scheduler_replay_report,
    },
    Scenario {
        name: "study_session",
        run: crate::study_session_dst::run_study_session,
    },
    Scenario {
        name: "leech_reviews",
        run: crate::leech_dst::run_leech_reviews,
    },
    Scenario {
        name: "browser_and_card_ops",
        run: crate::browser_ops_dst::run_browser_and_card_ops,
    },
    Scenario {
        name: "rwkv_undo_rewind",
        run: crate::undo_rewind_dst::run_rwkv_undo_rewind,
    },
    Scenario {
        name: "collection_maintenance",
        run: crate::maintenance_dst::run_collection_maintenance,
    },
    Scenario {
        name: "replay_check",
        run: crate::replay_check_dst::run_replay_check,
    },
];

pub const CANARIES: &[Canary] = &[
    Canary {
        name: "schema_pollution",
        run: canary_schema_pollution,
    },
    Canary {
        name: "duplicate_note_rejected",
        run: canary_duplicate_note_rejected,
    },
    Canary {
        name: "template_depth_bound",
        run: canary_template_depth_bound,
    },
    Canary {
        name: "apkg_path_traversal_rejected",
        run: canary_apkg_path_traversal_rejected,
    },
    Canary {
        name: "undo_empty_rejected",
        run: canary_undo_empty_rejected,
    },
    Canary {
        name: "search_depth_bound",
        run: canary_search_depth_bound,
    },
    Canary {
        name: "sync_sanity_mismatch_detected",
        run: canary_sync_sanity_mismatch_detected,
    },
    Canary {
        name: "sync_swallowed_chunk_detected",
        run: canary_sync_swallowed_chunk_detected,
    },
    Canary {
        name: "sync_usn_regression_detected",
        run: canary_sync_usn_regression_detected,
    },
    Canary {
        name: "sync_stale_finish_rejected",
        run: canary_sync_stale_finish_rejected,
    },
    Canary {
        name: "sync_stale_start_after_abort_rejected",
        run: canary_sync_stale_start_after_abort_rejected,
    },
    Canary {
        name: "rwkv_stale_engine_detected",
        run: canary_rwkv_stale_engine_detected,
    },
    Canary {
        name: "apkg_zstd_bomb",
        run: canary_apkg_zstd_bomb,
    },
    Canary {
        name: "apkg_corrupt_media_sha1",
        run: canary_apkg_corrupt_media_sha1,
    },
    Canary {
        name: "html_notetype_rejects_unknown_notetypes",
        run: canary_html_notetype_rejects_unknown_notetypes,
    },
    Canary {
        name: "paused_deck_rejects_unknown_decks",
        run: canary_paused_deck_rejects_unknown_decks,
    },
    Canary {
        name: "vocab_forged_model_detected",
        run: crate::vocab_dst::canary_vocab_forged_model_detected,
    },
    Canary {
        name: "study_days_first_write_wins_detected",
        run: crate::study_days_dst::canary_study_days_first_write_wins_detected,
    },
    Canary {
        name: "study_days_swallowed_update_detected",
        run: crate::study_days_dst::canary_study_days_swallowed_update_detected,
    },
    Canary {
        name: "layer_swallowed_rows_detected",
        run: crate::layer_dst::canary_layer_swallowed_rows_detected,
    },
    Canary {
        name: "media_missing_tombstoned_detected",
        run: crate::media_dst::canary_media_missing_tombstoned_detected,
    },
    Canary {
        name: "media_same_name_edit_lost_detected",
        run: crate::media_dst::canary_media_same_name_edit_lost_detected,
    },
    Canary {
        name: "media_deletion_left_on_disk_detected",
        run: crate::media_dst::canary_media_deletion_left_on_disk_detected,
    },
    Canary {
        name: "media_server_edit_unstamped_detected",
        run: crate::media_dst::canary_media_server_edit_unstamped_detected,
    },
    Canary {
        name: "layer_http_swallowed_rows_detected",
        run: crate::layer_dst::canary_layer_http_swallowed_rows_detected,
    },
    Canary {
        name: "layer_hostile_unmutated_detected",
        run: crate::layer_dst::canary_layer_hostile_unmutated_detected,
    },
    Canary {
        name: "layer_unrepaired_chunks_detected",
        run: crate::layer_dst::canary_layer_unrepaired_chunks_detected,
    },
    Canary {
        name: "layer_step_counts_orphan_detected",
        run: crate::layer_dst::canary_layer_step_counts_orphan_detected,
    },
    Canary {
        name: "layer_step_deck_counts_orphan_detected",
        run: crate::layer_dst::canary_layer_step_deck_counts_orphan_detected,
    },
    Canary {
        name: "backup_unguarded_detected",
        run: crate::backup_dst::canary_backup_unguarded_detected,
    },
    Canary {
        name: "browser_ops_forget_unsuspend_detected",
        run: crate::browser_ops_dst::canary_browser_ops_forget_unsuspend_detected,
    },
    Canary {
        name: "maintenance_sibling_search_detected",
        run: crate::maintenance_dst::canary_maintenance_sibling_search_detected,
    },
    Canary {
        name: "maintenance_tag_rename_detected",
        run: crate::maintenance_dst::canary_maintenance_tag_rename_detected,
    },
    Canary {
        name: "maintenance_template_removal_detected",
        run: crate::maintenance_dst::canary_maintenance_template_removal_detected,
    },
    Canary {
        name: "maintenance_change_notetype_detected",
        run: crate::maintenance_dst::canary_maintenance_change_notetype_detected,
    },
    Canary {
        name: "maintenance_empty_cards_keep_notes_detected",
        run: crate::maintenance_dst::canary_maintenance_empty_cards_keep_notes_detected,
    },
    Canary {
        name: "backup_two_way_media_detected",
        run: crate::backup_dst::canary_backup_two_way_media_detected,
    },
    Canary {
        name: "backup_unverified_upload_detected",
        run: crate::backup_dst::canary_backup_unverified_upload_detected,
    },
    Canary {
        name: "backup_stale_approval_detected",
        run: crate::backup_approval_dst::canary_backup_stale_approval_detected,
    },
    Canary {
        name: "backup_outgrown_block_detected",
        run: crate::backup_approval_dst::canary_backup_outgrown_block_detected,
    },
    Canary {
        name: "backup_second_decision_detected",
        run: crate::backup_approval_dst::canary_backup_second_decision_detected,
    },
    Canary {
        name: "repeat_spacing_off_by_one_detected",
        run: crate::spacing_dst::canary_repeat_spacing_off_by_one_detected,
    },
    Canary {
        name: "learning_count_skips_held_detected",
        run: crate::spacing_dst::canary_learning_count_skips_held_detected,
    },
    Canary {
        name: "idle_release_relaxed_only_detected",
        run: crate::spacing_dst::canary_idle_release_relaxed_only_detected,
    },
    Canary {
        name: "daily_limits_new_studied_ignored_detected",
        run: crate::limits_dst::canary_daily_limits_new_studied_ignored_detected,
    },
    Canary {
        name: "instant_clock_skew_refused_detected",
        run: crate::instant_skew_dst::canary_instant_clock_skew_refused_detected,
    },
    Canary {
        name: "instant_negative_answer_time_detected",
        run: crate::negative_time_dst::canary_instant_negative_answer_time_detected,
    },
    Canary {
        name: "rwkv_undo_without_rewind_detected",
        run: crate::undo_rewind_dst::canary_rwkv_undo_without_rewind_detected,
    },
    Canary {
        name: "rwkv_answer_unfollowed_detected",
        run: crate::undo_rewind_dst::canary_rwkv_answer_unfollowed_detected,
    },
    Canary {
        name: "scheduler_replay_unreported_detected",
        run: crate::replay_report_dst::canary_scheduler_replay_unreported_detected,
    },
    Canary {
        name: "study_session_counts_skip_held_detected",
        run: crate::study_session_dst::canary_study_session_counts_skip_held_detected,
    },
    Canary {
        name: "study_session_finishes_early_detected",
        run: crate::study_session_dst::canary_study_session_finishes_early_detected,
    },
    Canary {
        name: "study_session_undo_lost_detected",
        run: crate::study_session_dst::canary_study_session_undo_lost_detected,
    },
    Canary {
        name: "study_session_nondeterminism_detected",
        run: crate::study_session_dst::canary_study_session_nondeterminism_detected,
    },
    Canary {
        name: "replay_corrupt_count_detected",
        run: crate::replay_check_dst::canary_replay_corrupt_count_detected,
    },
    Canary {
        name: "replay_ignores_paused_detected",
        run: crate::replay_check_dst::canary_replay_ignores_paused_detected,
    },
    Canary {
        name: "replay_ignores_offset_detected",
        run: crate::replay_check_dst::canary_replay_ignores_offset_detected,
    },
    Canary {
        name: "leech_suspend_dropped_detected",
        run: crate::leech_dst::canary_leech_suspend_dropped_detected,
    },
];

const BASE_MS: i64 = 1_700_000_000_000;
const MS_PER_DAY: u64 = 86_400_000;

/// Seeds spread start times `step_ms` apart across one day, so runs land at different
/// points relative to Anki's day rollover. Wrapping within the day keeps any `u64` seed
/// (fuzzing draws them at random) from overflowing the timestamp, and seeds below
/// `MS_PER_DAY / step_ms` keep the start times they always had.
fn start_ms(seed: u64, step_ms: u64) -> i64 {
    // The offset is below `MS_PER_DAY`, so the cast cannot wrap.
    BASE_MS + ((seed % (MS_PER_DAY / step_ms)) * step_ms) as i64
}

/// Verifies that identical seeds produce bit-identical IDs, GUIDs, checksums,
/// and deck/note/card state while passing Anki Schema v18 sanity checks.
fn run_collection_determinism(seed: u64) -> Result<(), String> {
    let run_once = |s: u64| -> Result<(Vec<i64>, Vec<String>), String> {
        let mut clock = DeterministicClock::new(start_ms(s, 1_000));
        let mut rng = DeterministicRng::from_seed(s ^ 0xA5A5_5A5A_1234_5678);

        let mut col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
        let deck_kaishi = col
            .create_deck("Japanese::Kaishi 1.5k", &clock)
            .map_err(|e| e.to_string())?;
        let deck_lapis = col
            .create_deck("Japanese::Mining::Lapis", &clock)
            .map_err(|e| e.to_string())?;

        let lapis_fields = vec![
            "Expression".to_string(),
            "ExpressionFurigana".to_string(),
            "ExpressionReading".to_string(),
            "MainDefinition".to_string(),
            "Sentence".to_string(),
        ];
        let lapis_templates = vec![TemplateSpec {
            name: "Recognition".to_string(),
            qfmt: "{{Expression}}".to_string(),
            afmt: "{{FrontSide}}<hr>{{furigana:ExpressionFurigana}}<br>{{MainDefinition}}"
                .to_string(),
        }];
        let notetype = col
            .create_notetype("Lapis", &lapis_fields, &lapis_templates, &clock)
            .map_err(|e| e.to_string())?;

        let note_count = 5 + (rng.next_range_u64(12) as usize);
        let mut ids = Vec::with_capacity(note_count);
        let mut guids = Vec::with_capacity(note_count);

        for i in 0..note_count {
            clock.advance_ms(1 + (rng.next_range_u64(500) as i64));
            let deck_id = if i.is_multiple_of(2) {
                deck_kaishi.id
            } else {
                deck_lapis.id
            };
            let word = format!("単語_{s}_{i}");
            let fields = vec![
                word.clone(),
                format!("{word}[たんご]"),
                "たんご".to_string(),
                format!("definition {i}"),
                format!("これは{word}の例文です。"),
            ];
            let tags = vec!["yomitan".to_string(), "lapis".to_string()];

            let (note, cards) = col
                .add_note(
                    &NewNote {
                        deck_id,
                        notetype_id: notetype.id,
                        fields: &fields,
                        tags: &tags,
                        allow_duplicate: false,
                    },
                    &clock,
                    &mut rng,
                )
                .map_err(|e| e.to_string())?;

            if cards.len() != 1 {
                return Err(format!("expected 1 card, got {}", cards.len()));
            }
            let fetched_note = col
                .get_note(note.id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "note missing on read-back".to_string())?;
            if fetched_note != note {
                return Err("note read-back mismatch".to_string());
            }
            let fetched_card = col
                .get_card(cards[0].id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "card missing on read-back".to_string())?;
            if fetched_card != cards[0] {
                return Err("card read-back mismatch".to_string());
            }

            ids.push(note.id);
            guids.push(note.guid);
        }

        col.sanity_check().map_err(|e| e.to_string())?;
        Ok((ids, guids))
    };

    let first = run_once(seed)?;
    let second = run_once(seed)?;
    if first != second {
        return Err(format!("seed {seed} was not deterministic across replays"));
    }
    Ok(())
}

fn run_template_scenarios(seed: u64) -> Result<(), String> {
    let mut fields = BTreeMap::new();
    fields.insert("Expression".to_string(), "食べる".to_string());
    fields.insert("ExpressionFurigana".to_string(), "食[た]べる".to_string());
    fields.insert(
        "ClozeText".to_string(),
        "I {{c1::eat::verb}} {{c2::ramen}}.".to_string(),
    );
    // Every note carries all of its notetype's fields; an unfilled one is empty.
    let hint = if seed.is_multiple_of(2) {
        "ichidan"
    } else {
        ""
    };
    fields.insert("Hint".to_string(), hint.to_string());

    let front_ctx = RenderContext {
        fields: &fields,
        front_side: None,
        cloze_ordinal: Some(1),
        reveal_cloze: false,
    };

    let front = render_template(
        "{{Expression}}{{#Hint}} ({{Hint}}){{/Hint}}{{^Hint}} [no-hint]{{/Hint}}",
        &front_ctx,
    )
    .map_err(|e| e.to_string())?;

    let expected_front = if seed.is_multiple_of(2) {
        "食べる (ichidan)"
    } else {
        "食べる [no-hint]"
    };
    if front != expected_front {
        return Err(format!(
            "seed {seed}: front mismatch: {front:?} != {expected_front:?}"
        ));
    }

    let back_ctx = RenderContext {
        fields: &fields,
        front_side: Some(&front),
        cloze_ordinal: Some(1),
        reveal_cloze: true,
    };
    let back = render_template(
        "{{FrontSide}}|{{furigana:ExpressionFurigana}}|{{kana:ExpressionFurigana}}|{{kanji:ExpressionFurigana}}|{{cloze:ClozeText}}",
        &back_ctx,
    )
    .map_err(|e| e.to_string())?;

    if !back.contains("<ruby><rb>食</rb><rt>た</rt></ruby>べる|たべる|食べる|I <span class=\"cloze\" data-ordinal=\"1\">eat</span> <span class=\"cloze-inactive\" data-ordinal=\"2\">ramen</span>.") {
        return Err(format!("seed {seed}: unexpected back render: {back}"));
    }

    Ok(())
}

fn run_sidecar_isolation(seed: u64) -> Result<(), String> {
    let clock = DeterministicClock::new(1_700_000_000_000);
    let col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;

    let record = RwkvStateRecord {
        scope_kind: 1,
        scope_id: seed as i64,
        model_hash: "sha256:rwkv-instant-small-int8".to_string(),
        last_revlog_id: 1_700_000_000_123,
        state_blob: vec![0x42; 64],
    };
    col.sidecar()
        .put_rwkv_state(&record)
        .map_err(|e| e.to_string())?;

    let loaded = col
        .sidecar()
        .get_rwkv_state(1, seed as i64)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "sidecar state missing".to_string())?;
    if loaded != record {
        return Err("sidecar RWKV state round-trip mismatch".to_string());
    }

    // Anki Schema v18 must remain completely untouched by sidecar writes.
    verify_schema_v18(col.anki_connection()).map_err(|e| e.to_string())?;
    run_html_notetype_isolation(seed)?;
    run_paused_deck_isolation(seed)
}

/// Which decks are paused in the collection-wide study lives only in the sidecar: the
/// marks round-trip, survive a full-sync download replacing the Anki DB, and never change
/// Anki's bytes (official clients keep studying those decks).
fn run_paused_deck_isolation(seed: u64) -> Result<(), String> {
    let clock = DeterministicClock::new(1_700_000_000_000);
    let mut rng = DeterministicRng::from_seed(seed ^ 0x7E3A_11C0_5EED_0002);
    let mut col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
    let mut decks = Vec::new();
    for name in ["Japanese", "Japanese::Kaishi", "Spanish"] {
        decks.push(col.create_deck(name, &clock).map_err(|e| e.to_string())?.id);
    }
    let anki_before = export_sqlite_bytes(&col).map_err(|e| e.to_string())?;

    let mut expected = std::collections::BTreeSet::new();
    for _ in 0..8 {
        let id = decks[rng.next_range_u64(decks.len() as u64) as usize];
        let paused = rng.next_range_u64(2) == 0;
        col.set_deck_paused(id, paused).map_err(|e| e.to_string())?;
        if paused {
            expected.insert(id);
        } else {
            expected.remove(&id);
        }
    }
    let stored = |col: &Collection| -> Result<Vec<i64>, String> {
        col.sidecar().paused_decks().map_err(|e| e.to_string())
    };
    let expected: Vec<i64> = expected.into_iter().collect();
    if stored(&col)? != expected {
        return Err(format!("seed {seed}: paused deck marks did not round-trip"));
    }
    if export_sqlite_bytes(&col).map_err(|e| e.to_string())? != anki_before {
        return Err(format!(
            "seed {seed}: paused deck marks changed the Anki DB"
        ));
    }
    replace_from_sqlite_bytes(&mut col, &anki_before).map_err(|e| e.to_string())?;
    if stored(&col)? != expected {
        return Err(format!("seed {seed}: full sync dropped paused deck marks"));
    }
    verify_schema_v18(col.anki_connection()).map_err(|e| e.to_string())?;
    Ok(())
}

/// Pausing a deck that does not exist must be refused rather than stored.
fn canary_paused_deck_rejects_unknown_decks() -> Result<(), String> {
    let clock = DeterministicClock::new(1_700_000_000_000);
    let mut col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
    let deck = col
        .create_deck("Japanese", &clock)
        .map_err(|e| e.to_string())?;
    match col.set_deck_paused(-deck.id, true) {
        Err(MataError::NotFound(_)) => {}
        other => {
            return Err(format!(
                "canary_paused_deck_rejects_unknown_decks: unknown deck gave {other:?}"
            ));
        }
    }
    let stored = col.sidecar().paused_decks().map_err(|e| e.to_string())?;
    if !stored.is_empty() {
        return Err(format!(
            "canary_paused_deck_rejects_unknown_decks: stored {stored:?}"
        ));
    }
    Ok(())
}

/// Which notetypes show their own HTML lives only in the sidecar: the marks round-trip,
/// survive a full-sync download replacing the Anki DB, and never change Anki's bytes.
fn run_html_notetype_isolation(seed: u64) -> Result<(), String> {
    let clock = DeterministicClock::new(1_700_000_000_000);
    let mut rng = DeterministicRng::from_seed(seed ^ 0x7E3A_11C0_5EED_0001);
    let mut col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
    let fields = vec!["Front".to_string(), "Back".to_string()];
    let templates = vec![TemplateSpec {
        name: "Card 1".to_string(),
        qfmt: "{{Front}}".to_string(),
        afmt: "{{FrontSide}}<hr id=answer>{{Back}}".to_string(),
    }];
    let mut notetypes = Vec::new();
    for name in ["Kaishi 1.5k", "Lapis", "Vocab"] {
        let nt = col
            .create_notetype(name, &fields, &templates, &clock)
            .map_err(|e| e.to_string())?;
        notetypes.push(nt.id);
    }
    let anki_before = export_sqlite_bytes(&col).map_err(|e| e.to_string())?;

    let mut expected = std::collections::BTreeSet::new();
    for _ in 0..8 {
        let id = notetypes[rng.next_range_u64(notetypes.len() as u64) as usize];
        let html = rng.next_range_u64(2) == 0;
        col.set_notetype_html(id, html).map_err(|e| e.to_string())?;
        if html {
            expected.insert(id);
        } else {
            expected.remove(&id);
        }
    }
    let stored = |col: &Collection| -> Result<Vec<i64>, String> {
        col.sidecar().html_notetypes().map_err(|e| e.to_string())
    };
    let expected: Vec<i64> = expected.into_iter().collect();
    if stored(&col)? != expected {
        return Err(format!(
            "seed {seed}: HTML notetype marks did not round-trip"
        ));
    }
    if export_sqlite_bytes(&col).map_err(|e| e.to_string())? != anki_before {
        return Err(format!(
            "seed {seed}: HTML notetype marks changed the Anki DB"
        ));
    }
    replace_from_sqlite_bytes(&mut col, &anki_before).map_err(|e| e.to_string())?;
    if stored(&col)? != expected {
        return Err(format!(
            "seed {seed}: full sync dropped HTML notetype marks"
        ));
    }
    verify_schema_v18(col.anki_connection()).map_err(|e| e.to_string())?;
    Ok(())
}

/// Marking a notetype that does not exist must be refused rather than stored.
fn canary_html_notetype_rejects_unknown_notetypes() -> Result<(), String> {
    let clock = DeterministicClock::new(1_700_000_000_000);
    let mut col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
    let notetype = col
        .create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )
        .map_err(|e| e.to_string())?;
    match col.set_notetype_html(-notetype.id, true) {
        Err(MataError::NotFound(_)) => {}
        other => {
            return Err(format!(
                "canary_html_notetype_rejects_unknown_notetypes: unknown notetype gave {other:?}"
            ));
        }
    }
    let stored = col.sidecar().html_notetypes().map_err(|e| e.to_string())?;
    if !stored.is_empty() {
        return Err(format!(
            "canary_html_notetype_rejects_unknown_notetypes: stored {stored:?}"
        ));
    }
    Ok(())
}

fn canary_schema_pollution() -> Result<(), String> {
    let clock = DeterministicClock::new(1_700_000_000_000);
    let col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
    col.anki_connection()
        .execute_batch("CREATE TABLE mata_illegal_table (id INTEGER PRIMARY KEY) STRICT;")
        .map_err(|e| e.to_string())?;

    match verify_schema_v18(col.anki_connection()) {
        Err(MataError::SchemaViolation(_)) => Ok(()),
        other => Err(format!(
            "canary_schema_pollution failed: expected SchemaViolation, got {other:?}"
        )),
    }
}

fn canary_duplicate_note_rejected() -> Result<(), String> {
    let clock = DeterministicClock::new(1_700_000_000_000);
    let mut rng = DeterministicRng::from_seed(99);
    let mut col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
    let deck = col
        .create_deck("Default", &clock)
        .map_err(|e| e.to_string())?;
    let nt = col
        .create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )
        .map_err(|e| e.to_string())?;

    let fields = vec!["食べる".to_string(), "to eat".to_string()];
    let new_note = NewNote {
        deck_id: deck.id,
        notetype_id: nt.id,
        fields: &fields,
        tags: &[],
        allow_duplicate: false,
    };
    col.add_note(&new_note, &clock, &mut rng)
        .map_err(|e| e.to_string())?;

    match col.add_note(&new_note, &clock, &mut rng) {
        Err(MataError::DuplicateNote { .. }) => Ok(()),
        other => Err(format!(
            "canary_duplicate_note_rejected failed: expected DuplicateNote, got {other:?}"
        )),
    }
}

fn canary_template_depth_bound() -> Result<(), String> {
    let mut fields = BTreeMap::new();
    fields.insert("A".to_string(), "1".to_string());
    let mut tpl = String::new();
    for _ in 0..=TEMPLATE_DEPTH_MAX {
        tpl.push_str("{{#A}}");
    }
    tpl.push('x');
    for _ in 0..=TEMPLATE_DEPTH_MAX {
        tpl.push_str("{{/A}}");
    }
    let ctx = RenderContext {
        fields: &fields,
        front_side: None,
        cloze_ordinal: None,
        reveal_cloze: false,
    };

    match render_template(&tpl, &ctx) {
        Err(MataError::BoundExceeded {
            name: "template_depth",
            ..
        }) => Ok(()),
        other => Err(format!(
            "canary_template_depth_bound failed: expected BoundExceeded(template_depth), got {other:?}"
        )),
    }
}

fn run_apkg_roundtrip_scenario(seed: u64) -> Result<(), String> {
    let mut clock = DeterministicClock::new(start_ms(seed, 1_000));
    let mut rng = DeterministicRng::from_seed(seed ^ 0x1111_2222_3333_4444);

    let mut src = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
    let deck = src
        .create_deck("Japanese::Roundtrip", &clock)
        .map_err(|e| e.to_string())?;
    let nt = src
        .create_notetype(
            "Kaishi",
            &[
                "Expression".to_string(),
                "Reading".to_string(),
                "Cloze".to_string(),
            ],
            &[TemplateSpec {
                name: "Recognition".to_string(),
                qfmt: "{{Expression}}".to_string(),
                afmt: "{{furigana:Reading}}<br>{{cloze:Cloze}}".to_string(),
            }],
            &clock,
        )
        .map_err(|e| e.to_string())?;

    let count = 2 + (rng.next_range_u64(4) as usize);
    let mut expected_csums = Vec::with_capacity(count);
    for i in 0..count {
        clock.advance_ms(250);
        let front = format!("<b>語彙_{seed}_{i}</b>");
        expected_csums.push(compute_field_checksum(&front));
        src.add_note(
            &NewNote {
                deck_id: deck.id,
                notetype_id: nt.id,
                fields: &[
                    front,
                    format!("語彙[ごい]_{seed}_{i}"),
                    format!("{{{{c1::answer_{i}::hint}}}}"),
                ],
                tags: &["kaishi".to_string()],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )
        .map_err(|e| e.to_string())?;
    }

    let mut src_media = InMemoryMediaStore::new();
    let audio_bytes = format!("audio-payload-{seed}").into_bytes();
    src_media
        .put_media("voice.mp3", &audio_bytes)
        .map_err(|e| e.to_string())?;

    for format in [PackageFormat::LegacyAnki21, PackageFormat::Anki21b] {
        let pkg_a = export_apkg_bytes(&src, &src_media, format).map_err(|e| e.to_string())?;
        let pkg_b = export_apkg_bytes(&src, &src_media, format).map_err(|e| e.to_string())?;
        if pkg_a != pkg_b {
            return Err(format!(
                "seed {seed}: {format:?} export was not bit-identical"
            ));
        }

        let mut dst = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
        let mut dst_media = InMemoryMediaStore::new();
        let report = import_apkg_bytes(&pkg_a, &mut dst, &mut dst_media, &clock)
            .map_err(|e| e.to_string())?;
        if report.notes_imported != count
            || report.cards_imported != count
            || report.media_imported != 1
        {
            return Err(format!("seed {seed}: unexpected import counts {report:?}"));
        }
        if dst_media
            .get_media("voice.mp3")
            .map_err(|e| e.to_string())?
            != Some(audio_bytes.clone())
        {
            return Err(format!("seed {seed}: media bytes mismatch on {format:?}"));
        }

        let imported_notes = dst
            .find_notes("deck:Japanese::Roundtrip", &clock)
            .map_err(|e| e.to_string())?;
        if imported_notes.len() != count {
            return Err(format!("seed {seed}: imported note search count mismatch"));
        }
        for (idx, nid) in imported_notes.iter().enumerate() {
            let note = dst
                .get_note(*nid)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "imported note missing".to_string())?;
            if note.checksum != expected_csums[idx] {
                return Err(format!(
                    "seed {seed}: checksum mismatch after {format:?} roundtrip"
                ));
            }
        }
        dst.sanity_check().map_err(|e| e.to_string())?;
    }

    Ok(())
}

fn run_review_undo_rwkv_scenario(seed: u64) -> Result<(), String> {
    let mut clock = DeterministicClock::new(start_ms(seed, 5_000));
    let mut rng = DeterministicRng::from_seed(seed ^ 0x9999_AAAA_BBBB_CCCC);

    let mut col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
    let nt = col
        .create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )
        .map_err(|e| e.to_string())?;
    let (_, cards) = col
        .add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &[format!("card_{seed}"), "back".to_string()],
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )
        .map_err(|e| e.to_string())?;
    let initial_card = cards[0].clone();

    let steps = 2 + (rng.next_range_u64(4) as usize);
    let mut expected_cards = Vec::with_capacity(steps);
    let mut expected_states = Vec::with_capacity(steps);
    let mut expected_rev_ids = Vec::with_capacity(steps);

    for step in 0..steps {
        let current_card = col
            .get_card(initial_card.id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "card missing before review".to_string())?;
        let current_state = col
            .sidecar()
            .get_rwkv_state(1, initial_card.id)
            .map_err(|e| e.to_string())?;
        expected_cards.push(current_card);
        expected_states.push(current_state);

        clock.advance_ms(1_500);
        let next_state = RwkvStateRecord {
            scope_kind: 1,
            scope_id: initial_card.id,
            model_hash: "rwkv-instant".to_string(),
            last_revlog_id: step as i64 + 1,
            state_blob: vec![(step as u8) ^ (seed as u8); 16],
        };
        let rev = col
            .commit_review(
                ReviewCommit {
                    card_id: initial_card.id,
                    now_epoch_ms: clock.now_epoch_ms(),
                    ease: 3,
                    kind: if step == 0 {
                        ReviewKind::Learning
                    } else {
                        ReviewKind::Review
                    },
                    time_ms: 800 + (step as i64) * 100,
                    revlog_ivl: RevlogInterval::Days((step as u32 + 1) * 3),
                    revlog_last_ivl: if step == 0 {
                        RevlogInterval::Seconds(0)
                    } else {
                        RevlogInterval::Days(step as u32 * 3)
                    },
                    next_card_type: 2,
                    next_queue: 2,
                    next_due: 10 + step as i64,
                    next_ivl: (step as i64 + 1) * 3,
                    next_factor: 2500,
                    next_reps: step as i64 + 1,
                    next_lapses: 0,
                    next_left: 0,
                },
                Some(&next_state),
            )
            .map_err(|e| e.to_string())?;
        expected_rev_ids.push(rev.id);
    }

    for step in (0..steps).rev() {
        let undo = col.undo_last_review().map_err(|e| e.to_string())?;
        if undo.removed_revlog_id != expected_rev_ids[step] {
            return Err(format!(
                "seed {seed}: LIFO revlog id mismatch at step {step}"
            ));
        }
        if undo.restored_card != expected_cards[step] {
            return Err(format!(
                "seed {seed}: restored card mismatch at step {step}"
            ));
        }
        if undo.restored_rwkv_state != expected_states[step] {
            return Err(format!(
                "seed {seed}: restored rwkv state mismatch at step {step}"
            ));
        }
        let persisted_state = col
            .sidecar()
            .get_rwkv_state(1, initial_card.id)
            .map_err(|e| e.to_string())?;
        if persisted_state != expected_states[step] {
            return Err(format!(
                "seed {seed}: sidecar state mismatch at step {step}"
            ));
        }
    }

    let revlog_count: i64 = col
        .anki_connection()
        .query_row("SELECT COUNT(*) FROM revlog", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    if revlog_count != 0 {
        return Err(format!("seed {seed}: revlog not empty after full undo"));
    }
    verify_schema_v18(col.anki_connection()).map_err(|e| e.to_string())?;
    Ok(())
}

fn run_search_parity_scenario(seed: u64) -> Result<(), String> {
    let run_once = |s: u64| -> Result<Vec<Vec<i64>>, String> {
        let mut clock = DeterministicClock::new(start_ms(s, 1_000));
        let mut rng = DeterministicRng::from_seed(s ^ 0xCAFE_BABE_1234_5678);
        let mut col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
        let d1 = col
            .create_deck("Core::Sub", &clock)
            .map_err(|e| e.to_string())?;
        let nt = col
            .create_notetype(
                "Basic",
                &["Front".to_string(), "Back".to_string()],
                &[TemplateSpec {
                    name: "Card 1".to_string(),
                    qfmt: "{{Front}}".to_string(),
                    afmt: "{{Back}}".to_string(),
                }],
                &clock,
            )
            .map_err(|e| e.to_string())?;

        clock.advance_ms(100);
        let (_, c1) = col
            .add_note(
                &NewNote {
                    deck_id: d1.id,
                    notetype_id: nt.id,
                    fields: &["résumé".to_string(), "summary".to_string()],
                    tags: &["lang::fr".to_string()],
                    allow_duplicate: false,
                },
                &clock,
                &mut rng,
            )
            .map_err(|e| e.to_string())?;

        clock.advance_ms(100);
        let (_, c2) = col
            .add_note(
                &NewNote {
                    deck_id: 1,
                    notetype_id: nt.id,
                    fields: &["alpha".to_string(), "beta".to_string()],
                    tags: &["core".to_string()],
                    allow_duplicate: false,
                },
                &clock,
                &mut rng,
            )
            .map_err(|e| e.to_string())?;

        clock.advance_ms(100);
        col.commit_review(
            ReviewCommit {
                card_id: c1[0].id,
                now_epoch_ms: clock.now_epoch_ms(),
                ease: 3,
                kind: ReviewKind::Learning,
                time_ms: 500,
                revlog_ivl: RevlogInterval::Days(12),
                revlog_last_ivl: RevlogInterval::Seconds(0),
                next_card_type: 2,
                next_queue: 2,
                next_due: 0,
                next_ivl: 12,
                next_factor: 2500,
                next_reps: 1,
                next_lapses: 0,
                next_left: 0,
            },
            None,
        )
        .map_err(|e| e.to_string())?;
        col.anki_connection()
            .execute("UPDATE cards SET queue = -1 WHERE id = ?1", [c2[0].id])
            .map_err(|e| e.to_string())?;

        let queries = [
            "deck:Core",
            "tag:lang",
            "(deck:Core OR is:suspended) -tag:none",
            "prop:ivl>=10",
            "is:suspended",
            "re:^alp",
            "nc:resume",
            "front:alpha",
        ];
        let mut results = Vec::with_capacity(queries.len());
        for q in queries {
            let mut ids = col.find_cards(q, &clock).map_err(|e| e.to_string())?;
            let mut sorted = ids.clone();
            sorted.sort();
            if ids != sorted {
                return Err(format!("query '{q}' did not return sorted IDs"));
            }
            ids.dedup();
            results.push(ids);
        }
        Ok(results)
    };

    let first = run_once(seed)?;
    let second = run_once(seed)?;
    if first != second {
        return Err(format!(
            "seed {seed}: search results were non-deterministic"
        ));
    }
    Ok(())
}

fn run_sync_delta_sanity_scenario(seed: u64) -> Result<(), String> {
    let mut clock = DeterministicClock::new(start_ms(seed, 2_000));
    let mut rng = DeterministicRng::from_seed(seed ^ 0x5555_6666_7777_8888);

    let mut peer_a = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
    let nt = peer_a
        .create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )
        .map_err(|e| e.to_string())?;
    let (base_note, _) = peer_a
        .add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &[format!("base_{seed}"), "root".to_string()],
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )
        .map_err(|e| e.to_string())?;
    mark_synced(&mut peer_a, 1, clock.now_epoch_ms()).map_err(|e| e.to_string())?;

    let mut peer_b = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
    let snapshot = export_sqlite_bytes(&peer_a).map_err(|e| e.to_string())?;
    replace_from_sqlite_bytes(&mut peer_b, &snapshot).map_err(|e| e.to_string())?;

    // Mutate peer_a (add note + review) and peer_b (add different note + delete base)
    clock.advance_ms(1_000);
    let (_, a_cards) = peer_a
        .add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &[format!("from_a_{seed}"), "a".to_string()],
                tags: &["a".to_string()],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )
        .map_err(|e| e.to_string())?;
    peer_a
        .commit_review(
            ReviewCommit {
                card_id: a_cards[0].id,
                now_epoch_ms: clock.now_epoch_ms(),
                ease: 3,
                kind: ReviewKind::Learning,
                time_ms: 400,
                revlog_ivl: RevlogInterval::Days(1),
                revlog_last_ivl: RevlogInterval::Seconds(0),
                next_card_type: 2,
                next_queue: 2,
                next_due: 5,
                next_ivl: 1,
                next_factor: 2500,
                next_reps: 1,
                next_lapses: 0,
                next_left: 0,
            },
            None,
        )
        .map_err(|e| e.to_string())?;

    clock.advance_ms(1_000);
    peer_b
        .add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &[format!("from_b_{seed}"), "b".to_string()],
                tags: &["b".to_string()],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )
        .map_err(|e| e.to_string())?;
    peer_b
        .delete_notes(&[base_note.id], &clock)
        .map_err(|e| e.to_string())?;

    // Exchange graves, changes, and chunks bidirectionally
    let graves_a = extract_graves_since_usn(&peer_a, 1).map_err(|e| e.to_string())?;
    let graves_b = extract_graves_since_usn(&peer_b, 1).map_err(|e| e.to_string())?;
    let changes_a = extract_changes_since_usn(&peer_a, 1).map_err(|e| e.to_string())?;
    let changes_b = extract_changes_since_usn(&peer_b, 1).map_err(|e| e.to_string())?;

    let mut cur_a = ChunkCursor::default();
    let mut chunks_a = Vec::new();
    loop {
        let ch = extract_chunk(&peer_a, 1, &mut cur_a, 512).map_err(|e| e.to_string())?;
        let done = ch.done;
        chunks_a.push(ch);
        if done {
            break;
        }
    }

    let mut cur_b = ChunkCursor::default();
    let mut chunks_b = Vec::new();
    loop {
        let ch = extract_chunk(&peer_b, 1, &mut cur_b, 512).map_err(|e| e.to_string())?;
        let done = ch.done;
        chunks_b.push(ch);
        if done {
            break;
        }
    }

    apply_graves(&mut peer_a, &graves_b).map_err(|e| e.to_string())?;
    apply_graves(&mut peer_b, &graves_a).map_err(|e| e.to_string())?;
    apply_changes(&mut peer_a, &changes_b).map_err(|e| e.to_string())?;
    apply_changes(&mut peer_b, &changes_a).map_err(|e| e.to_string())?;
    for ch in &chunks_b {
        apply_chunk(&mut peer_a, ch).map_err(|e| e.to_string())?;
    }
    for ch in &chunks_a {
        apply_chunk(&mut peer_b, ch).map_err(|e| e.to_string())?;
    }

    mark_synced(&mut peer_a, 2, clock.now_epoch_ms()).map_err(|e| e.to_string())?;
    mark_synced(&mut peer_b, 2, clock.now_epoch_ms()).map_err(|e| e.to_string())?;

    if peer_a
        .sidecar()
        .undo_checkpoint_count()
        .map_err(|e| e.to_string())?
        != 0
    {
        return Err("mark_synced must clear undo checkpoints".to_string());
    }

    let counts_a = compute_sanity_counts(&peer_a, &clock).map_err(|e| e.to_string())?;
    let counts_b = compute_sanity_counts(&peer_b, &clock).map_err(|e| e.to_string())?;
    if !counts_a.matches_remote(&counts_b) {
        return Err(format!(
            "seed {seed}: sanity mismatch after bidirectional sync: {counts_a:?} != {counts_b:?}"
        ));
    }
    Ok(())
}

fn canary_apkg_path_traversal_rejected() -> Result<(), String> {
    let mut mem = InMemoryMediaStore::new();
    match mem.put_media("../evil", b"x") {
        Err(MataError::InvalidInput(_)) => {}
        other => {
            return Err(format!(
                "canary_apkg_path_traversal_rejected (store) failed: got {other:?}"
            ));
        }
    }

    let clock = DeterministicClock::new(1_700_000_000_000);
    let mut col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
    let bad_apkg = build_path_traversal_apkg().map_err(|e| e.to_string())?;
    match import_apkg_bytes(&bad_apkg, &mut col, &mut mem, &clock) {
        Err(MataError::InvalidInput(_)) => Ok(()),
        other => Err(format!(
            "canary_apkg_path_traversal_rejected (apkg) failed: expected InvalidInput, got {other:?}"
        )),
    }
}

fn canary_undo_empty_rejected() -> Result<(), String> {
    let clock = DeterministicClock::new(1_700_000_000_000);
    let mut col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
    match col.undo_last_review() {
        Err(MataError::NotFound(_)) => {}
        other => {
            return Err(format!(
                "canary_undo_empty_rejected failed: expected NotFound, got {other:?}"
            ));
        }
    }
    col.clear_undo_checkpoints().map_err(|e| e.to_string())?;
    match col.undo_last_review() {
        Err(MataError::NotFound(_)) => Ok(()),
        other => Err(format!(
            "canary_undo_empty_rejected after clear failed: expected NotFound, got {other:?}"
        )),
    }
}

fn canary_search_depth_bound() -> Result<(), String> {
    let clock = DeterministicClock::new(1_700_000_000_000);
    let col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
    let deep = format!(
        "{}tag:a{}",
        "(".repeat(SEARCH_DEPTH_MAX + 1),
        ")".repeat(SEARCH_DEPTH_MAX + 1)
    );
    match col.find_cards(&deep, &clock) {
        Err(MataError::BoundExceeded {
            name: "search_depth",
            ..
        }) => Ok(()),
        other => Err(format!(
            "canary_search_depth_bound failed: expected BoundExceeded(search_depth), got {other:?}"
        )),
    }
}

fn canary_sync_sanity_mismatch_detected() -> Result<(), String> {
    let clock = DeterministicClock::new(1_700_000_000_000);
    let mut rng = DeterministicRng::from_seed(321);
    let mut peer_a = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
    let nt = peer_a
        .create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )
        .map_err(|e| e.to_string())?;
    let (_, cards) = peer_a
        .add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &["word".to_string(), "def".to_string()],
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )
        .map_err(|e| e.to_string())?;

    let mut peer_b = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
    let bytes = export_sqlite_bytes(&peer_a).map_err(|e| e.to_string())?;
    replace_from_sqlite_bytes(&mut peer_b, &bytes).map_err(|e| e.to_string())?;

    // Inject silent unsynced card deletion directly into peer_a
    peer_a
        .anki_connection()
        .execute("DELETE FROM cards WHERE id = ?1", [cards[0].id])
        .map_err(|e| e.to_string())?;

    let counts_a = compute_sanity_counts(&peer_a, &clock).map_err(|e| e.to_string())?;
    let counts_b = compute_sanity_counts(&peer_b, &clock).map_err(|e| e.to_string())?;
    if counts_a.matches_remote(&counts_b) {
        return Err(
            "canary_sync_sanity_mismatch_detected failed: mismatch went undetected".to_string(),
        );
    }
    Ok(())
}

fn canary_apkg_zstd_bomb() -> Result<(), String> {
    let clock = DeterministicClock::new(1_700_000_000_000);
    let mut col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
    let mut mem = InMemoryMediaStore::new();
    let bomb = build_zstd_bomb_apkg().map_err(|e| e.to_string())?;
    match import_apkg_bytes(&bomb, &mut col, &mut mem, &clock) {
        Err(MataError::BoundExceeded {
            name: "package_media_file_bytes",
            ..
        }) => Ok(()),
        other => Err(format!(
            "canary_apkg_zstd_bomb failed: expected BoundExceeded(package_media_file_bytes), got {other:?}"
        )),
    }
}

fn canary_apkg_corrupt_media_sha1() -> Result<(), String> {
    let clock = DeterministicClock::new(1_700_000_000_000);
    let mut col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
    let mut mem = InMemoryMediaStore::new();
    let corrupt = build_corrupt_media_sha1_apkg().map_err(|e| e.to_string())?;
    match import_apkg_bytes(&corrupt, &mut col, &mut mem, &clock) {
        Err(MataError::InvalidInput(_)) => Ok(()),
        other => Err(format!(
            "canary_apkg_corrupt_media_sha1 failed: expected InvalidInput, got {other:?}"
        )),
    }
}

/// A network that acknowledges `applyChunk` without delivering it loses data;
/// the multi-device DST must notice (sanityCheck2 or convergence check).
fn canary_sync_swallowed_chunk_detected() -> Result<(), String> {
    use crate::sync_dst::{FaultRates, Mutation, run_scenario};
    match run_scenario(1, FaultRates::NONE, Mutation::SwallowApplyChunk) {
        Err(_) => Ok(()),
        Ok(_) => Err(
            "canary_sync_swallowed_chunk_detected failed: lost chunks went unnoticed".to_string(),
        ),
    }
}

/// An app that scores with an RWKV engine it forgot to advance after pulling a peer's
/// review serves stale recall predictions; the cross-device RWKV check must notice.
fn canary_rwkv_stale_engine_detected() -> Result<(), String> {
    use crate::sync_dst::{FaultRates, Mutation, run_scenario};
    match run_scenario(1, FaultRates::NONE, Mutation::StaleRwkvEngine) {
        Err(e) if e.contains("RWKV live engine diverged") => Ok(()),
        Err(e) => Err(format!(
            "canary_rwkv_stale_engine_detected failed: scenario broke before the RWKV check: {e}"
        )),
        Ok(_) => Err(
            "canary_rwkv_stale_engine_detected failed: stale RWKV state went unnoticed".to_string(),
        ),
    }
}

fn sim_collection_with_note(clock: &DeterministicClock, seed: u64) -> Result<Collection, String> {
    let mut rng = DeterministicRng::from_seed(seed);
    let mut col = Collection::open_in_memory(clock).map_err(|e| e.to_string())?;
    let nt = col
        .create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            clock,
        )
        .map_err(|e| e.to_string())?;
    col.add_note(
        &NewNote {
            deck_id: 1,
            notetype_id: nt.id,
            fields: &["word".to_string(), "def".to_string()],
            tags: &[],
            allow_duplicate: false,
        },
        clock,
        &mut rng,
    )
    .map_err(|e| e.to_string())?;
    Ok(col)
}

/// A server whose usn moves backwards (restored from backup) must force a
/// full sync instead of silently skipping rows the client thinks it has.
fn canary_sync_usn_regression_detected() -> Result<(), String> {
    use mata_sync::client::{ClientError, SyncClient};
    use mata_sync::memory::InMemorySyncServer;

    let clock = DeterministicClock::new(1_700_000_000_000);
    let mut server = InMemorySyncServer::new(clock.clone(), 77, 1);
    server.add_user("canary", "pw").map_err(|e| e.to_string())?;
    let mut rng = DeterministicRng::from_seed(78);
    let client =
        SyncClient::login(&mut server, "canary", "pw", "canary").map_err(|e| e.to_string())?;
    let mut col = sim_collection_with_note(&clock, 79)?;
    client
        .full_upload(&mut server, &mut col, &clock)
        .map_err(|e| e.to_string())?;
    col.create_deck("Bump", &clock).map_err(|e| e.to_string())?;
    client
        .sync(&mut server, &mut col, &clock, &mut rng)
        .map_err(|e| format!("canary_sync_usn_regression_detected setup sync: {e}"))?;

    // Inject the regression: rewind the server's usn to 0.
    let user = server.user_mut("canary").map_err(|e| e.to_string())?;
    mark_synced(&mut user.col, 0, 1_700_000_000_000).map_err(|e| e.to_string())?;
    match client.sync(&mut server, &mut col, &clock, &mut rng) {
        Err(ClientError::FullSyncRequired { .. }) => Ok(()),
        other => Err(format!(
            "canary_sync_usn_regression_detected failed: regressed server usn accepted: {other:?}"
        )),
    }
}

/// A replayed `/sync/finish` from a completed session must be rejected (409),
/// never committing anything a second time.
fn canary_sync_stale_finish_rejected() -> Result<(), String> {
    use mata_sync::framing::encode_body;
    use mata_sync::memory::InMemorySyncServer;
    use mata_sync::{SyncClient, SyncEndpoint, SyncHeader, SyncRequest};

    let clock = DeterministicClock::new(1_700_000_000_000);
    let mut server = InMemorySyncServer::new(clock.clone(), 91, 1);
    server.add_user("canary", "pw").map_err(|e| e.to_string())?;
    let client =
        SyncClient::login(&mut server, "canary", "pw", "canary").map_err(|e| e.to_string())?;
    let mut col = sim_collection_with_note(&clock, 92)?;
    client
        .full_upload(&mut server, &mut col, &clock)
        .map_err(|e| e.to_string())?;

    let request = |endpoint, body: &[u8]| -> Result<SyncRequest, String> {
        Ok(SyncRequest {
            endpoint,
            header: Some(SyncHeader::new(
                client.host_key(),
                "canary",
                "stale-session",
            )),
            body: encode_body(body).map_err(|e| e.to_string())?,
        })
    };
    let start = server.handle(request(
        SyncEndpoint::Start,
        br#"{"minUsn":0,"lnewer":false}"#,
    )?);
    let finish = server.handle(request(SyncEndpoint::Finish, b"{}")?);
    let replay = server.handle(request(SyncEndpoint::Finish, b"{}")?);
    if start.status != 200 || finish.status != 200 {
        return Err(format!(
            "canary_sync_stale_finish_rejected setup failed: start {} finish {}",
            start.status, finish.status
        ));
    }
    if replay.status != 409 {
        return Err(format!(
            "canary_sync_stale_finish_rejected failed: replayed finish answered {}",
            replay.status
        ));
    }
    Ok(())
}

/// A delayed `/sync/start` arriving after its session was lost (here: aborted)
/// must be rejected (409). Reopening the key would hand the still-running
/// client an empty session, and it would carry on as if the server held what
/// it already pushed.
fn canary_sync_stale_start_after_abort_rejected() -> Result<(), String> {
    use mata_sync::framing::encode_body;
    use mata_sync::memory::InMemorySyncServer;
    use mata_sync::{SyncClient, SyncEndpoint, SyncHeader, SyncRequest};

    let clock = DeterministicClock::new(1_700_000_000_000);
    let mut server = InMemorySyncServer::new(clock.clone(), 93, 1);
    server.add_user("canary", "pw").map_err(|e| e.to_string())?;
    let client =
        SyncClient::login(&mut server, "canary", "pw", "canary").map_err(|e| e.to_string())?;
    let mut col = sim_collection_with_note(&clock, 94)?;
    client
        .full_upload(&mut server, &mut col, &clock)
        .map_err(|e| e.to_string())?;

    let request = |endpoint, body: &[u8]| -> Result<SyncRequest, String> {
        Ok(SyncRequest {
            endpoint,
            header: Some(SyncHeader::new(client.host_key(), "canary", "lost-session")),
            body: encode_body(body).map_err(|e| e.to_string())?,
        })
    };
    let start_body = br#"{"minUsn":0,"lnewer":false}"#;
    let start = server.handle(request(SyncEndpoint::Start, start_body)?);
    let abort = server.handle(request(SyncEndpoint::Abort, b"{}")?);
    let replay = server.handle(request(SyncEndpoint::Start, start_body)?);
    if start.status != 200 || abort.status != 200 {
        return Err(format!(
            "canary_sync_stale_start_after_abort_rejected setup failed: start {} abort {}",
            start.status, abort.status
        ));
    }
    if replay.status != 409 {
        return Err(format!(
            "canary_sync_stale_start_after_abort_rejected failed: replayed start answered {}",
            replay.status
        ));
    }
    Ok(())
}
