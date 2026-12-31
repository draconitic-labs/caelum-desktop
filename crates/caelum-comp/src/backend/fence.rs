//! When the GPU finished a frame.
//!
//! A frame's fence is a sync file, and the kernel notes in it when its work
//! ended (`SYNC_IOC_FILE_INFO`). Asked after the frame's page flip, that
//! costs one ioctl, and no wakeup or wait.

use std::os::fd::{AsFd, AsRawFd};
use std::time::Duration;

/// `struct sync_fence_info` (linux/sync_file.h).
#[repr(C)]
#[derive(Clone, Copy)]
struct FenceInfo {
    obj_name: [u8; 32],
    driver_name: [u8; 32],
    status: i32,
    flags: u32,
    timestamp_ns: u64,
}

/// `struct sync_file_info`.
#[repr(C)]
struct FileInfo {
    name: [u8; 32],
    status: i32,
    flags: u32,
    num_fences: u32,
    pad: u32,
    sync_fence_info: u64,
}

/// `_IOWR('>', 4, struct sync_file_info)`.
const SYNC_IOC_FILE_INFO: libc::Ioctl =
    ((3 << 30) | ((size_of::<FileInfo>() as u32) << 16) | (0x3e << 8) | 4) as libc::Ioctl;

/// Fences looked at in one sync file (a frame's has one).
const MAX: usize = 4;

/// When the work behind the sync file `fence` ended, on `CLOCK_MONOTONIC`;
/// `None` while it runs, or when the kernel does not say.
pub fn signalled_at(fence: impl AsFd) -> Option<Duration> {
    let none = FenceInfo {
        obj_name: [0; 32],
        driver_name: [0; 32],
        status: 0,
        flags: 0,
        timestamp_ns: 0,
    };
    let mut fences = [none; MAX];
    let mut info = FileInfo {
        name: [0; 32],
        status: 0,
        flags: 0,
        num_fences: MAX as u32,
        pad: 0,
        sync_fence_info: fences.as_mut_ptr() as u64,
    };
    let fd = fence.as_fd().as_raw_fd();
    // SAFETY: both structures live through the call, and `num_fences` is
    // the room behind `sync_fence_info`.
    let ok = unsafe { libc::ioctl(fd, SYNC_IOC_FILE_INFO, &mut info) } == 0;
    if !ok || info.status != 1 {
        return None;
    }
    let ns = fences[..(info.num_fences as usize).min(MAX)]
        .iter()
        .map(|f| f.timestamp_ns)
        .max()?;
    (ns > 0).then(|| Duration::from_nanos(ns))
}
