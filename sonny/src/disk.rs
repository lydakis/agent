//! The native disk source. One observation per device, no per-agent
//! timers. Its cursor advances only on the lookout's ordinary receipt.
use crate::{lookout::sources::News, status::Alert};
use agent_client::disk::{Limits, Reading};
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    fs::File,
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

pub const SOURCE: &str = "resources.disk";

const GIB: u64 = 1 << 30;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Policy {
    watermarks: Option<(u64, u64)>,
    limit: Option<usize>,
}

impl Policy {
    fn read(config: &agent_client::config::Sonny) -> Result<Self, String> {
        match &config.disk {
            None => Ok(Self::default()),
            Some(value) => Self::parse(value.as_table().ok_or("sonny.disk must be a table")?),
        }
    }

    fn parse(section: &toml::Table) -> Result<Self, String> {
        for key in section.keys() {
            if !matches!(
                key.as_str(),
                "critical_bytes" | "resume_bytes" | "max_parallel"
            ) {
                return Err(format!("unknown key sonny.disk.{key}"));
            }
        }
        let limit = match section.get("max_parallel") {
            None => None,
            Some(value) => match value.as_integer() {
                Some(n) if n > 0 => {
                    Some(usize::try_from(n).map_err(|_| "sonny.disk.max_parallel is too large")?)
                }
                _ => return Err("sonny.disk.max_parallel must be a positive integer".into()),
            },
        };
        if !section.contains_key("critical_bytes") && !section.contains_key("resume_bytes") {
            return Ok(Self {
                limit,
                ..Self::default()
            });
        }
        let number = |key| section.get(key).and_then(toml::Value::as_integer);
        match (number("critical_bytes"), number("resume_bytes")) {
            (Some(low), Some(high)) if low > 0 && high > low => Ok(Self {
                watermarks: Some((low as u64, high as u64)),
                limit,
            }),
            _ => Err(
                "sonny.disk needs both watermarks in bytes: 0 < critical_bytes < resume_bytes"
                    .into(),
            ),
        }
    }

    fn watermarks(self, capacity: u64) -> (u64, u64) {
        self.watermarks.unwrap_or_else(|| {
            let floor = (capacity / 40).min(5 * GIB);
            (floor, (capacity / 25).min(9 * GIB).max(floor + 1))
        })
    }
    fn limits(self, device: u64, room: Reading) -> Limits {
        let (low, high) = self.watermarks(room.capacity);
        Limits {
            device,
            min_free_bytes: high,
            bytes_per_active: high - low,
            max_parallel: self.limit.unwrap_or(usize::MAX),
        }
    }

    fn pressure(self, room: Reading, critical: bool) -> &'static str {
        let (low, high) = self.watermarks(room.capacity);
        if room.available >= high {
            "normal"
        } else if critical || room.available < low {
            "critical"
        } else {
            "low"
        }
    }
}

/// Resolve policy in the calling turn's folder on a blocking worker.
/// The agent receives numbers, never a config path or a retained event.
pub fn limits(path: &Path) -> Result<Limits, String> {
    let settings = crate::kept::config()?.sonny;
    let policy = Policy::read(&settings)?;
    let folder = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(path)
        .map_err(|_| "disk workdir unavailable")?;
    let room = Reading::of(&folder).map_err(|_| "disk capacity unavailable")?;
    let device = folder
        .metadata()
        .map_err(|_| "disk workdir unavailable")?
        .dev();
    let _ = observe(path);
    Ok(policy.limits(device, room))
}

/// One representative per workspace device, not a history of every
/// folder. A new workspace on the same device costs no write. A missing
/// or remounted folder never stands in for the device we registered.
#[derive(serde::Serialize, serde::Deserialize)]
struct Workspace {
    dev: u64,
    folder: PathBuf,
}

fn registered(file: &Path) -> Vec<Workspace> {
    std::fs::read(file)
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_default()
}

fn workspaces() -> Vec<PathBuf> {
    let Some(run) = agent_client::config::run() else {
        return Vec::new();
    };
    registered(&run.join("volumes.json"))
        .into_iter()
        .filter(|v| v.folder.metadata().is_ok_and(|m| m.dev() == v.dev))
        .map(|v| v.folder)
        .collect()
}

pub fn observe(folder: &Path) -> io::Result<()> {
    let run = agent_client::config::run().ok_or(io::ErrorKind::NotFound)?;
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
        Workspace {
            dev,
            folder: folder.canonicalize()?,
        },
    );
    known.truncate(32);
    agent_client::files::replace_mode(&file, &serde_json::to_vec(&known)?, 0o600)
        .map_err(io::Error::other)
}

