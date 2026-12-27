//! NTFS metadata backend. The record parser is platform-independent so its
//! bounds checks can be tested on every host. Native volume discovery, MFT
//! enumeration, and USN journal access are implemented in the Windows module.

use thiserror::Error;

const HEADER_SIZE: usize = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsnRecordV2 {
    pub file_reference_number: u64,
    pub parent_file_reference_number: u64,
    pub usn: i64,
    pub timestamp: i64,
    pub reason: u32,
    pub file_attributes: u32,
    pub file_name: String,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum UsnParseError {
    #[error("record is shorter than the USN_RECORD_V2 header")]
    HeaderTooSmall,
    #[error("record length is invalid")]
    InvalidRecordLength,
    #[error("record is not USN_RECORD_V2")]
    UnsupportedVersion,
    #[error("filename range is outside the record")]
    InvalidFileNameRange,
    #[error("filename contains invalid UTF-16")]
    InvalidUtf16,
}

pub fn parse_usn_record_v2(bytes: &[u8]) -> Result<UsnRecordV2, UsnParseError> {
    if bytes.len() < HEADER_SIZE {
        return Err(UsnParseError::HeaderTooSmall);
    }
    let record_length = read_u32(bytes, 0).ok_or(UsnParseError::HeaderTooSmall)? as usize;
    if record_length < HEADER_SIZE || record_length > bytes.len() {
        return Err(UsnParseError::InvalidRecordLength);
    }
    if read_u16(bytes, 4) != Some(2) {
        return Err(UsnParseError::UnsupportedVersion);
    }

    let name_length = read_u16(bytes, 56).ok_or(UsnParseError::HeaderTooSmall)? as usize;
    let name_offset = read_u16(bytes, 58).ok_or(UsnParseError::HeaderTooSmall)? as usize;
    let name_end = name_offset.checked_add(name_length).ok_or(UsnParseError::InvalidFileNameRange)?;
    if name_length % 2 != 0 || name_offset < HEADER_SIZE || name_end > record_length {
        return Err(UsnParseError::InvalidFileNameRange);
    }

    let utf16: Vec<u16> = bytes[name_offset..name_end]
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let file_name = String::from_utf16(&utf16).map_err(|_| UsnParseError::InvalidUtf16)?;

    Ok(UsnRecordV2 {
        file_reference_number: read_u64(bytes, 8).ok_or(UsnParseError::HeaderTooSmall)?,
        parent_file_reference_number: read_u64(bytes, 16).ok_or(UsnParseError::HeaderTooSmall)?,
        usn: read_i64(bytes, 24).ok_or(UsnParseError::HeaderTooSmall)?,
        timestamp: read_i64(bytes, 32).ok_or(UsnParseError::HeaderTooSmall)?,
        reason: read_u32(bytes, 40).ok_or(UsnParseError::HeaderTooSmall)?,
        file_attributes: read_u32(bytes, 52).ok_or(UsnParseError::HeaderTooSmall)?,
        file_name,
    })
}


#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsnRecordV3 {
    pub file_reference_number: u128,
    pub parent_file_reference_number: u128,
    pub usn: i64,
    pub timestamp: i64,
    pub reason: u32,
    pub file_attributes: u32,
    pub file_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsnRecordV4 {
    pub file_reference_number: u128,
    pub parent_file_reference_number: u128,
    pub usn: i64,
    pub reason: u32,
    pub source_info: u32,
    pub remaining_extents: u32,
    pub extents: Vec<UsnExtent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsnExtent { pub offset: i64, pub length: i64 }

fn read_u128(b: &[u8], o: usize) -> Option<u128> {
    Some(u128::from_le_bytes(b.get(o..o + 16)?.try_into().ok()?))
}

pub fn parse_usn_record_v3(bytes: &[u8]) -> Result<UsnRecordV3, UsnParseError> {
    const HEADER: usize = 76;
    if bytes.len() < HEADER { return Err(UsnParseError::HeaderTooSmall); }
    let len = read_u32(bytes, 0).ok_or(UsnParseError::HeaderTooSmall)? as usize;
    if len < HEADER || len > bytes.len() { return Err(UsnParseError::InvalidRecordLength); }
    if read_u16(bytes, 4) != Some(3) { return Err(UsnParseError::UnsupportedVersion); }
    let name_len = read_u16(bytes, 72).ok_or(UsnParseError::HeaderTooSmall)? as usize;
    let name_off = read_u16(bytes, 74).ok_or(UsnParseError::HeaderTooSmall)? as usize;
    let end = name_off.checked_add(name_len).ok_or(UsnParseError::InvalidFileNameRange)?;
    if name_len % 2 != 0 || name_off < HEADER || end > len { return Err(UsnParseError::InvalidFileNameRange); }
    let utf16: Vec<u16> = bytes[name_off..end].chunks_exact(2).map(|p| u16::from_le_bytes([p[0], p[1]])).collect();
    let file_name = String::from_utf16(&utf16).map_err(|_| UsnParseError::InvalidUtf16)?;
    Ok(UsnRecordV3 {
        file_reference_number: read_u128(bytes, 8).ok_or(UsnParseError::HeaderTooSmall)?,
        parent_file_reference_number: read_u128(bytes, 24).ok_or(UsnParseError::HeaderTooSmall)?,
        usn: read_i64(bytes, 40).ok_or(UsnParseError::HeaderTooSmall)?,
        timestamp: read_i64(bytes, 48).ok_or(UsnParseError::HeaderTooSmall)?,
        reason: read_u32(bytes, 56).ok_or(UsnParseError::HeaderTooSmall)?,
        file_attributes: read_u32(bytes, 68).ok_or(UsnParseError::HeaderTooSmall)?,
        file_name,
    })
}

pub fn parse_usn_record_v4(bytes: &[u8]) -> Result<UsnRecordV4, UsnParseError> {
    const HEADER: usize = 64;
    if bytes.len() < HEADER { return Err(UsnParseError::HeaderTooSmall); }
    let len = read_u32(bytes, 0).ok_or(UsnParseError::HeaderTooSmall)? as usize;
    if len < HEADER || len > bytes.len() { return Err(UsnParseError::InvalidRecordLength); }
    if read_u16(bytes, 4) != Some(4) { return Err(UsnParseError::UnsupportedVersion); }
    let count = read_u16(bytes, 60).ok_or(UsnParseError::HeaderTooSmall)? as usize;
    let extent_size = read_u16(bytes, 62).ok_or(UsnParseError::HeaderTooSmall)? as usize;
    let extent_bytes = count.checked_mul(extent_size).ok_or(UsnParseError::InvalidFileNameRange)?;
    if extent_size < 16 || HEADER.checked_add(extent_bytes).is_none_or(|end| end > len) {
        return Err(UsnParseError::InvalidFileNameRange);
    }
    let mut extents = Vec::with_capacity(count);
    for i in 0..count {
        let offset = HEADER + i * extent_size;
        extents.push(UsnExtent {
            offset: read_i64(bytes, offset).ok_or(UsnParseError::HeaderTooSmall)?,
            length: read_i64(bytes, offset + 8).ok_or(UsnParseError::HeaderTooSmall)?,
        });
    }
    Ok(UsnRecordV4 {
        file_reference_number: read_u128(bytes, 8).ok_or(UsnParseError::HeaderTooSmall)?,
        parent_file_reference_number: read_u128(bytes, 24).ok_or(UsnParseError::HeaderTooSmall)?,
        usn: read_i64(bytes, 40).ok_or(UsnParseError::HeaderTooSmall)?,
        reason: read_u32(bytes, 48).ok_or(UsnParseError::HeaderTooSmall)?,
        source_info: read_u32(bytes, 52).ok_or(UsnParseError::HeaderTooSmall)?,
        remaining_extents: read_u32(bytes, 56).ok_or(UsnParseError::HeaderTooSmall)?,
        extents,
    })
}

fn read_u16(b: &[u8], o: usize) -> Option<u16> { Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?)) }
fn read_u32(b: &[u8], o: usize) -> Option<u32> { Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?)) }
fn read_u64(b: &[u8], o: usize) -> Option<u64> { Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?)) }
fn read_i64(b: &[u8], o: usize) -> Option<i64> { Some(i64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?)) }

