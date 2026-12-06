pub mod audio;
pub mod cardgen;
mod cloze;
pub mod collection;
pub mod error;
pub mod format;
pub mod html_text;
mod import_merge;
pub mod media;
pub mod package;
pub mod platform;
pub mod replay_check;
pub mod revlog;
pub mod schema;
pub mod schema11;
pub mod schema_proto;
pub mod search;
pub mod siblings;
pub mod sidecar;
pub mod study_days;
pub mod sync_support;
pub(crate) mod tags;
pub mod template;
pub mod timing;
pub mod vocab;

pub use cardgen::{EmptyCard, EmptyCardsNote, cloze_numbers_in_fields};
pub use collection::{
    BrowsePage, BrowserSortField, CardBrowserRow, CardFlag, CardInfoRecord, CardRecord,
    ChangeNotetypeReport, ChangeToken, Collection, DeckRecord, DeleteNotesReport, DueKind,
    DuplicateScope, EmptyCardsRemoval, FindReplaceReport, LeechAction, NewNote, NoteBrowserRow,
    NoteKeys, NoteRecord, NotetypeChangeMap, NotetypeRecord, RemoveDecksReport, ReviewCommit,
    ReviewCommitOutcome, ReviewLogRecord, SearchMode, SortOrder, TemplateSpec, UndoResult,
    compute_field_checksum, derive_note_keys, is_leech_lapse, strip_html_for_checksum,
    validate_card_state,
};
pub use error::{MataError, MataResult};
pub use format::history::NoteRevision;
pub use format::media::{
    DiskFile, MediaApplied, MediaCollisionGroup, MediaDuplicate, MediaIndexEntry, MediaIndexError,
    MediaNameCollision, MediaReconcileReport, MediaRecorded, MediaScan, MediaSha1, media_sha1,
    media_sha1_from_hex, media_sha1_hex,
};
pub use format::step_counts::{DeckQueueCounts, DeckStepCounts, StepCounts};
pub use format::upstream::{
    NoteUpstream, UpstreamCollision, UpstreamFieldOutcome, UpstreamFieldReport, UpstreamSource,
};
pub use format::{MATA_DB_EXTENSION, MATA_FORMAT_VERSION, mata_db_path};
pub use media::{
    FsMediaStore, InMemoryMediaStore, MEDIA_FILE_BYTES_MAX, MEDIA_FILENAME_BYTES_MAX, MediaStamp,
    MediaStore, validate_media_filename,
};
pub use package::{
    ImportOptions, ImportReport, MediaEntries, MediaEntry, PACKAGE_MEDIA_ENTRIES_MAX,
    PACKAGE_MEDIA_FILE_BYTES_MAX, PACKAGE_PROTO_BYTES_MAX, PACKAGE_SQLITE_BYTES_MAX, PackageFormat,
    PackageMetadata, ZSTD_MAGIC, export_apkg_bytes, import_apkg_bytes,
    import_apkg_bytes_with_options,
};
pub use platform::{Clock, DeterministicClock, DeterministicRng, IdGenerator, Rng};
pub use replay_check::{
    NotComparable, ReplayCheckpoint, ReplayVerdict, digest_hex, judge as judge_replay,
};
pub use revlog::{ReviewKind, RevlogInterval, current_step_delay_secs};
pub use schema::{
    ANKI_SCHEMA_V18_INDEXES, ANKI_SCHEMA_V18_TABLES, ANKI_SCHEMA_VERSION, open_anki_file,
    open_anki_in_memory, register_anki_collations, sanity_check_conn, verify_schema_v18,
};
pub use schema11::{
    DECK_NAME_SEPARATOR, NotetypeRows, deck_config_from_schema11, deck_config_to_schema11,
    deck_from_schema11, deck_to_schema11, human_deck_name, native_deck_name,
    normalize_native_deck_name, notetype_from_schema11, notetype_to_schema11,
};
pub use search::{
    SEARCH_DEPTH_MAX, SEARCH_REGEX_SIZE_LIMIT, SEARCH_TOKENS_MAX, find_cards, find_notes,
};
pub use sidecar::{
    RWKV_STATE_BYTES_MAX, RwkvStateBatch, RwkvStateRecord, SidecarStore, UndoCheckpoint,
    VocabModelRecord,
};
pub use study_days::{
    LoggedReview, ServerSupport, StudyDay, StudyDayRecord, StudyDays, StudyDaysServer,
    replay_cards_left,
};
pub use sync_support::{
    ChunkCursor, CollectionChanges, CollectionSnapshot, GraveBatch, LocalPending,
    SYNC_CHUNK_BYTES_MAX, SYNC_DB_BYTES_MAX, SanityCheckCounts, SyncCardRow, SyncChunkData,
    SyncConfigRow, SyncDeckConfigRow, SyncDeckRow, SyncFieldRow, SyncNoteRow, SyncNotetypeRow,
    SyncRevlogRow, SyncTagRow, SyncTemplateRow, apply_changes, apply_changes_from_peer,
    apply_chunk, apply_chunk_from_peer, apply_chunk_merging_pending, apply_graves,
    clear_config_usns, clone_in_memory, compute_sanity_counts, export_layer_file,
    export_sqlite_bytes, export_sqlite_file, extract_changes_since_usn, extract_chunk,
    extract_graves_since_usn, mark_modified, mark_synced, mark_synced_as_server,
    prepare_full_upload, record_graves, replace_all_config, replace_from_sqlite_bytes,
    replace_from_sqlite_file, restore_from_files,
};
pub use template::{
    RenderContext, SpecialFields, TEMPLATE_DEPTH_MAX, TEMPLATE_OUTPUT_BYTES_MAX, card_field_map,
    render_template,
};
pub use timing::sched_days_elapsed;
