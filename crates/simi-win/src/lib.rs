//! Windows calls that the safe crates in the workspace do not offer. This is the one crate
//! allowed `unsafe`. Every block states why it is sound, and nothing here takes a handle that
//! outlives the call.
#![cfg(windows)]

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;

use windows_sys::Wdk::System::SystemInformation::{
    NtQuerySystemInformation, SYSTEM_INFORMATION_CLASS,
};
use windows_sys::Win32::Foundation::{HANDLE, STATUS_INFO_LENGTH_MISMATCH, UNICODE_STRING};
use windows_sys::Win32::Storage::FileSystem::QueryDosDeviceW;

/// `SystemProcessIdInformation`, absent from `windows-sys`.
const SYSTEM_PROCESS_ID_INFORMATION: SYSTEM_INFORMATION_CLASS = 88;

#[repr(C)]
struct SystemProcessIdInformation {
    process_id: HANDLE,
    image_name: UNICODE_STRING,
}

/// A `UNICODE_STRING` holds at most `u16::MAX` bytes.
const MAX_IMAGE_UNITS: usize = u16::MAX as usize / 2;
const FIRST_IMAGE_UNITS: usize = 260;
const MAX_DEVICE_UNITS: usize = 1024;

/// The executable of process `pid` as a drive-letter path, read without opening the process,
/// so it works for a process whose DACL does not name the caller. `None` when the process does
/// not exist, has no image, or sits on a volume with no drive letter.
pub fn process_image_path(pid: u32) -> Option<PathBuf> {
    dos_path(&nt_image_path(pid)?)
}

fn nt_image_path(pid: u32) -> Option<Vec<u16>> {
    let mut units = FIRST_IMAGE_UNITS;
    loop {
        let mut buffer = vec![0u16; units];
        let mut info = SystemProcessIdInformation {
            process_id: std::ptr::without_provenance_mut(usize::try_from(pid).ok()?),
            image_name: UNICODE_STRING {
                Length: 0,
                MaximumLength: u16::try_from(units * 2).ok()?,
                Buffer: buffer.as_mut_ptr(),
            },
        };
        let size = u32::try_from(size_of::<SystemProcessIdInformation>()).ok()?;
        // SAFETY: `info` is a live, writable `SYSTEM_PROCESS_ID_INFORMATION` of `size` bytes.
        // Its `Buffer` points at `buffer`, which holds `MaximumLength` bytes and outlives the call.
        // The kernel writes at most `MaximumLength` bytes there and never keeps the pointer.
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_PROCESS_ID_INFORMATION,
                (&raw mut info).cast(),
                size,
                std::ptr::null_mut(),
            )
        };
        if status == STATUS_INFO_LENGTH_MISMATCH && units < MAX_IMAGE_UNITS {
            let needed = usize::from(info.image_name.MaximumLength).div_ceil(2);
            units = needed.max(units * 2).min(MAX_IMAGE_UNITS);
            continue;
        }
        if status < 0 {
            return None;
        }
        let length = usize::from(info.image_name.Length) / 2;
        if length == 0 || length > units {
            return None;
        }
        buffer.truncate(length);
        return Some(buffer);
    }
}

/// Maps `\Device\HarddiskVolumeN\rest` to `X:\rest` through the drive letters' device names.
fn dos_path(nt: &[u16]) -> Option<PathBuf> {
    let separator = u16::from(b'\\');
    let mut target = vec![0u16; MAX_DEVICE_UNITS];
    let capacity = u32::try_from(target.len()).ok()?;
    for letter in b'A'..=b'Z' {
        let drive = [u16::from(letter), u16::from(b':')];
        let name = [drive[0], drive[1], 0];
        // SAFETY: `name` is a NUL-terminated UTF-16 string. `target` holds `capacity` units, and
        // the call writes at most that many. Neither pointer is kept after the call.
        let written = unsafe { QueryDosDeviceW(name.as_ptr(), target.as_mut_ptr(), capacity) };
        let written = usize::try_from(written).ok()?.min(target.len());
        let device = target[..written].split(|&unit| unit == 0).next()?;
        if device.is_empty() {
            continue;
        }
        if let Some(rest) = nt.strip_prefix(device)
            && rest.first() == Some(&separator)
        {
            let mut path = drive.to_vec();
            path.extend_from_slice(rest);
            return Some(PathBuf::from(OsString::from_wide(&path)));
        }
    }
    None
}
