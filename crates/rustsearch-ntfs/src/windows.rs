//! Native Windows NTFS volume discovery and MFT enumeration.
//!
//! The implementation reads volume metadata through Win32 control codes. It
//! never opens file contents for writing. Enumeration is page-based so callers
//! can persist the returned checkpoint and resume without retaining the MFT
//! in memory.

use std::sync::atomic::{AtomicBool, Ordering};
use thiserror::Error;

const FSCTL_ENUM_USN_DATA: u32 = 0x0009_00B3;
const FSCTL_QUERY_USN_JOURNAL: u32 = 0x0009_00F4;
const FSCTL_READ_USN_JOURNAL: u32 = 0x0009_00BB;
const GENERIC_READ: u32 = 0x8000_0000;
const FILE_SHARE_READ: u32 = 0x0000_0001;
const FILE_SHARE_WRITE: u32 = 0x0000_0002;
const OPEN_EXISTING: u32 = 3;
const DRIVE_REMOVABLE: u32 = 2;
const DRIVE_FIXED: u32 = 3;
const ERROR_HANDLE_EOF: i32 = 38;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NtfsVolume {
    /// Drive letter, e.g. "C:".
    pub drive: String,
    /// Volume device path, e.g. "\\\\.\\C:".
    pub device_path: String,
    pub filesystem: String,
    pub serial_number: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EnumerationCheckpoint {
    pub next_file_reference_number: u64,
    pub low_usn: i64,
    pub high_usn: i64,
}

impl EnumerationCheckpoint {
    /// Start a complete MFT pass up to the journal's current high-water mark.
    pub fn from_journal(journal: UsnJournalInfo) -> Self {
        Self {
            next_file_reference_number: 0,
            low_usn: 0,
            high_usn: journal.next_usn,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumerationStats {
    pub records_seen: u64,
    pub records_skipped: u64,
    pub next: EnumerationCheckpoint,
    pub completed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsnJournalInfo {
    pub journal_id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
    pub lowest_valid_usn: i64,
    pub max_usn: i64,
    pub maximum_size: u64,
    pub allocation_delta: u64,
}

#[derive(Debug, Error)]
pub enum NtfsError {
    #[error("this operation is available only on Windows")]
    UnsupportedPlatform,
    #[error("{api} failed with Windows error {code}: {message}")]
    WindowsApi { api: &'static str, code: i32, message: String },
    #[error("volume {0} is not an accessible NTFS volume")]
    NotNtfs(String),
    #[error("the operating system returned a malformed USN buffer")]
    MalformedBuffer,
    #[error(transparent)]
    Parse(#[from] super::UsnParseError),
}

#[derive(Default)]
pub struct MixedJournalPage {
    pub v2: Vec<crate::UsnRecordV2>,
    pub v3: Vec<crate::UsnRecordV3>,
    pub v4: Vec<crate::UsnRecordV4>,
}
impl MixedJournalPage {
    pub fn len(&self) -> usize { self.v2.len() + self.v3.len() + self.v4.len() }
}

fn parse_mixed_page(output: &[u8], start_usn: i64) -> Result<(i64, MixedJournalPage), NtfsError> {
    let mut page = MixedJournalPage::default();
    if output.is_empty() { return Ok((start_usn, page)); }
    if output.len() < 8 { return Err(NtfsError::MalformedBuffer); }
    let next = i64::from_le_bytes(output[..8].try_into().unwrap());
    let mut offset = 8;
    while offset < output.len() {
        let rest = &output[offset..];
        if rest.len() < 8 { return Err(NtfsError::MalformedBuffer); }
        let length = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
        if length < 8 || length > rest.len() || length % 8 != 0 { return Err(NtfsError::MalformedBuffer); }
        let record = &rest[..length];
        match u16::from_le_bytes([record[4], record[5]]) {
            2 => page.v2.push(crate::parse_usn_record_v2(record)?),
            3 => page.v3.push(crate::parse_usn_record_v3(record)?),
            4 => page.v4.push(crate::parse_usn_record_v4(record)?),
            _ => return Err(NtfsError::MalformedBuffer),
        }
        offset += length;
    }
    Ok((next, page))
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};

    type Handle = *mut c_void;
    type Bool = i32;

    const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;

    #[repr(C)]
    struct MftEnumDataV0 {
        start_file_reference_number: u64,
        low_usn: i64,
        high_usn: i64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct QueryUsnJournalDataV0 {
        journal_id: u64,
        first_usn: i64,
        next_usn: i64,
        lowest_valid_usn: i64,
        max_usn: i64,
        maximum_size: u64,
        allocation_delta: u64,
    }

    #[repr(C)]
    struct ReadUsnJournalDataV0 {
        start_usn: i64,
        reason_mask: u32,
        return_only_on_close: u32,
        timeout: u64,
        bytes_to_wait_for: u64,
        journal_id: u64,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetLogicalDrives() -> u32;
        fn GetDriveTypeW(root_path: *const u16) -> u32;
        fn GetVolumeInformationW(
            root_path: *const u16,
            volume_name: *mut u16,
            volume_name_size: u32,
            serial_number: *mut u32,
            max_component_length: *mut u32,
            filesystem_flags: *mut u32,
            filesystem_name: *mut u16,
            filesystem_name_size: u32,
        ) -> Bool;
        fn CreateFileW(
            filename: *const u16,
            desired_access: u32,
            share_mode: u32,
            security_attributes: *const c_void,
            creation_disposition: u32,
            flags_and_attributes: u32,
            template_file: Handle,
        ) -> Handle;
        fn DeviceIoControl(
            device: Handle,
            control_code: u32,
            input: *const c_void,
            input_size: u32,
            output: *mut c_void,
            output_size: u32,
            bytes_returned: *mut u32,
            overlapped: *mut c_void,
        ) -> Bool;
        fn CloseHandle(handle: Handle) -> Bool;
    }

    pub(super) struct VolumeHandle(Handle);

    impl Drop for VolumeHandle {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0); }
        }
    }

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn last_error(api: &'static str) -> NtfsError {
        let error = std::io::Error::last_os_error();
        NtfsError::WindowsApi {
            api,
            code: error.raw_os_error().unwrap_or(-1),
            message: error.to_string(),
        }
    }

    pub fn discover_volumes() -> Result<Vec<NtfsVolume>, NtfsError> {
        let mask = unsafe { GetLogicalDrives() };
        if mask == 0 {
            return Err(last_error("GetLogicalDrives"));
        }

        let mut volumes = Vec::new();
        for index in 0..26 {
            if mask & (1 << index) == 0 {
                continue;
            }
            let letter = char::from(b'A' + index as u8);
            let drive = format!("{letter}:");
            let root = wide(&format!("{drive}\\"));
            let drive_type = unsafe { GetDriveTypeW(root.as_ptr()) };
            if drive_type != DRIVE_FIXED && drive_type != DRIVE_REMOVABLE {
                continue;
            }

            let mut filesystem = [0u16; 32];
            let mut serial_number = 0u32;
            let ok = unsafe {
                GetVolumeInformationW(
                    root.as_ptr(),
                    null_mut(),
                    0,
                    &mut serial_number,
                    null_mut(),
                    null_mut(),
                    filesystem.as_mut_ptr(),
                    filesystem.len() as u32,
                )
            };
            if ok == 0 {
                continue;
            }
            let end = filesystem.iter().position(|c| *c == 0).unwrap_or(filesystem.len());
            let fs = String::from_utf16_lossy(&filesystem[..end]);
            if !fs.eq_ignore_ascii_case("NTFS") {
                continue;
            }

            volumes.push(NtfsVolume {
                drive: drive.clone(),
                device_path: format!("\\\\.\\{drive}"),
                filesystem: fs,
                serial_number,
            });
        }
        Ok(volumes)
    }

    pub(super) fn open_volume(volume: &NtfsVolume) -> Result<VolumeHandle, NtfsError> {
        let path = wide(&volume.device_path);
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                0,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(last_error("CreateFileW(volume)"));
        }
        Ok(VolumeHandle(handle))
    }

    fn ioctl(
        handle: &VolumeHandle,
        code: u32,
        input: *const c_void,
        input_size: u32,
        output: &mut [u8],
    ) -> Result<usize, NtfsError> {
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                handle.0,
                code,
                input,
                input_size,
                output.as_mut_ptr().cast(),
                output.len() as u32,
                &mut returned,
                null_mut(),
            )
        };
        if ok == 0 {
            let error = std::io::Error::last_os_error();
            if code == FSCTL_ENUM_USN_DATA && error.raw_os_error() == Some(ERROR_HANDLE_EOF) {
                return Ok(0);
            }
            return Err(NtfsError::WindowsApi {
                api: "DeviceIoControl",
                code: error.raw_os_error().unwrap_or(-1),
                message: error.to_string(),
            });
        }
        if returned as usize > output.len() { return Err(NtfsError::MalformedBuffer); }
        Ok(returned as usize)
    }

    pub fn query_journal(volume: &NtfsVolume) -> Result<UsnJournalInfo, NtfsError> {
        let handle = open_volume(volume)?;
        let mut data = QueryUsnJournalDataV0::default();
        let mut output = [0u8; std::mem::size_of::<QueryUsnJournalDataV0>()];
        let returned = ioctl(
            &handle,
            FSCTL_QUERY_USN_JOURNAL,
            null(),
            0,
            &mut output,
        )?;
        if returned < std::mem::size_of::<QueryUsnJournalDataV0>() {
            return Err(NtfsError::MalformedBuffer);
        }
        unsafe {
            std::ptr::copy_nonoverlapping(
                output.as_ptr(),
                (&mut data as *mut QueryUsnJournalDataV0).cast::<u8>(),
                std::mem::size_of::<QueryUsnJournalDataV0>(),
            );
        }
        Ok(UsnJournalInfo {
            journal_id: data.journal_id,
            first_usn: data.first_usn,
            next_usn: data.next_usn,
            lowest_valid_usn: data.lowest_valid_usn,
            max_usn: data.max_usn,
            maximum_size: data.maximum_size,
            allocation_delta: data.allocation_delta,
        })
    }

    pub fn enumerate_mft_page(
        volume: &NtfsVolume,
        checkpoint: EnumerationCheckpoint,
    ) -> Result<(MixedJournalPage, EnumerationCheckpoint, bool), NtfsError> {
        let mut buffer = vec![0u8; 1024 * 1024];
        enumerate_mft_page_with_buffer(volume, checkpoint, &mut buffer)
    }

    /// Reuse a caller-owned buffer across MFT pages to avoid allocating 1 MiB
    /// for every page during a large initial scan.
    pub fn enumerate_mft_page_with_buffer(
        volume: &NtfsVolume,
        checkpoint: EnumerationCheckpoint,
        buffer: &mut [u8],
    ) -> Result<(MixedJournalPage, EnumerationCheckpoint, bool), NtfsError> {
        if buffer.len() < 8 {
            return Err(NtfsError::MalformedBuffer);
        }
        let handle = open_volume(volume)?;
        let request = MftEnumDataV0 {
            start_file_reference_number: checkpoint.next_file_reference_number,
            low_usn: checkpoint.low_usn,
            high_usn: checkpoint.high_usn,
        };
        let returned = ioctl(
            &handle,
            FSCTL_ENUM_USN_DATA,
            (&request as *const MftEnumDataV0).cast(),
            std::mem::size_of::<MftEnumDataV0>() as u32,
            buffer,
        )?;
        if returned == 0 {
            return Ok((MixedJournalPage::default(), checkpoint, true));
        }
        if returned < 8 {
            return Err(NtfsError::MalformedBuffer);
        }

        let next_frn = u64::from_le_bytes(buffer[0..8].try_into().map_err(|_| NtfsError::MalformedBuffer)?);
        if next_frn <= checkpoint.next_file_reference_number {
            return Err(NtfsError::MalformedBuffer);
        }

        let (_, records) = parse_mixed_page(buffer.get(..returned).ok_or(NtfsError::MalformedBuffer)?, 0)?;
        if !records.v4.is_empty() { return Err(NtfsError::MalformedBuffer); }

        let next = EnumerationCheckpoint {
            next_file_reference_number: next_frn,
            ..checkpoint
        };
        Ok((records, next, false))
    }

    pub fn enumerate_mft<F>(
        volume: &NtfsVolume,
        mut checkpoint: EnumerationCheckpoint,
        cancel: &AtomicBool,
        mut on_record: F,
    ) -> Result<EnumerationStats, NtfsError>
    where
        F: FnMut(crate::UsnRecordV2),
    {
        let handle = open_volume(volume)?;
        let mut records_seen = 0u64;
        let mut records_skipped = 0u64;
        let mut buffer = vec![0u8; 1024 * 1024];

        loop {
            if cancel.load(Ordering::Acquire) {
                return Ok(EnumerationStats {
                    records_seen,
                    records_skipped,
                    next: checkpoint,
                    completed: false,
                });
            }

            let request = MftEnumDataV0 {
                start_file_reference_number: checkpoint.next_file_reference_number,
                low_usn: checkpoint.low_usn,
                high_usn: checkpoint.high_usn,
            };
            let returned = ioctl(
                &handle,
                FSCTL_ENUM_USN_DATA,
                (&request as *const MftEnumDataV0).cast(),
                std::mem::size_of::<MftEnumDataV0>() as u32,
                &mut buffer,
            )?;

            if returned == 0 {
                return Ok(EnumerationStats {
                    records_seen,
                    records_skipped,
                    next: checkpoint,
                    completed: true,
                });
            }
            if returned < 8 {
                return Err(NtfsError::MalformedBuffer);
            }

            let next_frn = u64::from_le_bytes(buffer[0..8].try_into().map_err(|_| NtfsError::MalformedBuffer)?);
            let mut offset = 8usize;
            while offset < returned {
                if returned - offset < 4 {
                    records_skipped += 1;
                    break;
                }
                let length = u32::from_le_bytes(
                    buffer[offset..offset + 4].try_into().map_err(|_| NtfsError::MalformedBuffer)?
                ) as usize;
                if length < 8 || length > returned - offset {
                    records_skipped += 1;
                    break;
                }

                let record = &buffer[offset..offset + length];
                if u16::from_le_bytes([record[4], record[5]]) == 2 {
                    match crate::parse_usn_record_v2(record) {
                        Ok(parsed) => {
                            records_seen += 1;
                            on_record(parsed);
                        }
                        Err(_) => records_skipped += 1,
                    }
                } else {
                    records_skipped += 1;
                }
                offset += length;
            }

            if next_frn <= checkpoint.next_file_reference_number {
                return Err(NtfsError::MalformedBuffer);
            }
            checkpoint.next_file_reference_number = next_frn;
        }
    }

    pub fn wait_journal_page(
        volume: &NtfsVolume,
        journal: UsnJournalInfo,
        start_usn: i64,
        reason_mask: u32,
        timeout_ms: u64,
        output: &mut [u8],
    ) -> Result<(i64, MixedJournalPage), NtfsError> {
        let handle = open_volume(volume)?;
        let request = ReadUsnJournalDataV0 {
            start_usn,
            reason_mask,
            return_only_on_close: 0,
            timeout: timeout_ms.saturating_add(999) / 1000,
            bytes_to_wait_for: 1,
            journal_id: journal.journal_id,
        };
        let returned = ioctl(
            &handle,
            FSCTL_READ_USN_JOURNAL,
            (&request as *const ReadUsnJournalDataV0).cast(),
            std::mem::size_of::<ReadUsnJournalDataV0>() as u32,
            output,
        )?;
        let (next, records) = parse_mixed_page(output.get(..returned).ok_or(NtfsError::MalformedBuffer)?, start_usn)?;
        if next < start_usn || (next == start_usn && records.len() != 0) {
            return Err(NtfsError::MalformedBuffer);
        }
        Ok((next, records))
    }

    pub fn read_journal_page(
        volume: &NtfsVolume,
        journal: UsnJournalInfo,
        start_usn: i64,
        reason_mask: u32,
        output: &mut [u8],
    ) -> Result<(i64, MixedJournalPage), NtfsError> {
        let handle = open_volume(volume)?;
        let request = ReadUsnJournalDataV0 {
            start_usn,
            reason_mask,
            return_only_on_close: 0,
            timeout: 0,
            bytes_to_wait_for: 0,
            journal_id: journal.journal_id,
        };
        let returned = ioctl(
            &handle,
            FSCTL_READ_USN_JOURNAL,
            (&request as *const ReadUsnJournalDataV0).cast(),
            std::mem::size_of::<ReadUsnJournalDataV0>() as u32,
            output,
        )?;
        let (next, records) = parse_mixed_page(output.get(..returned).ok_or(NtfsError::MalformedBuffer)?, start_usn)?;
        if next < start_usn || (next == start_usn && records.len() != 0) {
            return Err(NtfsError::MalformedBuffer);
        }
        Ok((next, records))
    }
}

#[cfg(windows)]
pub use win::{discover_volumes, enumerate_mft, enumerate_mft_page, enumerate_mft_page_with_buffer, query_journal, read_journal_page, wait_journal_page};

#[cfg(not(windows))]
pub fn discover_volumes() -> Result<Vec<NtfsVolume>, NtfsError> {
    Err(NtfsError::UnsupportedPlatform)
}

#[cfg(not(windows))]
pub fn query_journal(_volume: &NtfsVolume) -> Result<UsnJournalInfo, NtfsError> {
    Err(NtfsError::UnsupportedPlatform)
}

#[cfg(not(windows))]
pub fn enumerate_mft<F>(
    _volume: &NtfsVolume,
    checkpoint: EnumerationCheckpoint,
    _cancel: &AtomicBool,
    _on_record: F,
) -> Result<EnumerationStats, NtfsError>
where
    F: FnMut(crate::UsnRecordV2),
{
    Ok(EnumerationStats {
        records_seen: 0,
        records_skipped: 0,
        next: checkpoint,
        completed: false,
    })
}


#[cfg(not(windows))]
pub fn enumerate_mft_page(
    volume: &NtfsVolume,
    checkpoint: EnumerationCheckpoint,
) -> Result<(MixedJournalPage, EnumerationCheckpoint, bool), NtfsError> {
    let _ = (volume, checkpoint);
    Err(NtfsError::UnsupportedPlatform)
}

#[cfg(not(windows))]
pub fn enumerate_mft_page_with_buffer(
    volume: &NtfsVolume,
    checkpoint: EnumerationCheckpoint,
    buffer: &mut [u8],
) -> Result<(MixedJournalPage, EnumerationCheckpoint, bool), NtfsError> {
    let _ = (volume, checkpoint, buffer);
    Err(NtfsError::UnsupportedPlatform)
}

#[cfg(not(windows))]
pub fn wait_journal_page(
    _volume: &NtfsVolume,
    _journal: UsnJournalInfo,
    _start_usn: i64,
    _reason_mask: u32,
    _timeout_ms: u64,
    _output: &mut [u8],
) -> Result<(i64, MixedJournalPage), NtfsError> {
    Err(NtfsError::UnsupportedPlatform)
}

#[cfg(not(windows))]
pub fn read_journal_page(
    _volume: &NtfsVolume,
    _journal: UsnJournalInfo,
    _start_usn: i64,
    _reason_mask: u32,
    _output: &mut [u8],
) -> Result<(i64, MixedJournalPage), NtfsError> {
    Err(NtfsError::UnsupportedPlatform)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_is_resumable_data() {
        let checkpoint = EnumerationCheckpoint {
            next_file_reference_number: 42,
            low_usn: 0,
            high_usn: 900,
        };
        assert_eq!(checkpoint.next_file_reference_number, 42);
        assert_eq!(checkpoint.high_usn, 900);
    }

    #[test]
    fn non_windows_volume_discovery_is_explicitly_unsupported() {
        #[cfg(not(windows))]
        assert!(matches!(discover_volumes(), Err(NtfsError::UnsupportedPlatform)));
    }
}

