//! Disk pressure, shared by observers and command admission. All file
//! operations here run on blocking workers. Never add folder sizes: clones
//! can share most of their blocks.
use std::{
    fs::File,
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

pub const GIB: u64 = 1 << 30;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Policy {
    watermarks: Option<(u64, u64)>,
}

impl Policy {
    pub(crate) fn parse(section: &toml::Table) -> Result<Self, String> {
        for key in section.keys() {
            if !matches!(key.as_str(), "critical_bytes" | "resume_bytes") {
                return Err(format!("unknown key disk.{key}"));
            }
        }
        if section.is_empty() {
            return Ok(Self::default());
        }
        let number = |key| section.get(key).and_then(toml::Value::as_integer);
        match (number("critical_bytes"), number("resume_bytes")) {
            (Some(low), Some(high)) if low > 0 && high > low => Ok(Self {
                watermarks: Some((low as u64, high as u64)),
            }),
            _ => {
                Err("disk needs both watermarks in bytes: 0 < critical_bytes < resume_bytes".into())
            }
        }
    }

    pub fn watermarks(self, capacity: u64) -> (u64, u64) {
        self.watermarks.unwrap_or_else(|| {
            let floor = (capacity / 40).min(5 * GIB);
            (floor, (capacity / 25).min(9 * GIB).max(floor + 1))
        })
    }
}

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

    pub fn pressure(self, policy: Policy, critical: bool) -> &'static str {
        let (low, high) = policy.watermarks(self.capacity);
        if self.available >= high {
            "normal"
        } else if critical || self.available < low {
            "critical"
        } else {
            "low"
        }
    }
}

/// One representative per workspace device, not a history of every
/// folder. A new workspace on the same device costs no write. A missing
/// or remounted folder never stands in for the device we registered.
#[derive(serde::Serialize, serde::Deserialize)]
struct Volume {
    dev: u64,
    folder: PathBuf,
}

fn registered(file: &Path) -> Vec<Volume> {
    std::fs::read(file)
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_default()
}

pub fn workspaces() -> Vec<PathBuf> {
    let Some(run) = crate::config::run() else {
        return Vec::new();
    };
    registered(&run.join("volumes.json"))
        .into_iter()
        .filter(|v| v.folder.metadata().is_ok_and(|m| m.dev() == v.dev))
        .map(|v| v.folder)
        .collect()
}

pub fn observe(folder: &Path) -> io::Result<()> {
    let run = crate::config::run().ok_or(io::ErrorKind::NotFound)?;
    let dev = folder.metadata()?.dev();
    std::fs::create_dir_all(&run)?;
    let file = run.join("volumes.json");
    let lock = File::options()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(run.join("volumes.lock"))?;
    lock.lock()?;
    let mut known = registered(&file);
    if known
        .iter()
        .any(|v| v.dev == dev && v.folder.metadata().is_ok_and(|m| m.dev() == dev))
    {
        return Ok(());
    }
    known.retain(|v| v.dev != dev);
    known.insert(
        0,
        Volume {
            dev,
            folder: folder.canonicalize()?,
        },
    );
    known.truncate(32);
    crate::files::replace_mode(&file, &serde_json::to_vec(&known)?, 0o600).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn portable_thresholds_and_latched_recovery() {
        let policy = Policy::default();
        assert_eq!(policy.watermarks(228 * GIB), (5 * GIB, 9 * GIB));
        assert_eq!(policy.watermarks(10 * GIB), (GIB / 4, 10 * GIB / 25));
        let read = |available| Reading {
            available,
            capacity: 228 * GIB,
        };
        assert_eq!(read(5 * GIB).pressure(policy, false), "low");
        assert_eq!(read(5 * GIB - 1).pressure(policy, false), "critical");
        assert_eq!(read(9 * GIB - 1).pressure(policy, true), "critical");
        assert_eq!(read(9 * GIB).pressure(policy, true), "normal");
    }
    #[test]
    fn config_takes_an_ordered_pair_only() {
        let parse = |text: &str| Policy::parse(&text.parse().unwrap());
        let custom = parse("critical_bytes=10\nresume_bytes=20").unwrap();
        assert_eq!(custom.watermarks(100), (10, 20));
        for text in [
            "critical_bytes=10",
            "resume_bytes=10",
            "critical_bytes=10\nresume_bytes=10",
            "critical_bytes=-1\nresume_bytes=2",
            "critical=3",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
    }
}