#[cfg(test)]
mod tests {
    use super::*;


    #[test]
    fn parses_v3_128_bit_file_reference_and_name() {
        let name: Vec<u16> = "Folder".encode_utf16().collect();
        let name_bytes: Vec<u8> = name.iter().flat_map(|c| c.to_le_bytes()).collect();
        let len = 76 + name_bytes.len();
        let mut bytes = vec![0u8; len];
        bytes[0..4].copy_from_slice(&(len as u32).to_le_bytes());
        bytes[4..6].copy_from_slice(&3u16.to_le_bytes());
        bytes[8..24].copy_from_slice(&0x112233445566778899aabbccddeeff00u128.to_le_bytes());
        bytes[24..40].copy_from_slice(&7u128.to_le_bytes());
        bytes[72..74].copy_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        bytes[74..76].copy_from_slice(&76u16.to_le_bytes());
        bytes[76..].copy_from_slice(&name_bytes);
        let parsed = parse_usn_record_v3(&bytes).unwrap();
        assert_eq!(parsed.file_reference_number, 0x112233445566778899aabbccddeeff00u128);
        assert_eq!(parsed.file_name, "Folder");
    }

    #[test]
    fn parses_v4_extent_records_without_filename() {
        let mut bytes = vec![0u8; 80];
        bytes[0..4].copy_from_slice(&80u32.to_le_bytes());
        bytes[4..6].copy_from_slice(&4u16.to_le_bytes());
        bytes[8..24].copy_from_slice(&9u128.to_le_bytes());
        bytes[24..40].copy_from_slice(&2u128.to_le_bytes());
        bytes[60..62].copy_from_slice(&1u16.to_le_bytes());
        bytes[62..64].copy_from_slice(&16u16.to_le_bytes());
        bytes[64..72].copy_from_slice(&123i64.to_le_bytes());
        bytes[72..80].copy_from_slice(&456i64.to_le_bytes());
        let parsed = parse_usn_record_v4(&bytes).unwrap();
        assert_eq!(parsed.extents, vec![UsnExtent { offset: 123, length: 456 }]);
    }

