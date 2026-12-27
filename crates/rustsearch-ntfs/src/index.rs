//! Append-only, compact on-disk metadata index.
//!
//! The writer deliberately does not retain the complete index in memory.
//! Callers can stream MFT/USN records directly into this file and persist
//! enumeration checkpoints in its fixed-size header.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::UsnRecordV2;

const MAGIC: &[u8; 8] = b"RUSTIDX\0";
const VERSION: u32 = 1;
const HEADER_SIZE: u64 = 40;
const MAX_NAME_BYTES: usize = u16::MAX as usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexCheckpoint {
    pub journal_id: u64,
    pub last_usn: i64,
    pub next_file_reference_number: u64,
}

pub struct IndexWriter {
    file: File,
    checkpoint: IndexCheckpoint,
    records_written: u64,
}

impl IndexWriter {
    pub fn create(path: impl AsRef<Path>, journal_id: u64) -> io::Result<Self> {
        let mut file = OpenOptions::new().create_new(true).read(true).write(true).open(path)?;
        file.write_all(MAGIC)?;
        file.write_all(&VERSION.to_le_bytes())?;
        file.write_all(&0u32.to_le_bytes())?;
        file.write_all(&journal_id.to_le_bytes())?;
        file.write_all(&0i64.to_le_bytes())?;
        file.write_all(&0u64.to_le_bytes())?;
        file.flush()?;

        Ok(Self {
            file,
            checkpoint: IndexCheckpoint {
                journal_id,
                last_usn: 0,
                next_file_reference_number: 0,
            },
            records_written: 0,
        })
    }

    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let mut file = OpenOptions::new().read(true).write(true).open(path)?;
        let mut header = [0u8; HEADER_SIZE as usize];
        file.read_exact(&mut header)?;
        if &header[0..8] != MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid RustSearch index signature"));
        }
        let version = u32::from_le_bytes(header[8..12].try_into().expect("fixed header range"));
        if version != VERSION {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "unsupported RustSearch index version"));
        }
        let checkpoint = IndexCheckpoint {
            journal_id: u64::from_le_bytes(header[16..24].try_into().expect("fixed header range")),
            last_usn: i64::from_le_bytes(header[24..32].try_into().expect("fixed header range")),
            next_file_reference_number: u64::from_le_bytes(header[32..40].try_into().expect("fixed header range")),
        };
        file.seek(SeekFrom::End(0))?;

        Ok(Self { file, checkpoint, records_written: 0 })
    }

    pub fn append(&mut self, record: &UsnRecordV2) -> io::Result<()> {
        let name: Vec<u16> = record.file_name.encode_utf16().collect();
        let name_bytes = name.len().checked_mul(2)
            .filter(|length| *length <= MAX_NAME_BYTES)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "filename is too long for index format"))?;
        let record_len = 4usize + 8 + 8 + 8 + 8 + 4 + 4 + 2 + name_bytes;
        let record_len_u32 = u32::try_from(record_len)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "index record is too large"))?;

        self.file.write_all(&record_len_u32.to_le_bytes())?;
        self.file.write_all(&record.file_reference_number.to_le_bytes())?;
        self.file.write_all(&record.parent_file_reference_number.to_le_bytes())?;
        self.file.write_all(&record.usn.to_le_bytes())?;
        self.file.write_all(&record.timestamp.to_le_bytes())?;
        self.file.write_all(&record.reason.to_le_bytes())?;
        self.file.write_all(&record.file_attributes.to_le_bytes())?;
        self.file.write_all(&(name_bytes as u16).to_le_bytes())?;
        for unit in name {
            self.file.write_all(&unit.to_le_bytes())?;
        }
        self.records_written = self.records_written.saturating_add(1);
        Ok(())
    }

    /// Update the resumable MFT/USN cursor in the fixed-size index header.
    pub fn set_checkpoint(&mut self, checkpoint: IndexCheckpoint) -> io::Result<()> {
        let end = self.file.seek(SeekFrom::End(0))?;
        self.file.seek(SeekFrom::Start(16))?;
        self.file.write_all(&checkpoint.journal_id.to_le_bytes())?;
        self.file.write_all(&checkpoint.last_usn.to_le_bytes())?;
        self.file.write_all(&checkpoint.next_file_reference_number.to_le_bytes())?;
        self.file.seek(SeekFrom::Start(end))?;
        self.checkpoint = checkpoint;
        Ok(())
    }

    pub fn checkpoint(&self) -> IndexCheckpoint { self.checkpoint }
    pub fn records_written(&self) -> u64 { self.records_written }

    /// Flush userspace buffers and request that the OS commit file data.
    pub fn sync(&mut self) -> io::Result<()> {
        self.file.flush()?;
        self.file.sync_data()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_path() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("rustsearch-index-{}.bin", std::process::id()))
    }

    #[test]
    fn writes_and_reopens_checkpointed_index() {
        let path = temp_path();
        let _ = fs::remove_file(&path);
        let mut index = IndexWriter::create(&path, 77).unwrap();
        index.set_checkpoint(IndexCheckpoint {
            journal_id: 77,
            last_usn: 1234,
            next_file_reference_number: 5678,
        }).unwrap();
        index.append(&UsnRecordV2 {
            file_reference_number: 1,
            parent_file_reference_number: 5,
            usn: 1234,
            timestamp: 0,
            reason: 1,
            file_attributes: 0x80,
            file_name: "Тест.txt".into(),
        }).unwrap();
        index.sync().unwrap();
        drop(index);

        let reopened = IndexWriter::open(&path).unwrap();
        assert_eq!(reopened.checkpoint().last_usn, 1234);
        assert_eq!(reopened.checkpoint().next_file_reference_number, 5678);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn rejects_invalid_index_signature() {
        let path = temp_path();
        let _ = fs::remove_file(&path);
        fs::write(&path, b"not-index").unwrap();
        assert!(IndexWriter::open(&path).is_err());
        let _ = fs::remove_file(path);
    }
}
