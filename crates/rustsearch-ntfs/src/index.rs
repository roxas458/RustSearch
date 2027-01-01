//! Transactional disk-backed index.
//!
//! The redb B-tree keeps authoritative metadata on disk. A compact secondary
//! name table supports prefix searches without loading the complete catalogue
//! into RAM. Each USN page is applied atomically with its checkpoint.

use std::io;
use std::path::Path;
use redb::{ReadableTableMetadata, Database, ReadableTable, TableDefinition};
use crate::{UsnJournalInfo, UsnRecordV2, UsnRecordV3, UsnRecordV4};

const ENTRIES: TableDefinition<&[u8], &[u8]> = TableDefinition::new("entries");
const NAMES: TableDefinition<&[u8], &[u8]> = TableDefinition::new("names");
const NGRAMS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("ngrams");
const PATH_COMPONENTS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("path_components");
const CHECKPOINTS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("checkpoints");
pub type FileReferenceNumber = u128;
const SCHEMA: TableDefinition<&str, u64> = TableDefinition::new("schema_metadata");
const MIGRATED: TableDefinition<&[u8], &[u8]> = TableDefinition::new("unified_entries_v1");
const UNIFIED_CHECKPOINTS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("unified_checkpoints_v1");
const UNIFIED_PARENTS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("unified_parents_v1");
const UNIFIED_TOMBSTONES: TableDefinition<&[u8], i64> = TableDefinition::new("unified_tombstones_v1");
const MIGRATED_GRAMS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("unified_grams_v1");
const MIGRATED_NAMES: TableDefinition<&[u8], &[u8]> = TableDefinition::new("unified_names_v1");
const ENTRIES_128: TableDefinition<&[u8], &[u8]> = TableDefinition::new("entries_128");
const EXTENTS_128: TableDefinition<&[u8], &[u8]> = TableDefinition::new("extents_128");
const FILE_DELETE: u32 = 0x0000_0200;
const RENAME_OLD_NAME: u32 = 0x0000_1000;
const RENAME_NEW_NAME: u32 = 0x0000_2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IndexCheckpoint {
    pub journal_id: u64,
    pub last_usn: i64,
    pub next_file_reference_number: u64,
    pub mft_complete: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalState {
    Current,
    ReplayAvailable,
    FullRescanRequired,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedEntry {
    pub volume_id: u64,
    pub file_reference_number: FileReferenceNumber,
    pub parent_file_reference_number: FileReferenceNumber,
    pub usn: i64,
    pub reason: u32,
    pub file_attributes: u32,
    pub name: String,
    pub path: String,
}

/// Common metadata representation for both named USN record versions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnifiedEntry {
    pub volume_id: u64,
    pub file_reference_number: FileReferenceNumber,
    pub parent_file_reference_number: FileReferenceNumber,
    pub usn: i64,
    pub reason: u32,
    pub file_attributes: u32,
    pub name: String,
}

impl UnifiedEntry {
    pub fn from_v2(volume_id: u64, record: &UsnRecordV2) -> Self {
        Self {
            volume_id,
            file_reference_number: u128::from(record.file_reference_number),
            parent_file_reference_number: u128::from(record.parent_file_reference_number),
            usn: record.usn,
            reason: record.reason,
            file_attributes: record.file_attributes,
            name: record.file_name.clone(),
        }
    }

    pub fn from_v3(volume_id: u64, record: &UsnRecordV3) -> Self {
        Self {
            volume_id,
            file_reference_number: record.file_reference_number,
            parent_file_reference_number: record.parent_file_reference_number,
            usn: record.usn,
            reason: record.reason,
            file_attributes: record.file_attributes,
            name: record.file_name.clone(),
        }
    }

    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let name = self.name.as_bytes();
        let len = u32::try_from(name.len()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "filename too long"))?;
        let mut row = Vec::with_capacity(36 + name.len());
        row.extend_from_slice(&self.parent_file_reference_number.to_le_bytes());
        row.extend_from_slice(&self.usn.to_le_bytes());
        row.extend_from_slice(&self.reason.to_le_bytes());
        row.extend_from_slice(&self.file_attributes.to_le_bytes());
        row.extend_from_slice(&len.to_le_bytes());
        row.extend_from_slice(name);
        Ok(row)
    }

    pub fn decode(volume_id: u64, frn: FileReferenceNumber, row: &[u8]) -> io::Result<Self> {
        if row.len() < 36 || u32::from_le_bytes(row[32..36].try_into().unwrap()) as usize != row.len() - 36 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid unified row"));
        }
        Ok(Self {
            volume_id,
            file_reference_number: frn,
            parent_file_reference_number: u128::from_le_bytes(row[..16].try_into().unwrap()),
            usn: i64::from_le_bytes(row[16..24].try_into().unwrap()),
            reason: u32::from_le_bytes(row[24..28].try_into().unwrap()),
            file_attributes: u32::from_le_bytes(row[28..32].try_into().unwrap()),
            name: String::from_utf8(row[36..].to_vec()).map_err(db_error)?,
        })
    }
}

pub struct IndexStore { db: Database }

