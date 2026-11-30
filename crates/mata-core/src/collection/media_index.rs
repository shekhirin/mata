//! The media index ([`crate::format::media`]) as the collection exposes it. Writers that
//! put media in the collection's folder go through [`Collection::store_media`] (or
//! record a write already made with [`Collection::record_media`]) so the index and its
//! collision checks see every name Mata creates.

use std::collections::BTreeMap;

use super::Collection;
use crate::error::MataResult;
use crate::format::media::{
    self, DiskFile, MediaApplied, MediaCollisionGroup, MediaDuplicate, MediaIndexEntry,
    MediaIndexError, MediaReconcileReport, MediaRecorded, MediaScan,
};
use crate::media::MediaStore;
use crate::platform::Clock;

impl Collection {
    /// Whether `name` may be added: refuses names that collide with a live entry by
    /// letter case or Unicode normalization, and names media sync would refuse.
    pub fn check_media_name(&self, name: &str) -> Result<(), MediaIndexError> {
        media::check_name(self.anki_connection(), name)
    }

    /// Writes `bytes` to `store` under `name` and indexes them. A colliding name is
    /// refused before anything is written.
    pub fn store_media(
        &mut self,
        store: &mut dyn MediaStore,
        name: &str,
        bytes: &[u8],
        clock: &dyn Clock,
    ) -> Result<MediaRecorded, MediaIndexError> {
        media::check_name(self.anki_connection(), name)?;
        store.put_media(name, bytes)?;
        self.record_media(store, name, bytes, clock)
    }

    /// Indexes a write of `bytes` to `store` already made, refusing a colliding name
    /// (the caller then owns the file it wrote).
    pub fn record_media(
        &mut self,
        store: &dyn MediaStore,
        name: &str,
        bytes: &[u8],
        clock: &dyn Clock,
    ) -> Result<MediaRecorded, MediaIndexError> {
        media::check_name(self.anki_connection(), name)?;
        // Stamping now spares the next reconcile from rehashing what was just hashed.
        let stamp = store.media_stamp(name)?;
        let tx = self.anki_connection().unchecked_transaction()?;
        let recorded = media::record_write(&tx, name, bytes, stamp, clock.now_epoch_secs())?;
        tx.commit()?;
        Ok(recorded)
    }

    /// Deletes `name` from `store` and tombstones its entry; false if it was absent from both.
    pub fn remove_media(
        &mut self,
        store: &mut dyn MediaStore,
        name: &str,
        clock: &dyn Clock,
    ) -> MataResult<bool> {
        let removed = store.delete_media(name)?;
        let forgotten = self.forget_media(name, clock)?;
        Ok(removed || forgotten)
    }

    /// Tombstones `name` after its file was deleted elsewhere.
    pub fn forget_media(&mut self, name: &str, clock: &dyn Clock) -> MataResult<bool> {
        media::mark_deleted(self.anki_connection(), name, clock.now_epoch_secs())
    }

    /// Brings the index in line with `store`; run after opening, importing, or a full
    /// download. `changed` in the report names files edited under the same name, which
    /// media sync must upload again.
    pub fn reconcile_media_index(
        &mut self,
        store: &dyn MediaStore,
        clock: &dyn Clock,
    ) -> MataResult<MediaReconcileReport> {
        media::reconcile(self.anki_connection(), store, clock.now_epoch_secs())
    }

    /// What this device's folder held when last looked at: the base for a
    /// [`media::scan`] taken off the collection's thread.
    pub fn media_disk_state(&self) -> MataResult<BTreeMap<String, DiskFile>> {
        media::disk_state(self.anki_connection())
    }

    /// Records a scan taken with [`media::scan`], as [`Self::reconcile_media_index`].
    pub fn apply_media_scan(
        &mut self,
        scan: &MediaScan,
        clock: &dyn Clock,
    ) -> MataResult<MediaReconcileReport> {
        media::apply_scan(self.anki_connection(), scan, clock.now_epoch_secs())
    }

    /// Records the downloads and deletions a media sync made to the folder.
    pub fn apply_media_sync(
        &mut self,
        applied: &[MediaApplied],
        clock: &dyn Clock,
    ) -> MataResult<()> {
        media::apply_media_sync(self.anki_connection(), applied, clock.now_epoch_secs())
    }

    /// The entry for `name`, tombstoned or not.
    pub fn media_entry(&self, name: &str) -> MataResult<Option<MediaIndexEntry>> {
        media::entry(self.anki_connection(), name)
    }

    pub fn media_duplicates(&self) -> MataResult<Vec<MediaDuplicate>> {
        media::duplicates(self.anki_connection())
    }

    pub fn media_name_collisions(&self) -> MataResult<Vec<MediaCollisionGroup>> {
        media::collisions(self.anki_connection())
    }
}
