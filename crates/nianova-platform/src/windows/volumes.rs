//! Windows volume enumeration through mount-manager and storage properties.

use std::ffi::OsString;
use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::ptr;

use windows_sys::Win32::Foundation::{
    ERROR_MORE_DATA, ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    BusTypeUsb, CreateFileW, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, GetDriveTypeW, GetVolumeInformationW,
    GetVolumePathNamesForVolumeNameW, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    DEVICE_SEEK_PENALTY_DESCRIPTOR, IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery,
    STORAGE_DEVICE_DESCRIPTOR, STORAGE_PROPERTY_QUERY, StorageDeviceProperty,
    StorageDeviceSeekPenaltyProperty,
};
use windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOVABLE;

use super::OwnedHandle;
use crate::volumes::{VolumeDescriptor, VolumeIdentity, supports_usn};

struct VolumeFind(HANDLE);

impl Drop for VolumeFind {
    fn drop(&mut self) {
        // SAFETY: the handle was returned by FindFirstVolumeW and has one owner.
        unsafe { FindVolumeClose(self.0) };
    }
}

pub(crate) fn volumes() -> io::Result<Vec<VolumeDescriptor>> {
    let mut name = [0u16; 64];
    // SAFETY: all output buffers are sized in UTF-16 code units for these calls.
    let raw = unsafe { FindFirstVolumeW(name.as_mut_ptr(), name.len() as u32) };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let find = VolumeFind(raw);
    let mut result = Vec::new();
    loop {
        if let Some(volume) = inspect(&name) {
            result.push(volume);
        }
        if unsafe { FindNextVolumeW(find.0, name.as_mut_ptr(), name.len() as u32) } == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                break;
            }
            return Err(err);
        }
    }
    Ok(result)
}

fn inspect(name: &[u16]) -> Option<VolumeDescriptor> {
    let end = name.iter().position(|&ch| ch == 0)?;
    let guid = String::from_utf16(&name[..end]).ok()?.to_ascii_lowercase();
    let mount_paths = mount_paths(name)?;
    if mount_paths.is_empty() {
        return None;
    }
    let mut serial = 0u32;
    let mut flags = 0u32;
    let mut fs_name = [0u16; 32];
    // SAFETY: name is terminated by the enumeration API. Other pointers are null or writable.
    let ok = unsafe {
        GetVolumeInformationW(
            name.as_ptr(),
            ptr::null_mut(),
            0,
            &mut serial,
            ptr::null_mut(),
            &mut flags,
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };
    if ok == 0 {
        return None;
    }
    let fs_end = fs_name.iter().position(|&ch| ch == 0)?;
    let fs_name = String::from_utf16_lossy(&fs_name[..fs_end]);
    let drive_type = unsafe { GetDriveTypeW(name.as_ptr()) };
    let device = open_volume_for_query(&name[..end]);
    let bus = device.as_ref().map(storage_bus).unwrap_or(0);
    let incurs_seek_penalty = device.as_ref().and_then(storage_seek_penalty);
    // FILE_SUPPORTS_USN_JOURNAL is the filesystem flag. An actual journal
    // open still belongs to the indexing service and can fail independently.
    const FILE_SUPPORTS_USN_JOURNAL: u32 = 0x0200_0000;
    Some(VolumeDescriptor {
        identity: VolumeIdentity { guid, serial },
        mount_paths,
        supports_usn: supports_usn(&fs_name, flags & FILE_SUPPORTS_USN_JOURNAL != 0),
        fs_name,
        is_removable: is_removable(drive_type, bus),
        incurs_seek_penalty,
    })
}

fn mount_paths(name: &[u16]) -> Option<Vec<PathBuf>> {
    let mut buf = vec![0u16; 256];
    let mut required = 0;
    // SAFETY: both buffers are valid for the respective sizes and the volume name is terminated.
    let mut ok = unsafe {
        GetVolumePathNamesForVolumeNameW(
            name.as_ptr(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            &mut required,
        )
    };
    if ok == 0
        && io::Error::last_os_error().raw_os_error() == Some(ERROR_MORE_DATA as i32)
        && required <= 32_768
    {
        buf.resize(required as usize, 0);
        ok = unsafe {
            GetVolumePathNamesForVolumeNameW(
                name.as_ptr(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut required,
            )
        };
    }
    (ok != 0).then(|| {
        buf.split(|&ch| ch == 0)
            .take_while(|path| !path.is_empty())
            .map(|path| PathBuf::from(OsString::from_wide(path)))
            .collect()
    })
}

fn open_volume_for_query(name: &[u16]) -> Option<OwnedHandle> {
    let mut device = name.to_vec();
    if device.last() == Some(&(b'\\' as u16)) {
        device.pop();
    }
    device.push(0);
    // SAFETY: open a volume for a metadata query with zero desired access.
    let raw = unsafe {
        CreateFileW(
            device.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    OwnedHandle::from_raw(raw)
}

fn storage_bus(handle: &OwnedHandle) -> i32 {
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceProperty,
        QueryType: PropertyStandardQuery,
        ..Default::default()
    };
    let mut desc = STORAGE_DEVICE_DESCRIPTOR::default();
    let mut bytes = 0u32;
    // SAFETY: input/output structures and their lengths match the property query ABI.
    let ok = unsafe {
        DeviceIoControl(
            handle.raw(),
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&raw const query).cast(),
            size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            (&raw mut desc).cast(),
            size_of::<STORAGE_DEVICE_DESCRIPTOR>() as u32,
            &mut bytes,
            ptr::null_mut(),
        )
    };
    if ok == 0
        || (bytes as usize) < offset_of!(STORAGE_DEVICE_DESCRIPTOR, BusType) + size_of::<i32>()
    {
        return 0;
    }
    desc.BusType
}

fn storage_seek_penalty(handle: &OwnedHandle) -> Option<bool> {
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceSeekPenaltyProperty,
        QueryType: PropertyStandardQuery,
        ..Default::default()
    };
    let mut desc = DEVICE_SEEK_PENALTY_DESCRIPTOR::default();
    let mut bytes = 0u32;
    // SAFETY: input/output structures and their lengths match the seek-penalty query ABI.
    let ok = unsafe {
        DeviceIoControl(
            handle.raw(),
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&raw const query).cast(),
            size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            (&raw mut desc).cast(),
            size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32,
            &mut bytes,
            ptr::null_mut(),
        )
    };
    if ok == 0
        || (bytes as usize)
            < offset_of!(DEVICE_SEEK_PENALTY_DESCRIPTOR, IncursSeekPenalty) + size_of::<u8>()
    {
        return None;
    }
    Some(desc.IncursSeekPenalty != 0)
}

pub(crate) fn is_removable(drive_type: u32, bus: i32) -> bool {
    drive_type == DRIVE_REMOVABLE || bus == BusTypeUsb
}