#[derive(Default)]
struct Volume {
    roles: Vec<&'static str>,
    reading: Option<Reading>,
}

fn volumes(roots: impl IntoIterator<Item = (&'static str, PathBuf)>) -> BTreeMap<String, Volume> {
    let mut found = BTreeMap::<String, Volume>::new();
    for (role, path) in roots {
        let Ok(folder) = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(path)
        else {
            continue;
        };
        let Ok(meta) = folder.metadata() else {
            continue;
        };
        let topic = format!("dev-{:x}", meta.dev());
        let volume = found.entry(topic).or_insert_with(|| Volume {
            reading: Reading::of(&folder).ok(),
            ..Volume::default()
        });
        if !volume.roles.contains(&role) {
            volume.roles.push(role);
        }
    }
    found
}

fn sample(store_dir: &Path) -> BTreeMap<String, Volume> {
    let mut roots = vec![
        ("store", store_dir.to_owned()),
        ("temp", std::env::temp_dir()),
        ("temp", PathBuf::from("/tmp")),
    ];
    if let Some(home) = agent_client::config::home() {
        roots.push(("worktrees", home.join("worktrees")));
    }
    roots.extend(workspaces().into_iter().map(|dir| ("workspace", dir)));
    volumes(roots)
}

fn gib(bytes: u64) -> String {
    let tenths = u128::from(bytes) * 10 / u128::from(GIB);
    format!("{}.{} GiB", tenths / 10, tenths % 10)
}

fn previous(path: &Path) -> Map<String, Value> {
    std::fs::read(path)
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_default()
}

pub fn news(cursor: &Path) -> News {
    let Some(store_dir) = cursor.parent().and_then(Path::parent) else {
        return News::default();
    };
    let Ok(config) = crate::kept::config() else {
        return News::default();
    };
    let Ok(policy) = Policy::read(&config.sonny) else {
        return News::default();
    };
    transitions(cursor.join("read.json"), sample(store_dir), policy)
}

fn transitions(path: PathBuf, volumes: BTreeMap<String, Volume>, policy: Policy) -> News {
    let old = previous(&path);
    let mut next = Map::new();
    let mut lines = Vec::new();
    let mut revision = old.get("revision").and_then(Value::as_u64).unwrap_or(0);
    for (topic, volume) in volumes {
        let was = old.get(&topic).unwrap_or(&Value::Null);
        let latched = was["critical"] == true;
        let pressure = volume
            .reading
            .map_or("unknown", |r| policy.pressure(r, latched));
        let critical = pressure == "critical" || (pressure == "unknown" && latched);
        let state = json!({"pressure":pressure, "critical":critical});
        if was != &state {
            revision += 1;
            let kind = match (was["pressure"].as_str(), pressure) {
                (None, _) => "initial",
                (_, "normal") => "recovered",
                _ => "changed",
            };
            let mut line = json!({
                "id":format!("{topic}/{revision}/{pressure}"), "topic":topic,
                "resource":"disk", "event":kind, "roles":volume.roles,
                "previous":was["pressure"], "pressure":pressure, "available":pressure=="normal",
                "text":"disk space unknown"
            });
            if let Some(room) = volume.reading {
                let (low, high) = policy.watermarks(room.capacity);
                line["available_bytes"] = json!(room.available);
                line["capacity_bytes"] = json!(room.capacity);
                line["critical_bytes"] = json!(low);
                line["resume_bytes"] = json!(high);
                line["text"] = json!(format!("disk {pressure} · {} free", gib(room.available)));
            }
            lines.push(line.to_string());
        }
        next.insert(topic, state);
    }
    // Retire a volume no longer observed without waking its followers.
    for topic in old
        .keys()
        .filter(|key| key.starts_with("dev-") && !next.contains_key(*key))
    {
        lines.push(json!({"topic":topic, "text":""}).to_string());
    }
    next.insert("revision".into(), json!(revision));
    News {
        lines,
        read: (next != old).then_some((path, next)),
    }
}

/// Read only while /status is open, on its off-thread temp refresh. No
/// timer or I/O on the drawing path. The newest event's byte count is a
/// reading at a transition, not a replacement for a fresh measurement.
pub fn alerts(store: &Path, temp: Value) -> Vec<Alert> {
    let Ok(config) = crate::kept::config() else {
        return crate::status::temp_alerts(&temp);
    };
    alerts_for(store, temp, &config.sonny)
}

fn alerts_for(store: &Path, mut temp: Value, settings: &agent_client::config::Sonny) -> Vec<Alert> {
    let Some(dir) = store.parent() else {
        return crate::status::temp_alerts(&temp);
    };
    let policy = match Policy::read(settings) {
        Ok(policy) => policy,
        Err(detail) => {
            let mut alerts = crate::status::temp_alerts(&temp);
            alerts.push(Alert {
                said: "invalid disk settings".to_owned(),
                detail,
                opens: None,
            });
            return alerts;
        }
    };
    let prior = previous(
        &crate::lookout::beside(store, ".sources")
            .join(SOURCE)
            .join("read.json"),
    );
    let mut alerts = Vec::new();
    for (topic, volume) in sample(dir) {
        let critical = prior.get(&topic).is_some_and(|v| v["critical"] == true);
        let Some(alert) = alert(&volume, policy, critical) else {
            continue;
        };
        alerts.push(alert);
        // One space alert for this device. Never hide low inodes.
        for row in temp.as_array_mut().into_iter().flatten() {
            if row["path"]
                .as_str()
                .and_then(|path| std::fs::metadata(path).ok())
                .is_some_and(|m| format!("dev-{:x}", m.dev()) == topic)
            {
                row["bytes_free"] = Value::Null;
            }
        }
    }
    alerts.extend(crate::status::temp_alerts(&temp));
    alerts
}

fn alert(volume: &Volume, policy: Policy, critical: bool) -> Option<Alert> {
    let role = volume.roles.first()?;
    let said = match volume.reading {
        Some(room) => {
            let pressure = policy.pressure(room, critical);
            if pressure == "normal" {
                return None;
            }
            format!("{role} disk {pressure} · {} free", gib(room.available))
        }
        None => format!("{role} disk · space unknown"),
    };
    Some(Alert {
        said,
        detail: String::new(),
        opens: None,
    })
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
        assert_eq!(policy.pressure(read(5 * GIB), false), "low");
        assert_eq!(policy.pressure(read(5 * GIB - 1), false), "critical");
        assert_eq!(policy.pressure(read(9 * GIB - 1), true), "critical");
        assert_eq!(policy.pressure(read(9 * GIB), true), "normal");
    }
    #[test]
    fn invalid_policy_is_a_status_warning_not_an_agent_config_error() {
        let path = std::env::temp_dir().join(crate::unique("disk-settings"));
        for bad in [
            "[sonny.disk]\ncritical_bytes = 10\nresume_bytes = 5",
            "[sonny]\ndisk = false",
        ] {
            std::fs::write(&path, bad).unwrap();
            let config = agent_client::config::read(&path).unwrap();
            let alerts = alerts_for(&path, Value::Null, &config.sonny);
            assert_eq!(alerts.len(), 1);
            assert_eq!(alerts[0].said, "invalid disk settings");
            assert!(alerts[0].detail.contains("sonny.disk"));
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn config_takes_an_ordered_pair_only() {
        let parse = |text: &str| Policy::parse(&text.parse().unwrap());
        let custom = parse("critical_bytes=10\nresume_bytes=20").unwrap();
        assert_eq!(custom.watermarks(100), (10, 20));
        let room = Reading {
            capacity: 100,
            available: 1000,
        };
        let limits = custom.limits(27, room);
        assert_eq!(
            (
                limits.device,
                limits.min_free_bytes,
                limits.bytes_per_active
            ),
            (27, 20, 10)
        );
        assert_eq!(limits.parallelism(room), 99);
        let limited = parse("max_parallel=57").unwrap();
        assert_eq!(limited.limits(27, room).parallelism(room), 57);
        for text in [
            "critical_bytes=10",
            "resume_bytes=10",
            "critical_bytes=10\nresume_bytes=10",
            "critical_bytes=-1\nresume_bytes=2",
            "critical=3",
            "max_parallel=0",
            "max_parallel=-1",
            "max_parallel=true",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
    }

    fn volume(available: u64) -> Volume {
        Volume {
            roles: vec!["workspace"],
            reading: Some(Reading {
                available,
                capacity: 228 * GIB,
            }),
        }
    }
    #[test]
    fn a_volume_is_measured_once_even_when_several_roles_share_it() {
        let here = std::env::temp_dir();
        let sample = volumes([
            ("store", here.clone()),
            ("workspace", here.clone()),
            ("workspace", here),
        ]);
        assert_eq!(sample.len(), 1);
        let v = sample.values().next().unwrap();
        assert_eq!(v.roles, ["store", "workspace"]);
        assert!(v.reading.is_some());
    }
    #[test]
    fn initial_state_edges_latched_recovery_and_replay() {
        let folder = std::env::temp_dir().join(format!("disk-source-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let poll = |bytes| {
            transitions(
                folder.join("read.json"),
                BTreeMap::from([("dev-a".into(), volume(bytes))]),
                Policy::default(),
            )
        };
        let edge = |bytes, kind: &str, pressure: &str| {
            let news = poll(bytes);
            assert_eq!(news.lines.len(), 1);
            let line: Value = serde_json::from_str(&news.lines[0]).unwrap();
            assert_eq!(line["event"], kind);
            assert_eq!(line["pressure"], pressure);
            assert_eq!(line["available_bytes"], bytes);
            assert_eq!(line["available"], pressure == "normal");
            assert_eq!(poll(bytes).lines, news.lines);
            assert!(news.mark_read());
            assert!(poll(bytes).read.is_none());
        };
        edge(12 * GIB, "initial", "normal");
        assert!(poll(11 * GIB).lines.is_empty());
        edge(7 * GIB, "changed", "low");
        edge(4 * GIB, "changed", "critical");
        assert!(poll(6 * GIB).lines.is_empty());
        edge(9 * GIB, "recovered", "normal");
        let gone = transitions(folder.join("read.json"), BTreeMap::new(), Policy::default());
        assert_eq!(gone.lines, [r#"{"text":"","topic":"dev-a"}"#]);
        std::fs::remove_dir_all(folder).unwrap();
    }
    #[test]
    fn the_dotted_source_works_in_follows_and_live_including_one_device() {
        use crate::lookout::{sources, subs};
        let folder = std::env::temp_dir().join(format!("disk-parser-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let store = folder.join("state.sqlite");
        let dir = crate::lookout::beside(&store, ".sources");
        let source = SOURCE;
        let names = sources::names();
        assert!(names.iter().any(|name| name == source));
        let file = sources::recent_file(&dir, source);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let news = transitions(
            dir.join("cursor"),
            BTreeMap::from([
                ("dev-a".into(), volume(4 * GIB)),
                ("dev-b".into(), volume(12 * GIB)),
            ]),
            Policy::default(),
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let kept = news
            .lines
            .iter()
            .map(|line| {
                sources::Event::parse(source, line, now)
                    .unwrap()
                    .to_json()
                    .to_string()
            })
            .collect::<Vec<_>>();
        std::fs::write(file, kept.join("\n")).unwrap();
        let one = "resources.disk:dev-a";
        for follow in [
            json!({"name":"by-device","sources":[one],"filter":{"pressure":["critical"]}}),
            json!({"name":"by-field","sources":[source],"filter":{"topic":["dev-a"],"resource":["disk"]}}),
        ] {
            let test = subs::tried(&store, "lead", &follow, &names).unwrap();
            assert_eq!(test["test"]["heard"], 1, "{test}");
            subs::change(&store, "lead", None, Some(&follow), None, &names).unwrap();
            let read = subs::read_one(
                &store,
                "lead",
                None,
                follow["name"].as_str().unwrap(),
                &names,
            )
            .unwrap();
            let topics = read["now"][0]["topics"].as_array().unwrap();
            assert_eq!(topics.len(), 1);
            assert_eq!(topics[0]["topic"], "dev-a");
        }
        let one = subs::source(&store, "lead", None, one, &names).unwrap();
        assert_eq!(one["source"]["now"][0]["fields"]["pressure"], "critical");
        let data = crate::template::Data {
            store: Some(store),
            sources: crate::template::configured_sources(),
            ..Default::default()
        };
        let answer = crate::live::answer(
            "{{ source('resources.disk:dev-b').latest.fields.pressure }}",
            &data,
        )
        .unwrap();
        assert!(answer.ends_with("normal"), "{answer}");
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn status_has_one_compact_warning_only_under_pressure() {
        let policy = Policy::default();
        assert!(alert(&volume(10 * GIB), policy, false).is_none());
        let low = alert(&volume(7 * GIB), policy, false).unwrap();
        assert_eq!(low.said, "workspace disk low · 7.0 GiB free");
        let critical = alert(&volume(7 * GIB), policy, true).unwrap();
        assert_eq!(critical.said, "workspace disk critical · 7.0 GiB free");
        for width in [24, 48, 80] {
            assert!(
                crate::status::alert_lines(&critical, width)
                    .iter()
                    .all(|line| line.width() <= width)
            );
        }
    }
}
