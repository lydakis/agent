//! User-available disk space for an open directory. Call on a blocking
//! worker. File sizes cannot tell how many blocks clones share.
use std::{
    fs::File,
    io,
    ops::Range,
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::Path,
};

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

/// A launch condition, not a reservation. Every existing holder counts
/// against the new caller's limits, whatever condition admitted it.
#[derive(Debug, Copy, Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub device: u64,
    pub min_free_bytes: u64,
    pub bytes_per_active: u64,
    pub max_parallel: usize,
}

impl Limits {
    /// The floor, additional bytes per holder and maximum must be positive.
    pub fn valid(self) -> bool {
        self.min_free_bytes != 0 && self.bytes_per_active != 0 && self.max_parallel != 0
    }

    /// Include the new holder. Subtract the floor before dividing to
    /// avoid computing an overflowing product of holder count and bytes.
    pub fn parallelism(self, room: Reading) -> usize {
        if !self.valid() || room.available < self.min_free_bytes {
            return 0;
        }
        let extra = (room.available - self.min_free_bytes) / self.bytes_per_active;
        extra.min((self.max_parallel - 1) as u64) as usize + 1
    }
}

/// Keep until teardown. Closing the last descriptor releases the permit,
/// including on process exit. No cleanup jobs, counters or expiry timers.
#[must_use = "dropping the permit releases the slot"]
#[derive(Debug)]
pub struct Permit {
    _file: File,
}

/// Try once from a blocking worker. Stores using the same run directory share
/// per-device permits. Return None on contention or insufficient space;
/// an unsupported filesystem is an error, never an unguarded grant.
pub fn claim(run: &Path, folder: &File, limits: Limits) -> io::Result<Option<Permit>> {
    if !run.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    claim_in(
        folder,
        limits,
        &run.join(format!("disk-{:x}.lock", limits.device)),
    )
}

fn claim_in(folder: &File, limits: Limits, path: &Path) -> io::Result<Option<Permit>> {
    let volume = folder.metadata()?;
    if !limits.valid() || !volume.is_dir() || volume.dev() != limits.device {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    let meta = file.metadata()?;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != uid || meta.mode() & 0o022 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    // Byte 0 serializes claimers. During the scan other holders can
    // disappear but none can arrive: an overcount only defers a claim.
    if let Err(e) = lock(&file, 0, WRITE) {
        return match e.raw_os_error() {
            Some(libc::EACCES | libc::EAGAIN) => Ok(None),
            _ => Err(e),
        };
    }
    let limit = limits.parallelism(Reading::of(folder)?);
    let Some(slot) = vacant(limit, |range| conflict(&file, range))? else {
        return Ok(None);
    };
    lock(&file, slot, WRITE)?;
    lock(&file, 0, UNLOCK)?;
    Ok(Some(Permit { _file: file }))
}

// These constants are c_int on Linux and c_short on macOS.
const WRITE: libc::c_short = libc::F_WRLCK as _;
const UNLOCK: libc::c_short = libc::F_UNLCK as _;
type Offset = libc::off_t;

/// GETLK may name *any* conflicting lock. Search on both sides of it,
/// recursing only on the shorter side (at most one frame per offset bit).
/// At most 2H+1 probes for H live holders, regardless of historical peak,
/// gaps or the caller's maximum. Stop as soon as no grant is possible.
fn vacant(
    limit: usize,
    mut probe: impl FnMut(Range<Offset>) -> io::Result<Option<Offset>>,
) -> io::Result<Option<Offset>> {
    fn scan(
        mut range: Range<Offset>,
        left: &mut usize,
        free: &mut Option<Offset>,
        probe: &mut impl FnMut(Range<Offset>) -> io::Result<Option<Offset>>,
    ) -> io::Result<()> {
        while *left != 0 && !range.is_empty() {
            let Some(at) = probe(range.clone())? else {
                *free = Some(range.start);
                break;
            };
            *left -= 1;
            let (a, b) = (range.start..at, at + 1..range.end);
            let (small, large) = if at - range.start < range.end - at {
                (a, b)
            } else {
                (b, a)
            };
            if !small.is_empty() {
                scan(small, left, free, probe)?;
            }
            range = large;
        }
        Ok(())
    }
    let mut left = limit;
    let mut free = None;
    scan(1..Offset::MAX, &mut left, &mut free, &mut probe)?;
    Ok(if left == 0 { None } else { free })
}

fn conflict(file: &File, range: Range<Offset>) -> io::Result<Option<Offset>> {
    let found = record(file, libc::F_OFD_GETLK, WRITE, range.clone())?;
    if found.l_type == UNLOCK {
        return Ok(None);
    }
    if found.l_type != WRITE
        || libc::c_int::from(found.l_whence) != libc::SEEK_SET
        || found.l_len != 1
        || !range.contains(&found.l_start)
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some(found.l_start))
}

fn lock(file: &File, byte: Offset, kind: libc::c_short) -> io::Result<()> {
    record(file, libc::F_OFD_SETLK, kind, byte..byte + 1).map(|_| ())
}

fn record(
    file: &File,
    command: libc::c_int,
    kind: libc::c_short,
    range: Range<Offset>,
) -> io::Result<libc::flock> {
    // SAFETY: zero initializes every field; OFD requests require l_pid=0.
    let mut request: libc::flock = unsafe { std::mem::zeroed() };
    request.l_type = kind;
    request.l_whence = libc::SEEK_SET as _;
    request.l_start = range.start;
    request.l_len = range.end - range.start;
    // SAFETY: file is open and the initialized flock remains writable
    // through this synchronous call. Neither command waits for a lock.
    if unsafe { libc::fcntl(file.as_raw_fd(), command, &mut request) } == 0 {
        return Ok(request);
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(code)
            if [libc::EINVAL, libc::ENOSYS, libc::EOPNOTSUPP, libc::ENOTSUP].contains(&code) =>
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "volume permits require open-file-description locks",
            ))
        }
        _ => Err(e),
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
    fn unordered_conflicts_count_both_sides_of_the_first_result() {
        let occupied = [100, 1, Offset::MAX - 1, 4];
        let query =
            |range: Range<Offset>| Ok(occupied.iter().copied().find(|at| range.contains(at)));
        assert!(vacant(4, query).unwrap().is_none());
        let free = vacant(5, query).unwrap().unwrap();
        assert!(!occupied.contains(&free));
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
        let file = File::options().read(true).write(true).open(&path).unwrap();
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
        assert!(claim(Path::new("relative"), &folder, limits).is_err());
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
        let run = crate::config::run().unwrap();
        let take = |max| claim(&run, &folder, bounds(&folder, max)).unwrap();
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
