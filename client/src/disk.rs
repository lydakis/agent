//! User-available disk space for an open directory. Call on a blocking
//! worker. File sizes cannot tell how many blocks clones share.
use std::{fs::File, io, os::fd::AsRawFd};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reading {
    pub available: u64,
    pub capacity: u64,
}

impl Reading {
    /// User-available blocks, not the blocks reserved for root. Read the
    /// descriptor whose device we identified, not the path a second time.
    pub fn of(folder: &File) -> io::Result<Self> {
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: fstatvfs initializes the pointed-to struct on success.
        if unsafe { libc::fstatvfs(folder.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fstatvfs succeeded.
        let stat = unsafe { stat.assume_init() };
        #[allow(clippy::unnecessary_cast)]
        let bytes = |blocks: u64| blocks.saturating_mul(stat.f_frsize as u64);
        #[allow(clippy::unnecessary_cast)]
        let (capacity, available) = (bytes(stat.f_blocks as u64), bytes(stat.f_bavail as u64));
        // Some file systems report a negative number of available blocks
        // in an unsigned field. Never read that as effectively infinite.
        if capacity == 0 || available > capacity {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Self {
            available,
            capacity,
        })
    }
}