    #[test]
    fn rejects_short_input() {
        assert_eq!(parse_usn_record_v2(&[0; 20]), Err(UsnParseError::HeaderTooSmall));
    }

    #[test]
    fn rejects_wrong_major_version() {
        let mut bytes = vec![0; HEADER_SIZE];
        bytes[0..4].copy_from_slice(&(HEADER_SIZE as u32).to_le_bytes());
        bytes[4..6].copy_from_slice(&3u16.to_le_bytes());
        assert_eq!(parse_usn_record_v2(&bytes), Err(UsnParseError::UnsupportedVersion));
    }

    #[test]
    fn parses_unicode_filename() {
        let name: Vec<u16> = "Тест.txt".encode_utf16().collect();
        let name_bytes: Vec<u8> = name.iter().flat_map(|c| c.to_le_bytes()).collect();
        let total_len = HEADER_SIZE + name_bytes.len();
        let mut bytes = vec![0; total_len];
        bytes[0..4].copy_from_slice(&(total_len as u32).to_le_bytes());
        bytes[4..6].copy_from_slice(&2u16.to_le_bytes());
        bytes[56..58].copy_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        bytes[58..60].copy_from_slice(&(HEADER_SIZE as u16).to_le_bytes());
        bytes[HEADER_SIZE..].copy_from_slice(&name_bytes);
        assert_eq!(parse_usn_record_v2(&bytes).unwrap().file_name, "Тест.txt");
    }
}


mod windows;
mod index;

pub use self::{parse_usn_record_v3, parse_usn_record_v4, UsnExtent, UsnRecordV3, UsnRecordV4};

pub use windows::{
    discover_volumes,
    enumerate_mft,
    enumerate_mft_page,
    query_journal,
    read_journal_page,
    wait_journal_page,
    EnumerationCheckpoint,
    EnumerationStats,
    NtfsError,
    NtfsVolume,
    UsnJournalInfo,
};

pub use index::{IndexCheckpoint, IndexStore, IndexedEntry, JournalState};