impl IndexStore {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::open_with_progress(path, |_, _, _| {})
    }

    /// Open the database and report long-running migration/finalization stages.
    /// Counts are updated every 10,000 rows so the UI can stay responsive without
    /// adding per-record overhead to the migration transaction.
    pub fn open_with_progress(
        path: impl AsRef<Path>,
        mut progress: impl FnMut(&str, u64, u64),
    ) -> io::Result<Self> {
        progress("Opening database", 0, 0);
        let db = Database::create(path).map_err(db_error)?;
        let write = db.begin_write().map_err(db_error)?;
        {
            write.open_table(ENTRIES).map_err(db_error)?;
            write.open_table(CHECKPOINTS).map_err(db_error)?;
            write.open_table(EXTENTS_128).map_err(db_error)?;
            write.open_table(SCHEMA).map_err(db_error)?;
            write.open_table(MIGRATED).map_err(db_error)?;
            write.open_table(MIGRATED_NAMES).map_err(db_error)?;
            write.open_table(MIGRATED_GRAMS).map_err(db_error)?;
            write.open_table(UNIFIED_PARENTS).map_err(db_error)?;
            write.open_table(UNIFIED_TOMBSTONES).map_err(db_error)?;
            write.open_table(UNIFIED_CHECKPOINTS).map_err(db_error)?;
        }
        write.commit().map_err(db_error)?;
        let mut store = Self { db };
        progress("Preparing database tables", 0, 0);
        let active = {
            let read = store.db.begin_read().map_err(db_error)?;
            let schema = read.open_table(SCHEMA).map_err(db_error)?;
            let active = schema.get("active_unified").map_err(db_error)?.is_some();
            active
        };
        if !active {
            progress("Preparing existing index", 0, 0);
            store.discard_legacy_migration()?;
            store.prepare_legacy_migration_with_progress(&mut progress)?;
            progress("Verifying existing index", 0, 0);
            store.validate_legacy_migration_with_progress(&mut progress)?;
            // Ensure empty databases also have all runtime tables after snapshot reset.
            let initialize = store.db.begin_write().map_err(db_error)?;
            {
                initialize.open_table(UNIFIED_TOMBSTONES).map_err(db_error)?;
                initialize.open_table(UNIFIED_CHECKPOINTS).map_err(db_error)?;
            }
            initialize.commit().map_err(db_error)?;
            let write = store.db.begin_write().map_err(db_error)?;
            {
                let mut schema = write.open_table(SCHEMA).map_err(db_error)?;
                schema.insert("active_unified", 1).map_err(db_error)?;
            }
            write.commit().map_err(db_error)?;
        }
        progress("Finalizing index storage", 0, 0);
        if store.cleanup_obsolete_secondary_tables()? {
            store.db.compact().map_err(db_error)?;
        }
        progress("Index ready", 1, 1);
        Ok(store)
    }

    /// Retire only derived legacy indexes after the unified schema is active.
    /// Keep legacy primary rows and checkpoints for recovery.
    fn cleanup_obsolete_secondary_tables(&self) -> io::Result<bool> {
        let write = self.db.begin_write().map_err(db_error)?;
        {
            let mut schema = write.open_table(SCHEMA).map_err(db_error)?;
            if schema.get("active_unified").map_err(db_error)?.is_none() {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "unified schema not active"));
            }
            if schema.get("legacy_secondary_cleanup").map_err(db_error)?.is_some() { return Ok(false); }
            write.delete_table(NAMES).map_err(db_error)?;
            write.delete_table(NGRAMS).map_err(db_error)?;
            write.delete_table(PATH_COMPONENTS).map_err(db_error)?;
            schema.insert("legacy_secondary_cleanup", 1).map_err(db_error)?;
        }
        write.commit().map_err(db_error)?;
        Ok(true)
    }

    /// Prepare a shadow snapshot on first startup. The legacy runtime remains
    /// authoritative until all read/write/reset operations can switch together.
    /// Number of live entries in the active index, without scanning records.
    pub fn entry_count(&self) -> io::Result<u64> {
        let read = self.db.begin_read().map_err(db_error)?;
        let table = read.open_table(MIGRATED).map_err(db_error)?;
        table.len().map_err(db_error)
    }

    pub fn initialize_unified_snapshot(&self) -> io::Result<()> {
        let exists = {
            let read = self.db.begin_read().map_err(db_error)?;
            let schema = read.open_table(SCHEMA).map_err(db_error)?;
            let exists = schema.get("legacy_snapshot_version").map_err(db_error)?.is_some();
            exists
        };
        if !exists {
            self.prepare_legacy_migration()?;
        }
        Ok(())
    }

    fn grams(name: &str) -> Vec<String> {
        let chars: Vec<char> = name.to_lowercase().chars().collect();
        if chars.len() < 3 { return Vec::new(); }
        chars.windows(3).map(|w| w.iter().collect())
            .collect::<std::collections::BTreeSet<_>>().into_iter().collect()
    }

    fn decode(volume_id: u64, frn: u64, bytes: &[u8]) -> io::Result<IndexedEntry> {
        if bytes.len() < 28 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated index entry"));
        }
        let parent_file_reference_number = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
        let usn = i64::from_le_bytes(bytes[8..16].try_into().unwrap());
        let reason = u32::from_le_bytes(bytes[16..20].try_into().unwrap());
        let file_attributes = u32::from_le_bytes(bytes[20..24].try_into().unwrap());
        let name_len = u32::from_le_bytes(bytes[24..28].try_into().unwrap()) as usize;
        if name_len != bytes.len() - 28 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid filename length"));
        }
        let name = String::from_utf8(bytes[28..].to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid UTF-8 filename"))?;
        Ok(IndexedEntry { volume_id, file_reference_number: u128::from(frn),
            parent_file_reference_number: u128::from(parent_file_reference_number), usn, reason, file_attributes, path: name.clone(), name })
    }


    fn key128(volume_id: u64, frn: FileReferenceNumber) -> [u8; 24] {
        let mut key = [0u8; 24];
        key[..8].copy_from_slice(&volume_id.to_be_bytes());
        key[8..].copy_from_slice(&frn.to_be_bytes());
        key
    }

    /// Prepare a consistent shadow copy of the legacy V2 index.
    /// The active tables and journal checkpoints are never modified.
    pub fn prepare_legacy_migration(&self) -> io::Result<u64> {
        self.prepare_legacy_migration_with_progress(&mut |_, _, _| {})
    }

    fn prepare_legacy_migration_with_progress<F>(&self, progress: &mut F) -> io::Result<u64>
    where
        F: FnMut(&str, u64, u64),
    {
        const BATCH_SIZE: usize = 5_000;
        let total = {
            let read = self.db.begin_read().map_err(db_error)?;
            let legacy = read.open_table(ENTRIES).map_err(db_error)?;
            legacy.len().map_err(db_error)?
        };
        let mut last_key: Option<Vec<u8>> = None;
        let mut count = 0u64;

        // Commit bounded batches rather than retaining millions of secondary
        // index mutations in one long-lived redb write transaction. If the
        // process exits mid-migration, startup discards this staging snapshot
        // and safely rebuilds it from the untouched legacy table.
        loop {
            let write = self.db.begin_write().map_err(db_error)?;
            let batch: Vec<(Vec<u8>, Vec<u8>)> = {
                let legacy = write.open_table(ENTRIES).map_err(db_error)?;
                if let Some(last) = last_key.as_deref() {
                    legacy.range(last..).map_err(db_error)?.skip(1).take(BATCH_SIZE)
                        .map(|item| {
                            let (key, value) = item.map_err(db_error)?;
                            Ok((key.value().to_vec(), value.value().to_vec()))
                        })
                        .collect::<io::Result<Vec<_>>>()?
                } else {
                    legacy.iter().map_err(db_error)?.take(BATCH_SIZE)
                        .map(|item| {
                            let (key, value) = item.map_err(db_error)?;
                            Ok((key.value().to_vec(), value.value().to_vec()))
                        })
                        .collect::<io::Result<Vec<_>>>()?
                }
            };
            if batch.is_empty() {
                drop(write);
                break;
            }

            {
                let mut target = write.open_table(MIGRATED).map_err(db_error)?;
                let mut names = write.open_table(MIGRATED_NAMES).map_err(db_error)?;
                let mut grams = write.open_table(MIGRATED_GRAMS).map_err(db_error)?;
                let mut parents = write.open_table(UNIFIED_PARENTS).map_err(db_error)?;

                for (key, value) in &batch {
                    if key.len() != 16 {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid legacy key"));
                    }
                    let volume = u64::from_be_bytes(key[..8].try_into().unwrap());
                    let frn = u64::from_be_bytes(key[8..].try_into().unwrap());
                    let entry = Self::decode(volume, frn, value)?;
                    let new_key = Self::key128(volume, u128::from(frn));
                    let mut row = Vec::with_capacity(value.len() + 8);
                    row.extend_from_slice(&u128::from(entry.parent_file_reference_number).to_le_bytes());
                    row.extend_from_slice(&value[8..]);
                    target.insert(new_key.as_slice(), row.as_slice()).map_err(db_error)?;

                    let mut parent_key = Self::key128(volume, u128::from(entry.parent_file_reference_number)).to_vec();
                    parent_key.extend_from_slice(&u128::from(frn).to_be_bytes());
                    parents.insert(parent_key.as_slice(), &[][..]).map_err(db_error)?;

                    let mut posting = entry.name.to_lowercase().into_bytes();
                    posting.push(0);
                    posting.extend_from_slice(&new_key);
                    names.insert(posting.as_slice(), &[][..]).map_err(db_error)?;

                    for gram in Self::grams(&entry.name) {
                        let mut posting = gram.into_bytes();
                        posting.push(0);
                        posting.extend_from_slice(&new_key);
                        grams.insert(posting.as_slice(), &[][..]).map_err(db_error)?;
                    }
                }
            }
            write.commit().map_err(db_error)?;
            count = count.saturating_add(batch.len() as u64);
            last_key = batch.last().map(|(key, _)| key.clone());
            progress("Copying existing index", count, total);
        }

        if count != total {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "migration source changed during copy"));
        }

        // Publish the snapshot marker and journal cursors only after all pages
        // have committed. Until then the unified schema remains inactive.
        let write = self.db.begin_write().map_err(db_error)?;
        {
            let legacy_cursors = write.open_table(CHECKPOINTS).map_err(db_error)?;
            let mut unified_cursors = write.open_table(UNIFIED_CHECKPOINTS).map_err(db_error)?;
            for item in legacy_cursors.iter().map_err(db_error)? {
                let (key, value) = item.map_err(db_error)?;
                if key.value().len() != 8 || value.value().len() != 25 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid legacy journal cursor"));
                }
                unified_cursors.insert(key.value(), value.value()).map_err(db_error)?;
            }
            let mut schema = write.open_table(SCHEMA).map_err(db_error)?;
            if schema.get("legacy_snapshot_version").map_err(db_error)?.is_some() {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "migration snapshot already exists"));
            }
            schema.insert("legacy_snapshot_version", 1).map_err(db_error)?;
            schema.insert("legacy_snapshot_count", count).map_err(db_error)?;
        }
        write.commit().map_err(db_error)?;
        Ok(count)
    }

    /// Discard a prepared snapshot without touching the live index or cursors.
    pub fn discard_legacy_migration(&self) -> io::Result<()> {
        let write = self.db.begin_write().map_err(db_error)?;
        {
            let mut schema = write.open_table(SCHEMA).map_err(db_error)?;
            if schema.get("active_unified").map_err(db_error)?.is_some() {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "cannot discard active index"));
            }
            schema.remove("legacy_snapshot_version").map_err(db_error)?;
            schema.remove("legacy_snapshot_count").map_err(db_error)?;
        }
        write.delete_table(MIGRATED).map_err(db_error)?;
        write.delete_table(MIGRATED_NAMES).map_err(db_error)?;
        write.delete_table(MIGRATED_GRAMS).map_err(db_error)?;
        write.delete_table(UNIFIED_PARENTS).map_err(db_error)?;
        write.delete_table(UNIFIED_CHECKPOINTS).map_err(db_error)?;
        write.delete_table(UNIFIED_TOMBSTONES).map_err(db_error)?;
        write.commit().map_err(db_error)?;
        Ok(())
    }

    /// Apply named events to the staging index in one transaction.
    /// The caller must not treat this as advancing the live journal cursor.
    pub fn apply_unified_records(&self, records: &[UnifiedEntry]) -> io::Result<()> {
        self.apply_unified_batch(records, None, None)
    }

    pub fn apply_unified_v2_page(&self, volume_id: u64, records: &[UsnRecordV2], checkpoint: IndexCheckpoint) -> io::Result<()> {
        let records: Vec<_> = records.iter().map(|r| UnifiedEntry::from_v2(volume_id, r)).collect();
        self.apply_unified_page(volume_id, &records, checkpoint)
    }

    pub fn apply_unified_v3_page(&self, volume_id: u64, records: &[UsnRecordV3], checkpoint: IndexCheckpoint) -> io::Result<()> {
        let records: Vec<_> = records.iter().map(|r| UnifiedEntry::from_v3(volume_id, r)).collect();
        self.apply_unified_page(volume_id, &records, checkpoint)
    }

    pub fn apply_unified_page(&self, volume_id: u64, records: &[UnifiedEntry], checkpoint: IndexCheckpoint) -> io::Result<()> {
        if records.iter().any(|r| r.volume_id != volume_id) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "mixed-volume journal page"));
        }
        self.apply_unified_batch(records, Some((volume_id, checkpoint)), None)
    }

    fn apply_unified_batch(&self, records: &[UnifiedEntry], checkpoint: Option<(u64, IndexCheckpoint)>, extent_records: Option<(u64, &[UsnRecordV4])>) -> io::Result<()> {
        let write = self.db.begin_write().map_err(db_error)?;
        {
            let mut entries = write.open_table(MIGRATED).map_err(db_error)?;
            let mut names = write.open_table(MIGRATED_NAMES).map_err(db_error)?;
            let mut grams = write.open_table(MIGRATED_GRAMS).map_err(db_error)?;
            let mut parents = write.open_table(UNIFIED_PARENTS).map_err(db_error)?;
            let mut tombstones = write.open_table(UNIFIED_TOMBSTONES).map_err(db_error)?;
            let mut extents = write.open_table(EXTENTS_128).map_err(db_error)?;
            for entry in records {
                let key = Self::key128(entry.volume_id, entry.file_reference_number);
                if tombstones.get(key.as_slice()).map_err(db_error)?.is_some_and(|v| v.value() >= entry.usn) {
                    continue;
                }
                let old = entries.get(key.as_slice()).map_err(db_error)?
                    .map(|v| UnifiedEntry::decode(entry.volume_id, entry.file_reference_number, v.value())).transpose()?;
                if old.as_ref().is_some_and(|v| v.usn > entry.usn || (v.usn == entry.usn && entry.reason & FILE_DELETE == 0)) { continue; }
                if entry.reason & RENAME_OLD_NAME != 0 && entry.reason & (RENAME_NEW_NAME | FILE_DELETE) == 0 { continue; }
                let posting = |name: &str| {
                    let mut p = name.to_lowercase().into_bytes();
                    p.push(0);
                    p.extend_from_slice(&key);
                    p
                };
                let parent_key = |parent: FileReferenceNumber| {
                    let mut p = Self::key128(entry.volume_id, parent).to_vec();
                    p.extend_from_slice(&entry.file_reference_number.to_be_bytes());
                    p
                };
                let deleting = entry.reason & FILE_DELETE != 0;
                let name_changed = old.as_ref().is_none_or(|v| v.name != entry.name && v.name.to_lowercase() != entry.name.to_lowercase());
                let parent_changed = old.as_ref().is_none_or(|v| v.parent_file_reference_number != entry.parent_file_reference_number);
                if let Some(old) = old.as_ref() {
                    if deleting || name_changed {
                        names.remove(posting(&old.name).as_slice()).map_err(db_error)?;
                        for gram in Self::grams(&old.name) {
                            grams.remove(posting(&gram).as_slice()).map_err(db_error)?;
                        }
                    }
                    if deleting || parent_changed {
                        parents.remove(parent_key(old.parent_file_reference_number).as_slice()).map_err(db_error)?;
                    }
                }
                if entry.reason & FILE_DELETE != 0 {
                    entries.remove(key.as_slice()).map_err(db_error)?;
                    extents.remove(key.as_slice()).map_err(db_error)?;
                    tombstones.insert(key.as_slice(), entry.usn).map_err(db_error)?;
                } else {
                    let row = entry.encode()?;
                    entries.insert(key.as_slice(), row.as_slice()).map_err(db_error)?;
                    if name_changed {
                        names.insert(posting(&entry.name).as_slice(), &[][..]).map_err(db_error)?;
                        for gram in Self::grams(&entry.name) {
                            grams.insert(posting(&gram).as_slice(), &[][..]).map_err(db_error)?;
                        }
                    }
                    if parent_changed {
                        parents.insert(parent_key(entry.parent_file_reference_number).as_slice(), &[][..]).map_err(db_error)?;
                    }
                    tombstones.remove(key.as_slice()).map_err(db_error)?;
                }
            }
        }
        if let Some((volume_id, records)) = extent_records {
        {
            let mut extents = write.open_table(EXTENTS_128).map_err(db_error)?;
            let tombstones = write.open_table(UNIFIED_TOMBSTONES).map_err(db_error)?;
            for record in records {
                let key = Self::key128(volume_id, record.file_reference_number);
                if tombstones.get(key.as_slice()).map_err(db_error)?.is_some_and(|v| v.value() >= record.usn) { continue; }
                if let Some(old) = extents.get(key.as_slice()).map_err(db_error)? {
                    let old_bytes = old.value();
                    if old_bytes.len() < 24 {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated V4 extent row"));
                    }
                    let old_usn = i64::from_le_bytes(old_bytes[16..24].try_into().unwrap());
                    if record.usn < old_usn { continue; }
                    if record.usn == old_usn && old_bytes.len() >= 40 {
                        let remaining = u32::from_le_bytes(old_bytes[32..36].try_into().unwrap());
                        if u32::from(record.remaining_extents) >= remaining { continue; }
                    }
                }
                let mut value = Vec::with_capacity(40 + record.extents.len() * 16);
                value.extend_from_slice(&record.parent_file_reference_number.to_le_bytes());
                value.extend_from_slice(&record.usn.to_le_bytes());
                value.extend_from_slice(&record.reason.to_le_bytes());
                value.extend_from_slice(&record.source_info.to_le_bytes());
                value.extend_from_slice(&record.remaining_extents.to_le_bytes());
                value.extend_from_slice(&(record.extents.len() as u32).to_le_bytes());
                for extent in &record.extents {
                    value.extend_from_slice(&extent.offset.to_le_bytes());
                    value.extend_from_slice(&extent.length.to_le_bytes());
                }
                let previous = extents.get(key.as_slice()).map_err(db_error)?.map(|v| v.value().to_vec());
                if let Some(old) = previous {
                    if old.len() >= 40 && i64::from_le_bytes(old[16..24].try_into().unwrap()) == record.usn {
                        let old_count = u32::from_le_bytes(old[36..40].try_into().unwrap());
                        if old.len().checked_sub(40) != (old_count as usize).checked_mul(16) {
                            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid stored extents"));
                        }
                        let count = old_count.checked_add(record.extents.len() as u32)
                            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "extent count overflow"))?;
                        value[36..40].copy_from_slice(&count.to_le_bytes());
                        value.splice(40..40, old[40..].iter().copied());
                    }
                }
                extents.insert(key.as_slice(), value.as_slice()).map_err(db_error)?;
            }
        }
        }
        if let Some((volume_id, checkpoint)) = checkpoint {
            let mut cursors = write.open_table(UNIFIED_CHECKPOINTS).map_err(db_error)?;
            let key = volume_id.to_be_bytes();
            if let Some(previous) = cursors.get(key.as_slice()).map_err(db_error)? {
                let p = previous.value();
                if p.len() != 25 || u64::from_le_bytes(p[..8].try_into().unwrap()) != checkpoint.journal_id
                    || i64::from_le_bytes(p[8..16].try_into().unwrap()) > checkpoint.last_usn
                    || u64::from_le_bytes(p[16..24].try_into().unwrap()) > checkpoint.next_file_reference_number
                    || (p[24] != 0 && !checkpoint.mft_complete) {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "journal changed or cursor regressed"));
                }
            }
            let mut bytes = Vec::with_capacity(25);
            bytes.extend_from_slice(&checkpoint.journal_id.to_le_bytes());
            bytes.extend_from_slice(&checkpoint.last_usn.to_le_bytes());
            bytes.extend_from_slice(&checkpoint.next_file_reference_number.to_le_bytes());
            bytes.push(u8::from(checkpoint.mft_complete));
            cursors.insert(key.as_slice(), bytes.as_slice()).map_err(db_error)?;
        }
        write.commit().map_err(db_error)?;
        Ok(())
    }

    /// Enumerate a bounded page of direct children in FRN order.
    /// The caller can resume using the last returned identifier.
    pub fn children_page(&self, volume_id: u64, parent: FileReferenceNumber,
        after: Option<FileReferenceNumber>, limit: usize) -> io::Result<Vec<UnifiedEntry>> {
        if limit == 0 || after == Some(u128::MAX) { return Ok(Vec::new()); }
        let read = self.db.begin_read().map_err(db_error)?;
        let parents = read.open_table(UNIFIED_PARENTS).map_err(db_error)?;
        let entries = read.open_table(MIGRATED).map_err(db_error)?;
        let prefix = Self::key128(volume_id, parent);
        let mut lower = prefix.to_vec();
        lower.extend_from_slice(&after.map_or(0, |v| v + 1).to_be_bytes());
        let mut upper = prefix.to_vec();
        upper.extend_from_slice(&u128::MAX.to_be_bytes());
        let mut result = Vec::with_capacity(limit.min(256));
        for item in parents.range(lower.as_slice()..=upper.as_slice()).map_err(db_error)? {
            let (key, _) = item.map_err(db_error)?;
            let bytes = key.value();
            if bytes.len() != 40 { return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid parent posting")); }
            let child = u128::from_be_bytes(bytes[24..].try_into().unwrap());
            if child == parent { continue; }
            let child_key = Self::key128(volume_id, child);
            let row = entries.get(child_key.as_slice()).map_err(db_error)?
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "dangling parent posting"))?;
            result.push(UnifiedEntry::decode(volume_id, child, row.value())?);
            if result.len() >= limit { break; }
        }
        Ok(result)
    }

    /// Search descendants using bounded depth-first traversal in a single read snapshot.
    pub fn search_subtree(&self, volume_id: u64, root: FileReferenceNumber,
        query: &str, limit: usize) -> io::Result<Vec<UnifiedEntry>> {
        let read = self.db.begin_read().map_err(db_error)?;
        Self::search_subtree_snapshot(&read, volume_id, root, query, limit)
    }

    fn search_subtree_snapshot(read: &redb::ReadTransaction, volume_id: u64, root: FileReferenceNumber,
        query: &str, limit: usize) -> io::Result<Vec<UnifiedEntry>> {
        Ok(Self::search_subtree_paths(read, volume_id, root, query, limit, "", &|| false, &|_| true)?.into_iter().map(|(entry, _)| entry).collect())
    }

    fn search_subtree_paths(read: &redb::ReadTransaction, volume_id: u64, root: FileReferenceNumber,
        query: &str, limit: usize, prefix: &str, cancelled: &impl Fn() -> bool, accept: &impl Fn(&UnifiedEntry) -> bool) -> io::Result<Vec<(UnifiedEntry, String)>> {
        let mut results = Vec::with_capacity(limit.min(256));
        if limit == 0 { return Ok(results); }
        let parents = read.open_table(UNIFIED_PARENTS).map_err(db_error)?;
        let entries = read.open_table(MIGRATED).map_err(db_error)?;
        let needle = query.replace('/', "\\").to_lowercase();
        let mut stack = vec![(root, None::<u128>, prefix.to_owned())];
        let mut active = std::collections::HashSet::new();
        active.insert(root);
        while let Some((parent, after, path)) = stack.last_mut() {
            if cancelled() { return Err(io::Error::from(io::ErrorKind::Interrupted)); }
            let prefix = Self::key128(volume_id, *parent);
            let mut lower = prefix.to_vec();
            let mut upper = prefix.to_vec();
            upper.extend_from_slice(&u128::MAX.to_be_bytes());
            let next = if *after == Some(u128::MAX) { None } else {
                lower.extend_from_slice(&after.map_or(0, |v| v + 1).to_be_bytes());
                parents.range(lower.as_slice()..=upper.as_slice()).map_err(db_error)?.next().transpose().map_err(db_error)?
            };
            let Some((key, _)) = next else {
                active.remove(parent);
                stack.pop();
                continue;
            };
            let bytes = key.value();
            if bytes.len() != 40 { return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid parent posting")); }
            let child = u128::from_be_bytes(bytes[24..].try_into().unwrap());
            *after = Some(child);
            if active.contains(&child) { continue; }
            let child_key = Self::key128(volume_id, child);
            let row = entries.get(child_key.as_slice()).map_err(db_error)?
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "dangling parent posting"))?;
            let entry = UnifiedEntry::decode(volume_id, child, row.value())?;
            if entry.parent_file_reference_number != *parent {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "inconsistent parent posting"));
            }
            let child_path = if path.is_empty() { entry.name.clone() } else { format!("{}\\{}", path, entry.name) };
            let directory = entry.file_attributes & 0x10 != 0;
            if child_path.to_lowercase().contains(&needle) && accept(&entry) {
                results.push((entry, child_path.clone()));
                if results.len() >= limit { break; }
            }
            if directory && stack.len() < 1024 {
                active.insert(child);
                stack.push((child, None, child_path));
            }
        }
        Ok(results)
    }

    /// Search the unified index without truncating file identifiers.
    pub fn search_unified(&self, query: &str, limit: usize) -> io::Result<Vec<(UnifiedEntry, String)>> {
        if query.trim().is_empty() { return Ok(Vec::new()); }
        self.search_unified_cancellable(query, limit, &|| false, &|_| true)
    }

    fn search_unified_cancellable(&self, query: &str, limit: usize, cancelled: &impl Fn() -> bool, accept: &impl Fn(&UnifiedEntry) -> bool) -> io::Result<Vec<(UnifiedEntry, String)>> {
        if cancelled() { return Err(io::Error::from(io::ErrorKind::Interrupted)); }
        let query = query.trim().replace('/', "\\").to_lowercase();
        if limit == 0 { return Ok(Vec::new()); }
        let read = self.db.begin_read().map_err(db_error)?;
        let entries = read.open_table(MIGRATED).map_err(db_error)?;
        let names = read.open_table(MIGRATED_NAMES).map_err(db_error)?;
        let mut results = Vec::with_capacity(limit.min(256));
        let (mode, raw_needle) = if let Some(q) = query.strip_prefix("contains:") { (1, q) }
            else if let Some(q) = query.strip_prefix("path:") { (2, q) }
            else if let Some(q) = query.strip_prefix("name:") { (0, q) }
            else if query.contains('\\') { (2, query.as_str()) }
            else { (1, query.as_str()) };
        // Stored paths are volume-relative. Normalize absolute drive paths,
        // so e.g. C:\Users\Public also matches Users\Public.
        let needle = if mode == 2 {
            let path = raw_needle.trim_start_matches('\\');
            let path = if path.as_bytes().get(1) == Some(&b':') { &path[2..] } else { path };
            path.trim_matches('\\')
        } else {
            raw_needle
        };
        if needle.is_empty() && !query.is_empty() { return Ok(results); }
        // Explicit scoped queries use the parent index rather than scanning names.
        // Syntax: subtree:<volume-id>:<decimal-frn>:<relative-path>
        if let Some(scope) = query.strip_prefix("subtree:") {
            let mut fields = scope.splitn(3, ':');
            let volume = fields.next().and_then(|v| v.parse::<u64>().ok());
            let root = fields.next().and_then(|v| v.parse::<u128>().ok());
            let filter = fields.next().unwrap_or("");
            let (Some(volume), Some(root)) = (volume, root) else {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid subtree scope"));
            };
            let scoped = Self::search_subtree_paths(&read, volume, root, filter, limit, "", cancelled, accept)?;
            let scoped = scoped.into_iter().map(|(entry, _)| entry);
            for entry in scoped {
                if cancelled() { return Err(io::Error::from(io::ErrorKind::Interrupted)); }
                let mut parts = vec![entry.name.clone()];
                let mut visited = std::collections::HashSet::new();
                visited.insert(entry.file_reference_number);
                let mut parent = entry.parent_file_reference_number;
                let mut resolved = parent == 0 || parent == entry.file_reference_number;
                while !resolved && visited.insert(parent) {
                    if cancelled() { return Err(io::Error::from(io::ErrorKind::Interrupted)); }
                    if visited.len() > 1024 { break; }
                    let key = Self::key128(volume, parent);
                    let Some(row) = entries.get(key.as_slice()).map_err(db_error)? else { break; };
                    let ancestor = UnifiedEntry::decode(volume, parent, row.value())?;
                    if !ancestor.name.is_empty() && ancestor.name != "." { parts.push(ancestor.name); }
                    if ancestor.parent_file_reference_number == parent || ancestor.parent_file_reference_number == 0 {
                        resolved = true;
                        break;
                    }
                    parent = ancestor.parent_file_reference_number;
                }
                if !resolved { continue; }
                parts.reverse();
                results.push((entry, parts.join("\\")));
            }
            return Ok(results);
        }
        // A complete interior component must match an indexed name exactly.
        // Use it as a safe candidate filter for multi-component path queries.
        let path_anchor = if mode == 2 {
            let components: Vec<_> = needle.split('\\').collect();
            if components.len() >= 3 {
                components[1..components.len()-1].iter().copied()
                    .filter(|c| !c.is_empty() && *c != ".")
                    .max_by_key(|c| c.len())
            } else if components.len() == 2 && components[0].chars().count() >= 3 && !components[0].contains(':') {
                Some(components[0])
            } else { None }
        } else { None };
        if let Some(anchor) = path_anchor {
            let partial = needle.split('\\').count() == 2;
            let anchor_grams = Self::grams(anchor);
            let gram_table = read.open_table(MIGRATED_GRAMS).map_err(db_error)?;
            let indexed_anchor = if partial { anchor_grams.first().map(String::as_str).unwrap_or(anchor) } else { anchor };
            let mut low = indexed_anchor.as_bytes().to_vec();
            let mut high = low.clone();
            low.push(0);
            high.push(1);
            let mut seen = std::collections::HashSet::new();
            let candidates = if partial {
                gram_table.range(low.as_slice()..high.as_slice()).map_err(db_error)?
            } else {
                names.range(low.as_slice()..high.as_slice()).map_err(db_error)?
            };
            for item in candidates {
                if cancelled() { return Err(io::Error::from(io::ErrorKind::Interrupted)); }
                let (posting, _) = item.map_err(db_error)?;
                let p = posting.value();
                if p.len() < 25 { return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid name posting")); }
                let key = &p[p.len()-24..];
                let volume = u64::from_be_bytes(key[..8].try_into().unwrap());
                let root = u128::from_be_bytes(key[8..].try_into().unwrap());
                let Some(row) = entries.get(key).map_err(db_error)? else { continue; };
                let root_entry = UnifiedEntry::decode(volume, root, row.value())?;
                if root_entry.file_attributes & 0x10 == 0 || (partial && !root_entry.name.to_lowercase().ends_with(anchor)) { continue; }
                let mut prefix = vec![root_entry.name];
                let mut visited = std::collections::HashSet::new();
                visited.insert(root);
                let mut parent = root_entry.parent_file_reference_number;
                let mut resolved = parent == 0 || parent == root;
                while !resolved && visited.insert(parent) {
                    if cancelled() { return Err(io::Error::from(io::ErrorKind::Interrupted)); }
                    if visited.len() > 1024 { break; }
                    let key = Self::key128(volume, parent);
                    let Some(row) = entries.get(key.as_slice()).map_err(db_error)? else { break; };
                    let ancestor = UnifiedEntry::decode(volume, parent, row.value())?;
                    if !ancestor.name.is_empty() && ancestor.name != "." { prefix.push(ancestor.name); }
                    if ancestor.parent_file_reference_number == parent || ancestor.parent_file_reference_number == 0 {
                        resolved = true;
                        break;
                    }
                    parent = ancestor.parent_file_reference_number;
                }
                if !resolved { continue; }
                prefix.reverse();
                let prefix = prefix.join("\\");
                // Filter on the complete path during traversal, not after applying the limit.
                let remaining = limit - results.len();
                let scoped = Self::search_subtree_paths(&read, volume, root, needle, remaining, &prefix, cancelled, &|entry| accept(entry) && !seen.contains(&(volume, entry.file_reference_number)))?;
                for (entry, path) in scoped {
                    if seen.insert((volume, entry.file_reference_number)) {
                        results.push((entry, path));
                        if results.len() >= limit { return Ok(results); }
                    }
                }
            }
            return Ok(results);
        }
        let grams = read.open_table(MIGRATED_GRAMS).map_err(db_error)?;
        let query_grams = Self::grams(needle);
        // Select the least frequent sampled trigram instead of always using the
        // alphabetically first one. Bound sampling to avoid expensive counts.
        let mut selected_gram = query_grams.first();
        if mode == 1 && query_grams.len() > 1 {
            let mut best = usize::MAX;
            for gram in query_grams.iter().take(8) {
                if cancelled() { return Err(io::Error::from(io::ErrorKind::Interrupted)); }
                let mut low = gram.as_bytes().to_vec();
                let mut high = low.clone();
                low.push(0);
                high.push(1);
                let mut count = 0usize;
                for item in grams.range(low.as_slice()..high.as_slice()).map_err(db_error)?.take(best.min(256)) {
                    item.map_err(db_error)?;
                    count += 1;
                }
                if count < best {
                    best = count;
                    selected_gram = Some(gram);
                }
                if best == 0 { return Ok(results); }
            }
        }
        let mut upper = needle.as_bytes().to_vec();
        upper.push(255);
        let mut gram_prefix = Vec::new();
        let mut gram_upper = Vec::new();
        if mode == 1 && !query_grams.is_empty() {
            gram_prefix.extend_from_slice(selected_gram.unwrap().as_bytes());
            gram_prefix.push(0);
            gram_upper.extend_from_slice(selected_gram.unwrap().as_bytes());
            gram_upper.push(1);
        }
        let mut candidates = if mode == 0 {
            names.range(needle.as_bytes()..upper.as_slice()).map_err(db_error)?
        } else if !gram_prefix.is_empty() {
            grams.range(gram_prefix.as_slice()..gram_upper.as_slice()).map_err(db_error)?
        } else {
            names.iter().map_err(db_error)?
        };
        // Cache only within this read snapshot; renames cannot leave stale paths.
        let mut ancestors: std::collections::HashMap<(u64, u128), Option<(String, u128)>> = std::collections::HashMap::new();
        for item in &mut candidates {
            if cancelled() { return Err(io::Error::from(io::ErrorKind::Interrupted)); }
            let (posting, _) = item.map_err(db_error)?;
            let p = posting.value();
            if p.len() < 25 { return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid unified posting")); }
            let key = &p[p.len()-24..];
            let volume = u64::from_be_bytes(key[..8].try_into().unwrap());
            let frn = u128::from_be_bytes(key[8..].try_into().unwrap());
            let row = entries.get(key).map_err(db_error)?
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "dangling unified posting"))?;
            let entry = UnifiedEntry::decode(volume, frn, row.value())?;
            if !accept(&entry) || (mode == 1 && !entry.name.to_lowercase().contains(needle)) { continue; }
            let mut parts = vec![entry.name.clone()];
            let mut visited = std::collections::HashSet::new();
            visited.insert(frn);
            let mut parent = entry.parent_file_reference_number;
            let mut resolved = parent == 0 || parent == frn;
            while !resolved && visited.insert(parent) {
                if cancelled() { return Err(io::Error::from(io::ErrorKind::Interrupted)); }
                if visited.len() > 1024 { break; }
                let cache_key = (volume, parent);
                if !ancestors.contains_key(&cache_key) {
                    if ancestors.len() >= 4096 { ancestors.clear(); }
                    let key = Self::key128(volume, parent);
                    let value = entries.get(key.as_slice()).map_err(db_error)?
                        .map(|row| UnifiedEntry::decode(volume, parent, row.value()))
                        .transpose()?
                        .map(|ancestor| (ancestor.name, ancestor.parent_file_reference_number));
                    ancestors.insert(cache_key, value);
                }
                let Some(Some((name, next_parent))) = ancestors.get(&cache_key) else { break; };
                if !name.is_empty() && name != "." {
                    parts.push(name.clone());
                }
                if *next_parent == parent || *next_parent == 0 {
                    resolved = true;
                    break;
                }
                parent = *next_parent;
            }
            let path = if resolved {
                parts.reverse();
                parts.join("\\")
            } else {
                String::new()
            };
            if mode == 2 && (path.is_empty() || !path.to_lowercase().contains(needle)) { continue; }
            results.push((entry, path));
            if results.len() >= limit { break; }
        }
        Ok(results)
    }

    /// Verify the shadow snapshot against the current legacy source.
    /// A changed source invalidates the snapshot; this does not activate it.
    pub fn validate_legacy_migration(&self) -> io::Result<u64> {
        self.validate_legacy_migration_with_progress(&mut |_, _, _| {})
    }

    fn validate_legacy_migration_with_progress<F>(&self, progress: &mut F) -> io::Result<u64>
    where
        F: FnMut(&str, u64, u64),
    {
        let read = self.db.begin_read().map_err(db_error)?;
        let schema = read.open_table(SCHEMA).map_err(db_error)?;
        let expected = schema.get("legacy_snapshot_count").map_err(db_error)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "migration snapshot missing"))?.value();
        let legacy = read.open_table(ENTRIES).map_err(db_error)?;
        let target = read.open_table(MIGRATED).map_err(db_error)?;
        let names = read.open_table(MIGRATED_NAMES).map_err(db_error)?;
        let grams = read.open_table(MIGRATED_GRAMS).map_err(db_error)?;
        let total = legacy.len().map_err(db_error)?;
        if total != expected || target.len().map_err(db_error)? != expected || names.len().map_err(db_error)? != expected {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "migration count mismatch"));
        }
        let mut gram_count = 0u64;
        let mut processed = 0u64;
        for item in legacy.iter().map_err(db_error)? {
            let (key, value) = item.map_err(db_error)?;
            let k = key.value();
            if k.len() != 16 { return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid legacy key")); }
            let volume = u64::from_be_bytes(k[..8].try_into().unwrap());
            let frn = u64::from_be_bytes(k[8..].try_into().unwrap());
            let entry = Self::decode(volume, frn, value.value())?;
            let new_key = Self::key128(volume, u128::from(frn));
            let mut row = u128::from(entry.parent_file_reference_number).to_le_bytes().to_vec();
            row.extend_from_slice(&value.value()[8..]);
            let stored = target.get(new_key.as_slice()).map_err(db_error)?
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing migrated row"))?;
            if stored.value() != row.as_slice() {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "migration row mismatch"));
            }
            let mut posting = entry.name.to_lowercase().into_bytes();
            posting.push(0);
            posting.extend_from_slice(&new_key);
            if names.get(posting.as_slice()).map_err(db_error)?.is_none() {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "missing name posting"));
            }
            for gram in Self::grams(&entry.name) {
                let mut posting = gram.into_bytes();
                posting.push(0);
                posting.extend_from_slice(&new_key);
                if grams.get(posting.as_slice()).map_err(db_error)?.is_none() {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "missing gram posting"));
                }
                gram_count += 1;
            }
            processed += 1;
            if processed % 10_000 == 0 { progress("Verifying existing index", processed, total); }
        }
        progress("Verifying existing index", processed, total);
        if grams.len().map_err(db_error)? != gram_count {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected gram postings"));
        }
        Ok(expected)
    }

    /// Store V3 records in a separate 128-bit namespace while the legacy V2
    /// database remains readable. This avoids truncating file identifiers.
    pub fn apply_v3_records(&self, volume_id: u64, records: &[UsnRecordV3]) -> io::Result<()> {
        let records: Vec<_> = records.iter().map(|r| UnifiedEntry::from_v3(volume_id,r)).collect();
        self.apply_unified_records(&records)
    }

    /// Persist V4 extent-change records separately: V4 carries no filename and
    /// must not be interpreted as a create/rename event.
    pub fn apply_v4_extents(&self, volume_id: u64, records: &[UsnRecordV4]) -> io::Result<()> {
        self.apply_unified_batch(&[], None, Some((volume_id, records)))
    }

    pub fn apply_mixed_page(&self, volume_id: u64, v2: &[UsnRecordV2], v3: &[UsnRecordV3], v4: &[UsnRecordV4], checkpoint: IndexCheckpoint) -> io::Result<()> {
        let mut records: Vec<_> = v2.iter().map(|r| UnifiedEntry::from_v2(volume_id, r)).chain(v3.iter().map(|r| UnifiedEntry::from_v3(volume_id, r))).collect();
        records.sort_by_key(|r| r.usn);
        self.apply_unified_batch(&records, Some((volume_id, checkpoint)), Some((volume_id, v4)))
    }

    /// Atomically apply changes and persist the cursor. FRNs are volume-scoped.
    pub fn apply_usn_page(&self, volume_id: u64, records: &[UsnRecordV2],
        checkpoint: IndexCheckpoint) -> io::Result<()> {
        self.apply_unified_v2_page(volume_id, records, checkpoint)
    }

    pub fn unified_checkpoint(&self, volume_id: u64) -> io::Result<Option<IndexCheckpoint>> {
        let read = self.db.begin_read().map_err(db_error)?;
        let table = read.open_table(UNIFIED_CHECKPOINTS).map_err(db_error)?;
        let Some(value) = table.get(volume_id.to_be_bytes().as_slice()).map_err(db_error)? else {
            return Ok(None);
        };
        let bytes = value.value();
        if bytes.len() != 25 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid checkpoint"));
        }
        Ok(Some(IndexCheckpoint {
            journal_id: u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
            last_usn: i64::from_le_bytes(bytes[8..16].try_into().unwrap()),
            next_file_reference_number: u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
            mft_complete: bytes[24] != 0,
        }))
    }

    pub fn checkpoint(&self, volume_id: u64) -> io::Result<Option<IndexCheckpoint>> {
        self.unified_checkpoint(volume_id)
    }

    /// Remove one volume's rows before a required full rebuild.
    pub fn clear_volume(&self, volume_id: u64) -> io::Result<()> {
        const BATCH_SIZE: usize = 4_096;
        let lower = Self::key128(volume_id, 0);
        let upper = Self::key128(volume_id, u128::MAX);

        // Invalidate the cursor first. If the process stops during cleanup,
        // the next synchronization pass will safely restart the volume scan.
        {
            let write = self.db.begin_write().map_err(db_error)?;
            {
                let mut cursors = write.open_table(UNIFIED_CHECKPOINTS).map_err(db_error)?;
                cursors.remove(volume_id.to_be_bytes().as_slice()).map_err(db_error)?;
            }
            write.commit().map_err(db_error)?;
        }

        // Delete indexed rows and all their secondary postings in bounded
        // transactions. A full-volume reset must not retain millions of
        // dirty B-tree pages in one write transaction.
        loop {
            let write = self.db.begin_write().map_err(db_error)?;
            let batch = {
                let mut entries = write.open_table(MIGRATED).map_err(db_error)?;
                let mut names = write.open_table(MIGRATED_NAMES).map_err(db_error)?;
                let mut grams = write.open_table(MIGRATED_GRAMS).map_err(db_error)?;
                let mut parents = write.open_table(UNIFIED_PARENTS).map_err(db_error)?;
                let batch = entries.range(lower.as_slice()..=upper.as_slice()).map_err(db_error)?
                    .take(BATCH_SIZE)
                    .map(|item| item.map(|(key, value)| (key.value().to_vec(), value.value().to_vec())).map_err(db_error))
                    .collect::<io::Result<Vec<_>>>()?;
                for (key, row) in &batch {
                    if key.len() != 24 {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid unified entry key"));
                    }
                    let frn = u128::from_be_bytes(key[8..].try_into().unwrap());
                    let entry = UnifiedEntry::decode(volume_id, frn, row)?;
                    let posting = |name: &str| {
                        let mut value = name.to_lowercase().into_bytes();
                        value.push(0);
                        value.extend_from_slice(key);
                        value
                    };
                    names.remove(posting(&entry.name).as_slice()).map_err(db_error)?;
                    for gram in Self::grams(&entry.name) {
                        grams.remove(posting(&gram).as_slice()).map_err(db_error)?;
                    }
                    let mut parent = Self::key128(volume_id, entry.parent_file_reference_number).to_vec();
                    parent.extend_from_slice(&frn.to_be_bytes());
                    parents.remove(parent.as_slice()).map_err(db_error)?;
                    entries.remove(key.as_slice()).map_err(db_error)?;
                }
                batch
            };
            if batch.is_empty() {
                drop(write);
                break;
            }
            write.commit().map_err(db_error)?;
        }

        // Tombstones and V4 allocation extents have no filename postings,
        // so they can be removed in their own small transactions.
        loop {
            let write = self.db.begin_write().map_err(db_error)?;
            let batch = {
                let mut table = write.open_table(UNIFIED_TOMBSTONES).map_err(db_error)?;
                let keys = table.range(lower.as_slice()..=upper.as_slice()).map_err(db_error)?
                    .take(BATCH_SIZE)
                    .map(|item| item.map(|(key, _)| key.value().to_vec()).map_err(db_error))
                    .collect::<io::Result<Vec<_>>>()?;
                for key in &keys { table.remove(key.as_slice()).map_err(db_error)?; }
                keys
            };
            if batch.is_empty() {
                drop(write);
                break;
            }
            write.commit().map_err(db_error)?;
        }

        loop {
            let write = self.db.begin_write().map_err(db_error)?;
            let batch = {
                let mut table = write.open_table(EXTENTS_128).map_err(db_error)?;
                let keys = table.range(lower.as_slice()..=upper.as_slice()).map_err(db_error)?
                    .take(BATCH_SIZE)
                    .map(|item| item.map(|(key, _)| key.value().to_vec()).map_err(db_error))
                    .collect::<io::Result<Vec<_>>>()?;
                for key in &keys { table.remove(key.as_slice()).map_err(db_error)?; }
                keys
            };
            if batch.is_empty() {
                drop(write);
                break;
            }
            write.commit().map_err(db_error)?;
        }
        Ok(())
    }

    /// Decide whether a saved USN cursor can be replayed safely.
    pub fn journal_state(&self, volume_id: u64, journal: UsnJournalInfo) -> io::Result<JournalState> {
        let Some(saved) = self.checkpoint(volume_id)? else {
            return Ok(JournalState::FullRescanRequired);
        };
        if !saved.mft_complete
            || saved.journal_id != journal.journal_id
            || saved.last_usn < journal.lowest_valid_usn.max(journal.first_usn)
            || saved.last_usn > journal.next_usn
        {
            return Ok(JournalState::FullRescanRequired);
        }
        if saved.last_usn == journal.next_usn {
            Ok(JournalState::Current)
        } else {
            Ok(JournalState::ReplayAvailable)
        }
    }

    /// Search by filename prefix or by a path/name substring.
    /// Filename-prefix queries use the secondary B-tree range. Queries that
    /// contain a path separator use a bounded-memory scan and resolve paths
    /// lazily from parent FRNs.
    pub fn search(&self, query: &str, limit: usize) -> io::Result<Vec<IndexedEntry>> {
        self.search_cancellable(query, limit, || false)
    }

    /// Abort a superseded query without returning a partial result.
    pub fn search_cancellable(&self, query: &str, limit: usize, cancelled: impl Fn() -> bool) -> io::Result<Vec<IndexedEntry>> {
        if query.trim().is_empty() { return Ok(Vec::new()); }
        self.search_filtered(query, limit, cancelled, |_| true)
    }

    pub fn search_filtered(&self, query: &str, limit: usize, cancelled: impl Fn() -> bool, accept: impl Fn(&UnifiedEntry) -> bool) -> io::Result<Vec<IndexedEntry>> {
        self.search_unified_cancellable(query, limit, &cancelled, &accept)?.into_iter().map(|(entry, path)| {
            Ok(IndexedEntry {
                volume_id: entry.volume_id,
                file_reference_number: entry.file_reference_number,
                parent_file_reference_number: entry.parent_file_reference_number,
                usn: entry.usn, reason: entry.reason, file_attributes: entry.file_attributes,
                name: entry.name, path,
            })
        }).collect()
    }


}

