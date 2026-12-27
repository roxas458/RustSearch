//! Transactional disk-backed index.
//!
//! The redb B-tree keeps authoritative metadata on disk. A compact secondary
//! name table supports prefix searches without loading the complete catalogue
//! into RAM. Each USN page is applied atomically with its checkpoint.

use std::io;
use std::path::Path;
use redb::{Database, ReadableTable, TableDefinition};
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
    pub file_reference_number: u64,
    pub parent_file_reference_number: u64,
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
        let db = Database::create(path).map_err(db_error)?;
        let write = db.begin_write().map_err(db_error)?;
        {
            write.open_table(ENTRIES).map_err(db_error)?;
            write.open_table(NAMES).map_err(db_error)?;
            write.open_table(NGRAMS).map_err(db_error)?;
            write.open_table(PATH_COMPONENTS).map_err(db_error)?;
            write.open_table(CHECKPOINTS).map_err(db_error)?;
            write.open_table(ENTRIES_128).map_err(db_error)?;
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
        Ok(Self { db })
    }

    /// Prepare a shadow snapshot on first startup. The legacy runtime remains
    /// authoritative until all read/write/reset operations can switch together.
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

    fn key(volume_id: u64, frn: u64) -> [u8; 16] {
        let mut key = [0u8; 16];
        key[..8].copy_from_slice(&volume_id.to_be_bytes());
        key[8..].copy_from_slice(&frn.to_be_bytes());
        key
    }

    fn grams(name: &str) -> Vec<String> {
        let chars: Vec<char> = name.to_lowercase().chars().collect();
        if chars.len() < 3 { return Vec::new(); }
        chars.windows(3).map(|w| w.iter().collect())
            .collect::<std::collections::BTreeSet<_>>().into_iter().collect()
    }

    fn component_key(component: &str, volume_id: u64, frn: u64) -> Vec<u8> {
        let mut key = component.to_lowercase().into_bytes();
        key.push(0);
        key.extend_from_slice(&Self::key(volume_id, frn));
        key
    }

    fn gram_key(gram: &str, volume_id: u64, frn: u64) -> Vec<u8> {
        let mut key = gram.as_bytes().to_vec();
        key.push(0);
        key.extend_from_slice(&Self::key(volume_id, frn));
        key
    }

    fn name_key(name: &str, volume_id: u64, frn: u64) -> Vec<u8> {
        let mut key = name.to_lowercase().into_bytes();
        key.push(0);
        key.extend_from_slice(&Self::key(volume_id, frn));
        key
    }

    fn encode(entry: &IndexedEntry) -> io::Result<Vec<u8>> {
        let name = entry.name.as_bytes();
        let name_len = u32::try_from(name.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "filename too long"))?;
        let mut bytes = Vec::with_capacity(28 + name.len());
        bytes.extend_from_slice(&entry.parent_file_reference_number.to_le_bytes());
        bytes.extend_from_slice(&entry.usn.to_le_bytes());
        bytes.extend_from_slice(&entry.reason.to_le_bytes());
        bytes.extend_from_slice(&entry.file_attributes.to_le_bytes());
        bytes.extend_from_slice(&name_len.to_le_bytes());
        bytes.extend_from_slice(name);
        Ok(bytes)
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
        Ok(IndexedEntry { volume_id, file_reference_number: frn,
            parent_file_reference_number, usn, reason, file_attributes, path: name.clone(), name })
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
        let write = self.db.begin_write().map_err(db_error)?;
        let mut count = 0u64;
        {
            let legacy = write.open_table(ENTRIES).map_err(db_error)?;
            let mut target = write.open_table(MIGRATED).map_err(db_error)?;
            let mut names = write.open_table(MIGRATED_NAMES).map_err(db_error)?;
            let mut grams = write.open_table(MIGRATED_GRAMS).map_err(db_error)?;
            let mut parents = write.open_table(UNIFIED_PARENTS).map_err(db_error)?;
            let mut schema = write.open_table(SCHEMA).map_err(db_error)?;
            // A shadow snapshot is prepared only once; it is not the live index.
            if schema.get("legacy_snapshot_version").map_err(db_error)?.is_some() {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "migration snapshot already exists"));
            }
            for item in legacy.iter().map_err(db_error)? {
                let (key, value) = item.map_err(db_error)?;
                let k = key.value();
                if k.len() != 16 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid legacy key"));
                }
                let volume = u64::from_be_bytes(k[..8].try_into().unwrap());
                let frn = u64::from_be_bytes(k[8..].try_into().unwrap());
                let entry = Self::decode(volume, frn, value.value())?;
                let new_key = Self::key128(volume, u128::from(frn));
                let mut row = Vec::with_capacity(value.value().len() + 8);
                row.extend_from_slice(&u128::from(entry.parent_file_reference_number).to_le_bytes());
                row.extend_from_slice(&value.value()[8..]);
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
                let stored = target.get(new_key.as_slice()).map_err(db_error)?
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing migrated row"))?;
                if stored.value() != row.as_slice() {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "migration row mismatch"));
                }
                count += 1;
            }
            if target.len().map_err(db_error)? != count || names.len().map_err(db_error)? != count {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "migration count mismatch"));
            }
            let legacy_cursors = write.open_table(CHECKPOINTS).map_err(db_error)?;
            let mut unified_cursors = write.open_table(UNIFIED_CHECKPOINTS).map_err(db_error)?;
            for item in legacy_cursors.iter().map_err(db_error)? {
                let (key, value) = item.map_err(db_error)?;
                if key.value().len() != 8 || value.value().len() != 25 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid legacy journal cursor"));
                }
                unified_cursors.insert(key.value(), value.value()).map_err(db_error)?;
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
        self.apply_unified_batch(records, None)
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
        self.apply_unified_batch(records, Some((volume_id, checkpoint)))
    }

    fn apply_unified_batch(&self, records: &[UnifiedEntry], checkpoint: Option<(u64, IndexCheckpoint)>) -> io::Result<()> {
        let write = self.db.begin_write().map_err(db_error)?;
        {
            let mut entries = write.open_table(MIGRATED).map_err(db_error)?;
            let mut names = write.open_table(MIGRATED_NAMES).map_err(db_error)?;
            let mut grams = write.open_table(MIGRATED_GRAMS).map_err(db_error)?;
            let mut parents = write.open_table(UNIFIED_PARENTS).map_err(db_error)?;
            let mut tombstones = write.open_table(UNIFIED_TOMBSTONES).map_err(db_error)?;
            for entry in records {
                let key = Self::key128(entry.volume_id, entry.file_reference_number);
                if tombstones.get(key.as_slice()).map_err(db_error)?.is_some_and(|v| v.value() >= entry.usn) {
                    continue;
                }
                let old = entries.get(key.as_slice()).map_err(db_error)?
                    .map(|v| UnifiedEntry::decode(entry.volume_id, entry.file_reference_number, v.value())).transpose()?;
                if old.as_ref().is_some_and(|v| v.usn >= entry.usn) { continue; }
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
                if let Some(old) = old {
                    names.remove(posting(&old.name).as_slice()).map_err(db_error)?;
                    for gram in Self::grams(&old.name) {
                        grams.remove(posting(&gram).as_slice()).map_err(db_error)?;
                    }
                    parents.remove(parent_key(old.parent_file_reference_number).as_slice()).map_err(db_error)?;
                }
                if entry.reason & FILE_DELETE != 0 {
                    entries.remove(key.as_slice()).map_err(db_error)?;
                    tombstones.insert(key.as_slice(), entry.usn).map_err(db_error)?;
                } else {
                    let row = entry.encode()?;
                    entries.insert(key.as_slice(), row.as_slice()).map_err(db_error)?;
                    names.insert(posting(&entry.name).as_slice(), &[][..]).map_err(db_error)?;
                    for gram in Self::grams(&entry.name) {
                        grams.insert(posting(&gram).as_slice(), &[][..]).map_err(db_error)?;
                    }
                    parents.insert(parent_key(entry.parent_file_reference_number).as_slice(), &[][..]).map_err(db_error)?;
                    tombstones.remove(key.as_slice()).map_err(db_error)?;
                }
            }
        }
        if let Some((volume_id, checkpoint)) = checkpoint {
            let mut cursors = write.open_table(UNIFIED_CHECKPOINTS).map_err(db_error)?;
            let key = volume_id.to_be_bytes();
            if let Some(previous) = cursors.get(key.as_slice()).map_err(db_error)? {
                let p = previous.value();
                if p.len() != 25 || u64::from_le_bytes(p[..8].try_into().unwrap()) != checkpoint.journal_id
                    || i64::from_le_bytes(p[8..16].try_into().unwrap()) > checkpoint.last_usn {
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

    /// Search the staging index without truncating file identifiers.
    pub fn search_unified(&self, query: &str, limit: usize) -> io::Result<Vec<(UnifiedEntry, String)>> {
        let query = query.trim().replace('/', "\\").to_lowercase();
        if query.is_empty() || limit == 0 { return Ok(Vec::new()); }
        let read = self.db.begin_read().map_err(db_error)?;
        let entries = read.open_table(MIGRATED).map_err(db_error)?;
        let names = read.open_table(MIGRATED_NAMES).map_err(db_error)?;
        let mut results = Vec::with_capacity(limit.min(256));
        let (mode, needle) = if let Some(q) = query.strip_prefix("contains:") { (1, q) }
            else if let Some(q) = query.strip_prefix("path:") { (2, q) }
            else if let Some(q) = query.strip_prefix("name:") { (0, q) }
            else if query.contains('\\') { (2, query.as_str()) }
            else { (0, query.as_str()) };
        if needle.is_empty() { return Ok(results); }
        let grams = read.open_table(MIGRATED_GRAMS).map_err(db_error)?;
        let query_grams = Self::grams(needle);
        let mut upper = needle.as_bytes().to_vec();
        upper.push(255);
        let mut gram_prefix = Vec::new();
        let mut gram_upper = Vec::new();
        if mode == 1 && !query_grams.is_empty() {
            gram_prefix.extend_from_slice(query_grams[0].as_bytes());
            gram_prefix.push(0);
            gram_upper.extend_from_slice(query_grams[0].as_bytes());
            gram_upper.push(1);
        }
        let mut candidates = if mode == 0 {
            names.range(needle.as_bytes()..upper.as_slice()).map_err(db_error)?
        } else if !gram_prefix.is_empty() {
            grams.range(gram_prefix.as_slice()..gram_upper.as_slice()).map_err(db_error)?
        } else {
            names.iter().map_err(db_error)?
        };
        for item in &mut candidates {
            let (posting, _) = item.map_err(db_error)?;
            let p = posting.value();
            if p.len() < 25 { return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid unified posting")); }
            let key = &p[p.len()-24..];
            let volume = u64::from_be_bytes(key[..8].try_into().unwrap());
            let frn = u128::from_be_bytes(key[8..].try_into().unwrap());
            let row = entries.get(key).map_err(db_error)?
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "dangling unified posting"))?;
            let entry = UnifiedEntry::decode(volume, frn, row.value())?;
            if mode == 1 && !entry.name.to_lowercase().contains(needle) { continue; }
            let mut parts = vec![entry.name.clone()];
            let mut visited = std::collections::HashSet::new();
            visited.insert(frn);
            let mut parent = entry.parent_file_reference_number;
            while visited.insert(parent) {
                let key = Self::key128(volume, parent);
                let Some(row) = entries.get(key.as_slice()).map_err(db_error)? else { break; };
                let ancestor = UnifiedEntry::decode(volume, parent, row.value())?;
                if !ancestor.name.is_empty() && ancestor.parent_file_reference_number != parent {
                    parts.push(ancestor.name);
                }
                parent = ancestor.parent_file_reference_number;
            }
            parts.reverse();
            let path = parts.join("\\");
            if mode == 2 && !path.to_lowercase().contains(needle) { continue; }
            results.push((entry, path));
            if results.len() >= limit { break; }
        }
        Ok(results)
    }

    /// Verify the shadow snapshot against the current legacy source.
    /// A changed source invalidates the snapshot; this does not activate it.
    pub fn validate_legacy_migration(&self) -> io::Result<u64> {
        let read = self.db.begin_read().map_err(db_error)?;
        let schema = read.open_table(SCHEMA).map_err(db_error)?;
        let expected = schema.get("legacy_snapshot_count").map_err(db_error)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "migration snapshot missing"))?.value();
        let legacy = read.open_table(ENTRIES).map_err(db_error)?;
        let target = read.open_table(MIGRATED).map_err(db_error)?;
        let names = read.open_table(MIGRATED_NAMES).map_err(db_error)?;
        let grams = read.open_table(MIGRATED_GRAMS).map_err(db_error)?;
        if legacy.len().map_err(db_error)? != expected || target.len().map_err(db_error)? != expected || names.len().map_err(db_error)? != expected {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "migration count mismatch"));
        }
        let mut gram_count = 0u64;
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
        }
        if grams.len().map_err(db_error)? != gram_count {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected gram postings"));
        }
        Ok(expected)
    }

    /// Store V3 records in a separate 128-bit namespace while the legacy V2
    /// database remains readable. This avoids truncating file identifiers.
    pub fn apply_v3_records(&self, volume_id: u64, records: &[UsnRecordV3]) -> io::Result<()> {
        let write = self.db.begin_write().map_err(db_error)?;
        {
            let mut entries = write.open_table(ENTRIES_128).map_err(db_error)?;
            for record in records {
                let key = Self::key128(volume_id, record.file_reference_number);
                if let Some(old) = entries.get(key.as_slice()).map_err(db_error)? {
                    let old_bytes = old.value();
                    if old_bytes.len() < 24 {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated V3 index row"));
                    }
                    let old_usn = i64::from_le_bytes(old_bytes[16..24].try_into().unwrap());
                    if record.usn <= old_usn { continue; }
                }
                let name = record.file_name.as_bytes();
                let mut value = Vec::with_capacity(48 + name.len());
                value.extend_from_slice(&record.parent_file_reference_number.to_le_bytes());
                value.extend_from_slice(&record.usn.to_le_bytes());
                value.extend_from_slice(&record.timestamp.to_le_bytes());
                value.extend_from_slice(&record.reason.to_le_bytes());
                value.extend_from_slice(&record.file_attributes.to_le_bytes());
                value.extend_from_slice(&(name.len() as u32).to_le_bytes());
                value.extend_from_slice(name);
                entries.insert(key.as_slice(), value.as_slice()).map_err(db_error)?;
            }
        }
        write.commit().map_err(db_error)?;
        Ok(())
    }

    /// Persist V4 extent-change records separately: V4 carries no filename and
    /// must not be interpreted as a create/rename event.
    pub fn apply_v4_extents(&self, volume_id: u64, records: &[UsnRecordV4]) -> io::Result<()> {
        let write = self.db.begin_write().map_err(db_error)?;
        {
            let mut extents = write.open_table(EXTENTS_128).map_err(db_error)?;
            for record in records {
                let key = Self::key128(volume_id, record.file_reference_number);
                if let Some(old) = extents.get(key.as_slice()).map_err(db_error)? {
                    let old_bytes = old.value();
                    if old_bytes.len() < 24 {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated V4 extent row"));
                    }
                    let old_usn = i64::from_le_bytes(old_bytes[16..24].try_into().unwrap());
                    if record.usn <= old_usn { continue; }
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
                extents.insert(key.as_slice(), value.as_slice()).map_err(db_error)?;
            }
        }
        write.commit().map_err(db_error)?;
        Ok(())
    }

    /// Atomically apply changes and persist the cursor. FRNs are volume-scoped.
    pub fn apply_usn_page(&self, volume_id: u64, records: &[UsnRecordV2],
        checkpoint: IndexCheckpoint) -> io::Result<()> {
        let write = self.db.begin_write().map_err(db_error)?;
        {
            let mut entries = write.open_table(ENTRIES).map_err(db_error)?;
            let mut names = write.open_table(NAMES).map_err(db_error)?;
            let mut ngrams = write.open_table(NGRAMS).map_err(db_error)?;
            let mut path_components = write.open_table(PATH_COMPONENTS).map_err(db_error)?;
            let mut checkpoints = write.open_table(CHECKPOINTS).map_err(db_error)?;
            for record in records {
                // Ignore duplicate or out-of-order journal events. The checkpoint
                // and entries advance atomically, so replayed USNs cannot roll data back.
                let key = Self::key(volume_id, record.file_reference_number);
                if let Some(existing) = entries.get(key.as_slice()).map_err(db_error)? {
                    let current = Self::decode(volume_id, record.file_reference_number, existing.value())?;
                    if record.usn <= current.usn { continue; }
                }
                // Keep the old row until the paired NEW_NAME record arrives.
                if record.reason & RENAME_OLD_NAME != 0
                    && record.reason & RENAME_NEW_NAME == 0
                    && record.reason & FILE_DELETE == 0 { continue; }

                if let Some(old) = entries.get(key.as_slice()).map_err(db_error)? {
                    let old_entry = Self::decode(volume_id, record.file_reference_number, old.value())?;
                    let old_name_key = Self::name_key(&old_entry.name, volume_id, record.file_reference_number);
                    names.remove(old_name_key.as_slice()).map_err(db_error)?;
                    let old_component_key = Self::component_key(&old_entry.name, volume_id, record.file_reference_number);
                    path_components.remove(old_component_key.as_slice()).map_err(db_error)?;
                    for gram in Self::grams(&old_entry.name) {
                        let gram_key = Self::gram_key(&gram, volume_id, record.file_reference_number);
                        ngrams.remove(gram_key.as_slice()).map_err(db_error)?;
                    }
                }
                if record.reason & FILE_DELETE != 0 {
                    entries.remove(key.as_slice()).map_err(db_error)?;
                    continue;
                }

                let entry = IndexedEntry {
                    volume_id, file_reference_number: record.file_reference_number,
                    parent_file_reference_number: record.parent_file_reference_number,
                    usn: record.usn, reason: record.reason,
                    file_attributes: record.file_attributes, name: record.file_name.clone(), path: String::new(),
                };
                let encoded = Self::encode(&entry)?;
                let name_key = Self::name_key(&entry.name, volume_id, entry.file_reference_number);
                entries.insert(key.as_slice(), encoded.as_slice()).map_err(db_error)?;
                names.insert(name_key.as_slice(), &[][..]).map_err(db_error)?;
                let component_key = Self::component_key(&entry.name, volume_id, entry.file_reference_number);
                path_components.insert(component_key.as_slice(), &[][..]).map_err(db_error)?;
                for gram in Self::grams(&entry.name) {
                    let gram_key = Self::gram_key(&gram, volume_id, entry.file_reference_number);
                    ngrams.insert(gram_key.as_slice(), &[][..]).map_err(db_error)?;
                }
            }
            let mut bytes = Vec::with_capacity(25);
            bytes.extend_from_slice(&checkpoint.journal_id.to_le_bytes());
            bytes.extend_from_slice(&checkpoint.last_usn.to_le_bytes());
            bytes.extend_from_slice(&checkpoint.next_file_reference_number.to_le_bytes());
            bytes.push(u8::from(checkpoint.mft_complete));
            checkpoints.insert(volume_id.to_be_bytes().as_slice(), bytes.as_slice()).map_err(db_error)?;
        }
        write.commit().map_err(db_error)?;
        Ok(())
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
        let read = self.db.begin_read().map_err(db_error)?;
        let table = read.open_table(CHECKPOINTS).map_err(db_error)?;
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

    /// Remove one volume's rows before a required full rebuild.
    pub fn clear_volume(&self, volume_id: u64) -> io::Result<()> {
        let write = self.db.begin_write().map_err(db_error)?;
        {
            let mut entries = write.open_table(ENTRIES).map_err(db_error)?;
            let mut names = write.open_table(NAMES).map_err(db_error)?;
            let mut ngrams = write.open_table(NGRAMS).map_err(db_error)?;
            let mut path_components = write.open_table(PATH_COMPONENTS).map_err(db_error)?;
            let mut checkpoints = write.open_table(CHECKPOINTS).map_err(db_error)?;
            let mut lower = volume_id.to_be_bytes().to_vec();
            lower.extend_from_slice(&0u64.to_be_bytes());
            let mut upper = volume_id.to_be_bytes().to_vec();
            upper.extend_from_slice(&u64::MAX.to_be_bytes());
            let mut remove = Vec::new();
            for item in entries.range(lower.as_slice()..=upper.as_slice()).map_err(db_error)? {
                let (key, value) = item.map_err(db_error)?;
                if key.value().len() != 16 { continue; }
                let frn = u64::from_be_bytes(key.value()[8..16].try_into().unwrap());
                let entry = Self::decode(volume_id, frn, value.value())?;
                remove.push((key.value().to_vec(), Self::name_key(&entry.name, volume_id, frn)));
            }
            for (entry_key, name_key) in remove {
                let frn = u64::from_be_bytes(entry_key[8..16].try_into().unwrap());
                if let Some(value) = entries.get(entry_key.as_slice()).map_err(db_error)? {
                    let old = Self::decode(volume_id, frn, value.value())?;
                    let component_key = Self::component_key(&old.name, volume_id, frn);
                    path_components.remove(component_key.as_slice()).map_err(db_error)?;
                    for gram in Self::grams(&old.name) {
                        let gram_key = Self::gram_key(&gram, volume_id, frn);
                        ngrams.remove(gram_key.as_slice()).map_err(db_error)?;
                    }
                }
                entries.remove(entry_key.as_slice()).map_err(db_error)?;
                names.remove(name_key.as_slice()).map_err(db_error)?;
            }
            checkpoints.remove(volume_id.to_be_bytes().as_slice()).map_err(db_error)?;
        }
        write.commit().map_err(db_error)?;
        Ok(())
    }

    /// Decide whether a saved USN cursor can be replayed safely.
    pub fn journal_state(&self, volume_id: u64, journal: UsnJournalInfo) -> io::Result<JournalState> {
        let Some(saved) = self.checkpoint(volume_id)? else {
            return Ok(JournalState::FullRescanRequired);
        };
        if !saved.mft_complete
            || saved.journal_id != journal.journal_id
            || saved.last_usn < journal.lowest_valid_usn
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
        let raw = query.trim().replace('/', "\\");
        let (mode, query) = if let Some(value) = raw.strip_prefix("path:") {
            ("path", value.to_lowercase())
        } else if let Some(value) = raw.strip_prefix("contains:") {
            ("contains", value.to_lowercase())
        } else if let Some(value) = raw.strip_prefix("name:") {
            ("prefix", value.to_lowercase())
        } else {
            (if raw.contains('\\') { "path" } else { "prefix" }, raw.to_lowercase())
        };
        if query.is_empty() || limit == 0 { return Ok(Vec::new()); }

        let read = self.db.begin_read().map_err(db_error)?;
        let names = read.open_table(NAMES).map_err(db_error)?;
        let ngrams = read.open_table(NGRAMS).map_err(db_error)?;
        let path_components = read.open_table(PATH_COMPONENTS).map_err(db_error)?;
        let entries = read.open_table(ENTRIES).map_err(db_error)?;
        let mut results = Vec::with_capacity(limit.min(256));

        let lower = query.as_bytes().to_vec();
        let mut upper = query.as_bytes().to_vec();
        upper.push(0xff);

        if mode == "prefix" {
            for item in names.range(lower.as_slice()..upper.as_slice()).map_err(db_error)? {
                let (name_key, _) = item.map_err(db_error)?;
                if let Some(entry) = Self::entry_from_name_key(&entries, name_key.value())? {
                    results.push(entry);
                    if results.len() >= limit { break; }
                }
            }
        } else if mode == "contains" && query.chars().count() >= 3 {
            if let Some(gram) = Self::grams(&query).first() {
                let mut lower_gram = gram.as_bytes().to_vec();
                lower_gram.push(0);
                let mut upper_gram = lower_gram.clone();
                upper_gram.push(0xff);
                for item in ngrams.range(lower_gram.as_slice()..upper_gram.as_slice()).map_err(db_error)? {
                    let (gram_key, _) = item.map_err(db_error)?;
                    if let Some(entry) = Self::entry_from_gram_key(&entries, gram_key.value())? {
                        if entry.name.to_lowercase().contains(&query) { results.push(entry); }
                        if results.len() >= limit { break; }
                    }
                }
            }
        } else {
            // Preserve complete substring semantics, including descendants.
            for item in names.iter().map_err(db_error)? {
                let (key, _) = item.map_err(db_error)?;
                if let Some(entry) = Self::entry_from_name_key(&entries, key.value())? {
                    let matched = if mode == "contains" {
                        entry.name.to_lowercase().contains(&query)
                    } else {
                        entry.path.to_lowercase().contains(&query)
                    };
                    if matched {
                        results.push(entry);
                        if results.len() >= limit { break; }
                    }
                }
            }
        }
        Ok(results)
    }

    fn entry_from_gram_key(
        entries: &redb::ReadOnlyTable<&[u8], &[u8]>,
        key: &[u8],
    ) -> io::Result<Option<IndexedEntry>> {
        Self::entry_from_name_key(entries, key)
    }

    fn entry_from_name_key(
        entries: &redb::ReadOnlyTable<&[u8], &[u8]>,
        key: &[u8],
    ) -> io::Result<Option<IndexedEntry>> {
        if key.len() < 17 { return Ok(None); }
        let split = key.len() - 16;
        let volume_id = u64::from_be_bytes(key[split..split + 8].try_into().unwrap());
        let frn = u64::from_be_bytes(key[split + 8..].try_into().unwrap());
        let entry_key = Self::key(volume_id, frn);
        let Some(value) = entries.get(entry_key.as_slice()).map_err(db_error)? else {
            return Ok(None);
        };
        let mut entry = Self::decode(volume_id, frn, value.value())?;
        let mut current = frn;
        let mut visited = std::collections::HashSet::new();
        let mut parts = Vec::new();
        for _ in 0..128 {
            if !visited.insert(current) { break; }
            let parent_key = Self::key(volume_id, current);
            let Some(parent_value) = entries.get(parent_key.as_slice()).map_err(db_error)? else { break; };
            let parent = Self::decode(volume_id, current, parent_value.value())?;
            if !parent.name.is_empty() && parent.parent_file_reference_number != current {
                parts.push(parent.name);
            }
            if parent.parent_file_reference_number == current { break; }
            current = parent.parent_file_reference_number;
        }
        parts.reverse();
        entry.path = parts.join("\\");
        Ok(Some(entry))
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
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "Report.pdf");
        assert_eq!(results[0].path, "Users\\Documents\\Report.pdf");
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
        let table = read.open_table(ENTRIES_128).unwrap();
        let key = IndexStore::key128(12, frn);
        assert!(table.get(key.as_slice()).unwrap().is_some());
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
