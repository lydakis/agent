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

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds(folder: &File, max_parallel: usize) -> Limits {
        Limits {
            device: folder.metadata().unwrap().dev(),
            min_free_bytes: 2,
            bytes_per_active: 3,
            max_parallel,
        }
    }

    #[test]
    fn limits_include_the_floor_and_never_wrap() {
        let folder = File::open(crate::test_home::made().unwrap()).unwrap();
        let limits = bounds(&folder, 3);
        let room = |available| Reading {
            available,
            capacity: u64::MAX,
        };
        assert_eq!(
            [1, 2, 4, 5, 8, u64::MAX].map(|n| limits.parallelism(room(n))),
            [0, 1, 1, 2, 3, 3]
        );
        let mut invalid = limits;
        invalid.bytes_per_active = 0;
        assert!(!invalid.valid());
        assert_eq!(invalid.parallelism(room(u64::MAX)), 0);
        assert!(!bounds(&folder, 0).valid());
        let mut wide = bounds(&folder, usize::MAX);
        wide.bytes_per_active = 1;
        wide.min_free_bytes = 1;
        assert_eq!(wide.parallelism(room(u64::MAX)), usize::MAX);
    }

    #[test]
    fn a_claim_probes_only_live_permits_even_after_a_burst() {
        let home = crate::test_home::made().unwrap();
        let folder = File::open(home).unwrap();
        let path = home.join("burst.lock");
        let claim = |max| claim_in(&folder, bounds(&folder, max), &path).unwrap();
        let mut burst = (0..40)
            .map(|_| claim(usize::MAX).unwrap())
            .collect::<Vec<_>>();
        assert!(claim(40).is_none());
        let last = burst.pop().unwrap();
        drop(burst);
        assert!(
            claim(1).is_none(),
            "a high lock counts after lower ones close"
        );
        let file = File::open(&path).unwrap();
        let probes = || {
            let mut calls = 0;
            assert!(
                vacant(usize::MAX, |range| {
                    calls += 1;
                    conflict(&file, range)
                })
                .unwrap()
                .is_some()
            );
            calls
        };
        assert!(probes() <= 3);
        drop(last);
        assert_eq!(probes(), 1);
        assert_eq!(file.metadata().unwrap().len(), 0);
        assert!(claim(1).is_some());
    }

    #[test]
    fn one_claim_wins_and_invalid_requests_do_not_start() {
        let home = crate::test_home::made().unwrap();
        let folder = File::open(home).unwrap();
        let path = home.join("race.lock");
        let mut limits = bounds(&folder, 1);
        limits.device = !limits.device;
        assert!(claim_in(&folder, limits, &path).is_err());
        assert!(!path.exists());
        std::os::unix::fs::symlink(home.join("untouched"), &path).unwrap();
        limits = bounds(&folder, 1);
        assert!(claim_in(&folder, limits, &path).is_err());
        assert!(!home.join("untouched").exists());
        std::fs::remove_file(&path).unwrap();
        limits.min_free_bytes = u64::MAX;
        assert!(claim_in(&folder, limits, &path).unwrap().is_none());
        let start = std::sync::Barrier::new(12);
        let permits = std::thread::scope(|scope| {
            let tasks: Vec<_> = (0..12)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        claim_in(&folder, bounds(&folder, 1), &path).unwrap()
                    })
                })
                .collect();
            tasks
                .into_iter()
                .filter_map(|t| t.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(permits.len(), 1);
    }

    #[test]
    fn different_limits_share_the_volume_and_process_exit_releases_its_slot() {
        const CHILD: &str = "AGENT_TEST_PERMIT_CHILD";
        let folder = File::open(std::env::temp_dir()).unwrap();
        let take = |max| claim(&folder, bounds(&folder, max)).unwrap();
        if let Some(home) = std::env::var_os(CHILD) {
            assert_eq!(Some(home), std::env::var_os("HOME"));
            assert!(take(1).is_none());
            let _second = take(2).unwrap();
            assert!(take(2).is_none());
            File::create_new("observed").unwrap();
            // Do not run any destructors. The kernel must release this permit.
            std::process::exit(0);
        }
        let home = crate::test_home::made().unwrap();
        let first = take(1).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .env(CHILD, home)
            .current_dir(home)
            .args([
                "--exact",
                "disk::tests::different_limits_share_the_volume_and_process_exit_releases_its_slot",
            ])
            .status()
            .unwrap();
        assert!(status.success() && home.join("observed").is_file());
        assert!(take(1).is_none());
        assert!(take(2).is_some());
        drop(first);
        assert!(take(1).is_some());
    }
}