fn db_error(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::Other, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_path() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("rustsearch-redb-{}-{}.db", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()))
    }

    #[test]
    fn open_with_progress_reports_database_stages() {
        let path = temp_path();
        let _ = fs::remove_file(&path);
        let mut stages = Vec::new();
        let index = IndexStore::open_with_progress(&path, |stage, done, total| {
            stages.push((stage.to_owned(), done, total));
        }).unwrap();
        assert_eq!(index.entry_count().unwrap(), 0);
        assert!(stages.iter().any(|(stage, _, _)| stage == "Opening database"));
        assert!(stages.iter().any(|(stage, _, _)| stage == "Verifying existing index"));
        assert!(stages.iter().any(|(stage, done, total)| stage == "Index ready" && done == total));
        drop(index);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn updates_are_persistent_and_deduplicated() {
        let path = temp_path();
        let _ = fs::remove_file(&path);
        {
            let index = IndexStore::open(&path).unwrap();
            let record = UsnRecordV2 { file_reference_number: 10,
                parent_file_reference_number: 2, usn: 100, timestamp: 0,
                reason: 0x100, file_attributes: 0x80, file_name: "Report.txt".into() };
            index.apply_usn_page(7, &[record.clone()], IndexCheckpoint {
                journal_id: 44, last_usn: 100, next_file_reference_number: 0, mft_complete: true }).unwrap();
            let renamed = UsnRecordV2 { usn: 101, reason: RENAME_NEW_NAME,
                file_name: "Renamed.txt".into(), ..record };
            index.apply_usn_page(7, &[renamed], IndexCheckpoint {
                journal_id: 44, last_usn: 101, next_file_reference_number: 0, mft_complete: true }).unwrap();
            assert!(index.search("report", 10).unwrap().is_empty());
            assert_eq!(index.search("renamed", 10).unwrap().len(), 1);
            assert_eq!(index.checkpoint(7).unwrap().unwrap().last_usn, 101);
        }
        {
            let reopened = IndexStore::open(&path).unwrap();
            assert_eq!(reopened.search("renamed", 10).unwrap().len(), 1);
        }
        let _ = fs::remove_file(path);
    }

    #[test]
    fn path_query_matches_parent_directory_components() {
        let path = temp_path();
        let _ = fs::remove_file(&path);
        let index = IndexStore::open(&path).unwrap();
        let directory = UsnRecordV2 {
            file_reference_number: 2,
            parent_file_reference_number: 2,
            usn: 1,
            timestamp: 0,
            reason: 0x100,
            file_attributes: 0x10,
            file_name: "Users".into(),
        };
        let subdirectory = UsnRecordV2 {
            file_reference_number: 3,
            parent_file_reference_number: 2,
            usn: 2,
            timestamp: 0,
            reason: 0x100,
            file_attributes: 0x10,
            file_name: "Documents".into(),
        };
        let file = UsnRecordV2 {
            file_reference_number: 4,
            parent_file_reference_number: 3,
            usn: 3,
            timestamp: 0,
            reason: 0x100,
            file_attributes: 0,
            file_name: "Report.pdf".into(),
        };
        index.apply_usn_page(9, &[directory, subdirectory, file], IndexCheckpoint::default()).unwrap();
        let results = index.search("path:users/documents", 10).unwrap();
        assert_eq!(results.len(), 2);
        assert!(results.iter().any(|entry| entry.name == "Documents" && entry.path == "Users\\Documents"));
        assert!(results.iter().any(|entry| entry.name == "Report.pdf" && entry.path == "Users\\Documents\\Report.pdf"));
        let absolute = index.search(r"path:C:\Users\Documents", 10).unwrap();
        assert_eq!(absolute.len(), 2);
        let rooted = index.search(r"path:\Users\Documents", 10).unwrap();
        assert_eq!(rooted.len(), 2);
        drop(index);
        let _ = fs::remove_file(path);
    }


    #[test]
    fn search_keeps_name_results_but_never_returns_an_incomplete_path() {
        let path = temp_path();
        let _ = fs::remove_file(&path);
        let index = IndexStore::open(&path).unwrap();
        let orphan = UsnRecordV2 {
            file_reference_number: 50, parent_file_reference_number: 999,
            usn: 1, timestamp: 0, reason: 0x100, file_attributes: 0,
            file_name: "orphan.txt".into(),
        };
        index.apply_usn_page(31, &[orphan], IndexCheckpoint::default()).unwrap();
        let name_results = index.search("orphan", 10).unwrap();
        assert_eq!(name_results.len(), 1);
        assert!(name_results[0].path.is_empty());
        assert!(index.search(r"path:orphan.txt", 10).unwrap().is_empty());
        drop(index);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn filter_only_search_scans_entries_without_a_text_query() {
        let path = temp_path();
        let _ = fs::remove_file(&path);
        let index = IndexStore::open(&path).unwrap();
        let records = [
            UsnRecordV2 { file_reference_number: 10, parent_file_reference_number: 2,
                usn: 1, timestamp: 0, reason: 0x100, file_attributes: 0,
                file_name: "one.pdf".into() },
            UsnRecordV2 { file_reference_number: 11, parent_file_reference_number: 2,
                usn: 2, timestamp: 0, reason: 0x100, file_attributes: 0,
                file_name: "two.txt".into() },
            UsnRecordV2 { file_reference_number: 12, parent_file_reference_number: 2,
                usn: 3, timestamp: 0, reason: 0x100, file_attributes: 0x10,
                file_name: "Documents".into() },
        ];
        index.apply_usn_page(21, &records, IndexCheckpoint::default()).unwrap();
        let pdf_only = index.search_filtered("", 10, || false, |entry| {
            entry.file_attributes & 0x10 == 0 && entry.name.to_ascii_lowercase().ends_with(".pdf")
        }).unwrap();
        assert_eq!(pdf_only.len(), 1);
        assert_eq!(pdf_only[0].name, "one.pdf");
        drop(index);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn clear_volume_removes_only_the_selected_volume() {
        let path = temp_path();
        let _ = fs::remove_file(&path);
        let index = IndexStore::open(&path).unwrap();
        let first = UsnRecordV2 {
            file_reference_number: 10, parent_file_reference_number: 2,
            usn: 1, timestamp: 0, reason: 0x100, file_attributes: 0,
            file_name: "volume-one.txt".into(),
        };
        let second = UsnRecordV2 {
            file_reference_number: 20, parent_file_reference_number: 2,
            usn: 2, timestamp: 0, reason: 0x100, file_attributes: 0,
            file_name: "volume-two.txt".into(),
        };
        index.apply_usn_page(1, &[first], IndexCheckpoint {
            journal_id: 1, last_usn: 1, next_file_reference_number: 0, mft_complete: true,
        }).unwrap();
        index.apply_usn_page(2, &[second], IndexCheckpoint {
            journal_id: 2, last_usn: 2, next_file_reference_number: 0, mft_complete: true,
        }).unwrap();
        index.clear_volume(1).unwrap();
        let remaining = index.search("volume", 10).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].volume_id, 2);
        assert!(index.checkpoint(1).unwrap().is_none());
        assert_eq!(index.checkpoint(2).unwrap().unwrap().last_usn, 2);
        drop(index);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn v3_records_keep_full_128_bit_identifiers() {
        let path = temp_path();
        let _ = fs::remove_file(&path);
        let index = IndexStore::open(&path).unwrap();
        let frn = 0x112233445566778899aabbccddeeff00u128;
        let record = UsnRecordV3 {
            file_reference_number: frn,
            parent_file_reference_number: 7,
            usn: 10,
            timestamp: 0,
            reason: 0x100,
            file_attributes: 0,
            file_name: "LargeVolume.txt".into(),
        };
        index.apply_v3_records(12, &[record]).unwrap();
        let read = index.db.begin_read().unwrap();
        let table = read.open_table(MIGRATED).unwrap();
        let key = IndexStore::key128(12, frn);
        assert!(table.get(key.as_slice()).unwrap().is_some());
        let results = index.search("LargeVolume", 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].file_reference_number, frn);
        drop(table);
        drop(read);
        drop(index);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn v4_extent_updates_are_separate_from_filename_entries() {
        let path = temp_path();
        let _ = fs::remove_file(&path);
        let index = IndexStore::open(&path).unwrap();
        let record = UsnRecordV4 {
            file_reference_number: 99,
            parent_file_reference_number: 2,
            usn: 11,
            reason: 0x800,
            source_info: 0,
            remaining_extents: 0,
            extents: vec![crate::UsnExtent { offset: 4096, length: 512 }],
        };
        index.apply_v4_extents(12, &[record]).unwrap();
        let read = index.db.begin_read().unwrap();
        let table = read.open_table(EXTENTS_128).unwrap();
        assert!(table.get(IndexStore::key128(12, 99).as_slice()).unwrap().is_some());
        drop(table);
        drop(read);
        drop(index);
        let _ = fs::remove_file(path);
    }


    #[test]
    #[ignore = "manual stress benchmark; creates one million synthetic 128-bit FRN records"]
    fn benchmark_one_million_v3_records_in_bounded_batches() {
        let path = temp_path();
        let _ = fs::remove_file(&path);
        let index = IndexStore::open(&path).unwrap();
        let started = std::time::Instant::now();
        const TOTAL: u128 = 1_000_000;
        const BATCH: u128 = 10_000;
        for batch in 0..(TOTAL / BATCH) {
            let records: Vec<UsnRecordV3> = (0..BATCH).map(|offset| {
                let id = batch * BATCH + offset + 1;
                UsnRecordV3 {
                    file_reference_number: (0x1234u128 << 96) | id,
                    parent_file_reference_number: 1,
                    usn: id as i64,
                    timestamp: 0,
                    reason: 0x100,
                    file_attributes: 0,
                    file_name: format!("synthetic-{id:07}.dat"),
                }
            }).collect();
            index.apply_v3_records(77, &records).unwrap();
        }
        let elapsed = started.elapsed();
        eprintln!("Indexed {TOTAL} synthetic records in {elapsed:?}");
        drop(index);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn contains_query_finds_middle_of_filename() {
        let path = temp_path();
        let _ = fs::remove_file(&path);
        let index = IndexStore::open(&path).unwrap();
        let record = UsnRecordV2 {
            file_reference_number: 500,
            parent_file_reference_number: 2,
            usn: 7,
            timestamp: 0,
            reason: 0x100,
            file_attributes: 0,
            file_name: "AnnualReport2026.pdf".into(),
        };
        index.apply_usn_page(12, &[record], IndexCheckpoint::default()).unwrap();
        let results = index.search("contains:report", 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "AnnualReport2026.pdf");
        drop(index);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn delete_removes_primary_and_secondary_rows() {
        let path = temp_path();
        let _ = fs::remove_file(&path);
        let index = IndexStore::open(&path).unwrap();
        let record = UsnRecordV2 { file_reference_number: 99,
            parent_file_reference_number: 2, usn: 1, timestamp: 0,
            reason: 0x100, file_attributes: 0, file_name: "remove-me.txt".into() };
        index.apply_usn_page(1, &[record.clone()], IndexCheckpoint::default()).unwrap();
        let deleted = UsnRecordV2 { reason: FILE_DELETE, usn: 2, ..record };
        index.apply_usn_page(1, &[deleted], IndexCheckpoint::default()).unwrap();
        assert!(index.search("remove", 5).unwrap().is_empty());
        drop(index);
        let _ = fs::remove_file(path);
    }
}

