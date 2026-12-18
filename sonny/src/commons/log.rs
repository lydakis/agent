//! A thread's file read and written as Kafka reads and writes a log
//! segment. `NAME.jsonl` holds the posts, one a line, append only, and is
//! the only truth. Beside it `NAME.idx` holds where each post starts, 8
//! bytes a post, and `NAME.head` what a listing, a post or a step on work
//! needs of the whole thread, so each costs the same in a thread of ten
//! posts as in one of a million: a page of posts is one seek and the page.
//!
//! Both are written under the commons lock with every post. One missing,
//! or saying less than the log holds (posts an older Sonny wrote, or a
//! write cut short), is made good from the log once, as Kafka rebuilds an
//! index: by whoever reads it first while nobody holds the lock, else in
//! memory until the next post writes it.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::cell::OnceCell;
use std::io::{BufRead, Read, Seek};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// What the whole thread says, as of its first `bytes` of whole lines.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Head {
    pub bytes: u64,
    pub posts: usize,
    /// The first post but its text.
    pub opening: Value,
    pub last_by: Value,
    /// When the last post was written.
    pub at: Value,
    /// Where its work stands, as [`crate::board::standing`] reads its
    /// posts; none for a thread no `open` made work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<Value>,
    /// When the work's holder last wrote there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder_at: Option<i64>,
    /// How many posts took its work.
    #[serde(default)]
    pub takes: usize,
}

impl Head {
    /// The head with `post`, which ends at byte `bytes`, added.
    fn step(&mut self, post: &Value, bytes: u64) {
        let first = self.posts == 0;
        if first {
            let mut opening = post.clone();
            opening.as_object_mut().map(|post| post.remove("text"));
            self.opening = opening;
        }
        crate::board::step(&mut self.work, post, first);
        if post["do"] == "take" {
            self.takes += 1;
        }
        let holder = self.work.as_ref().map(|work| &work["holder"]);
        self.holder_at = match holder {
            Some(holder) if holder.is_string() && post["by"] == *holder => post["at"].as_i64(),
            Some(holder) if holder.is_string() => self.holder_at,
            _ => None,
        };
        self.posts += 1;
        self.last_by = post["by"].clone();
        self.at = post["at"].clone();
        self.bytes = bytes;
    }

    pub fn title(&self) -> &Value {
        &self.opening["title"]
    }

    /// The board the thread is on: its work's, or a plain thread's.
    pub fn board(&self) -> Option<&str> {
        (self.work.as_ref().and_then(|work| work["board"].as_str()))
            .or(self.opening["board"].as_str())
    }

    /// The thread's line in a listing ([`super::summary`]).
    pub fn summary(&self, name: &str) -> Value {
        let mut summary = json!({
            "thread": name,
            "title": self.title(),
            "started_by": self.opening["by"],
            "posts": self.posts,
            "last_by": self.last_by,
            "at": self.at,
        });
        // A thread is the project's its first post was written in.
        if self.opening["project"].is_string() {
            summary["project"] = self.opening["project"].clone();
        }
        // A plain thread on a board is listed beside its work.
        if self.opening["board"].is_string() && self.opening["do"].is_null() {
            summary["board"] = self.opening["board"].clone();
        }
        if let Some(work) = &self.work {
            let mut work = work.clone();
            // When its holder last wrote there, which its board shows.
            if let Some(at) = self.holder_at.filter(|_| work["holder"].is_string()) {
                work["holder_at"] = json!(at);
            }
            summary["work"] = work;
        }
        summary[super::OPENING] = self.opening.clone();
        summary
    }
}

/// A thread's log, its head and where its posts start.
pub(crate) struct Log {
    path: PathBuf,
    pub head: Head,
    /// How many posts' starts `.idx` holds that the head agrees with.
    indexed: usize,
    /// Where each post past those starts, read from the log.
    tail: Vec<u64>,
    /// The log and its index, opened once read.
    file: OnceCell<std::fs::File>,
    index: OnceCell<std::fs::File>,
}

/// The file at `path`, opened once in `cell`.
fn opened<'a>(cell: &'a OnceCell<std::fs::File>, path: &Path) -> Result<&'a std::fs::File, String> {
    if let Some(file) = cell.get() {
        return Ok(file);
    }
    let file = std::fs::File::open(path).map_err(failed(path))?;
    Ok(cell.get_or_init(|| file))
}

fn failed(path: &Path) -> impl Fn(std::io::Error) -> String + '_ {
    move |e| format!("commons_failed: {}: {e}", path.display())
}

impl Log {
    /// The log of the thread at `path`, its `.jsonl`: `commons_not_found`
    /// when there is none. A line still being written waits for its end.
    /// Sidecars it had to make good are written under the lock: the one
    /// this thread holds, else one nobody holds.
    pub fn open(path: &Path) -> Result<Self, String> {
        let mut log = Self::read(path)?;
        if !log.tail.is_empty() {
            log.keep(Self::read);
        }
        Ok(log)
    }

    /// The log read whole from its first line, its sidecars made anew and
    /// kept as [`Log::open`] keeps them: what a read the index sent astray
    /// reads instead.
    fn whole(&self) -> Result<Self, String> {
        let log = Self::rebuilt(&self.path)?;
        // Kept apart: what it says is read from memory, never the index.
        if let Ok(mut kept) = Self::rebuilt(&self.path) {
            kept.keep(Self::rebuilt);
        }
        Ok(log)
    }

    /// [`Log::whole`], writing nothing.
    fn rebuilt(path: &Path) -> Result<Self, String> {
        let len = std::fs::metadata(path).map_err(failed(path))?.len();
        let mut log = Self::new(path);
        log.catch_up(len)?;
        Ok(log)
    }

    /// What this read folded in written for the next, under the lock this
    /// thread holds, else one nobody holds, read `again` under it.
    fn keep(&mut self, again: fn(&Path) -> Result<Self, String>) {
        let Some(dir) = self.path.parent() else {
            return;
        };
        if super::held(dir) {
            let _ = self.write();
        } else if let Ok(lock) = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.join(".lock"))
            && lock.try_lock().is_ok()
            && let Ok(mut fresh) = again(&self.path)
        {
            let _ = fresh.write();
        }
    }

    /// [`Log::open`], writing nothing.
    fn read(path: &Path) -> Result<Self, String> {
        // The head before the log's length, so a head written meanwhile
        // never says more than the length read.
        let head = std::fs::read(path.with_extension("head"))
            .ok()
            .and_then(|text| serde_json::from_slice::<Head>(&text).ok());
        let len = match std::fs::metadata(path) {
            Ok(meta) => meta.len(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!(
                    "commons_not_found: no thread {}",
                    path.file_stem().unwrap_or_default().to_string_lossy()
                ));
            }
            Err(e) => return Err(failed(path)(e)),
        };
        let starts = std::fs::metadata(path.with_extension("idx")).map_or(0, |m| m.len() / 8);
        let head = head.filter(|head| head.bytes <= len && head.posts as u64 <= starts);
        let mut log = Log {
            path: path.to_owned(),
            indexed: head.as_ref().map_or(0, |head| head.posts),
            head: head.unwrap_or_default(),
            tail: Vec::new(),
            file: OnceCell::new(),
            index: OnceCell::new(),
        };
        if log.head.bytes < len {
            log.catch_up(len)?;
        }
        Ok(log)
    }

    /// A thread not yet written, at `path`.
    pub fn new(path: &Path) -> Self {
        Log {
            path: path.to_owned(),
            head: Head::default(),
            indexed: 0,
            tail: Vec::new(),
            file: OnceCell::new(),
            index: OnceCell::new(),
        }
    }

    /// The whole lines past the head, up to `len`, added to it.
    fn catch_up(&mut self, len: u64) -> Result<(), String> {
        let mut file = std::fs::File::open(&self.path).map_err(failed(&self.path))?;
        file.seek(std::io::SeekFrom::Start(self.head.bytes))
            .map_err(failed(&self.path))?;
        let mut lines = std::io::BufReader::new(file.take(len - self.head.bytes));
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = (lines.read_until(b'\n', &mut line)).map_err(failed(&self.path))?;
            if read == 0 || line.last() != Some(&b'\n') {
                return Ok(());
            }
            let start = self.head.bytes;
            let end = start + read as u64;
            if line.iter().all(u8::is_ascii_whitespace) {
                self.head.bytes = end;
                continue;
            }
            let post: Value = serde_json::from_slice(&line)
                .map_err(|e| format!("commons_failed: {}: {e}", self.path.display()))?;
            self.tail.push(start);
            self.head.step(&post, end);
        }
    }

    pub fn posts(&self) -> usize {
        self.head.posts
    }

    /// Where post `n` starts.
    fn start(&self, n: usize) -> Result<u64, String> {
        if n >= self.indexed {
            return Ok(self.tail[n - self.indexed]);
        }
        let index = self.path.with_extension("idx");
        let file = opened(&self.index, &index)?;
        let mut start = [0; 8];
        (file.read_exact_at(&mut start, n as u64 * 8)).map_err(failed(&index))?;
        Ok(u64::from_le_bytes(start))
    }

    /// Where post `n` starts and its line, if the index points at one
    /// whole line inside the log: none when it points anywhere else. Read
    /// a block at a time up to the line's end, so an index astray costs
    /// no more than the line it points at.
    fn line(&self, n: usize) -> Result<Option<(u64, Vec<u8>)>, String> {
        const BLOCK: u64 = 4096;
        let start = self.start(n)?;
        let end = match n + 1 < self.posts() {
            true => self.start(n + 1)?,
            false => self.head.bytes,
        };
        if start >= end || end > self.head.bytes {
            return Ok(None);
        }
        let file = opened(&self.file, &self.path)?;
        let mut block = [0; BLOCK as usize];
        // The bytes from `at`, a block at most, never past the span.
        let read = |at: u64, block: &mut [u8; BLOCK as usize]| -> Result<usize, String> {
            let len = BLOCK.min(end - at) as usize;
            (file.read_exact_at(&mut block[..len], at)).map_err(failed(&self.path))?;
            Ok(len)
        };
        if start > 0 {
            let mut before = [0];
            (file.read_exact_at(&mut before, start - 1)).map_err(failed(&self.path))?;
            if before[0] != b'\n' {
                return Ok(None);
            }
        }
        // The line, to its newline.
        let (mut line, mut at) = (Vec::new(), start);
        while at < end {
            let len = read(at, &mut block)?;
            let bytes = &block[..len];
            match bytes.iter().position(|&byte| byte == b'\n') {
                Some(last) => {
                    line.extend_from_slice(&bytes[..=last]);
                    break;
                }
                None => line.extend_from_slice(bytes),
            }
            at += bytes.len() as u64;
        }
        // Then only blank lines to the next post.
        let mut at = start + line.len() as u64;
        if line.last() != Some(&b'\n') {
            return Ok(None);
        }
        while at < end {
            let len = read(at, &mut block)?;
            let bytes = &block[..len];
            if !bytes.iter().all(u8::is_ascii_whitespace) {
                return Ok(None);
            }
            at += bytes.len() as u64;
        }
        Ok(Some((start, line)))
    }

    /// [`Log::line`], from the log read whole when the index is astray.
    fn checked(&self, n: usize) -> Result<(u64, Vec<u8>), String> {
        match self.line(n)? {
            Some(line) => Ok(line),
            None if self.indexed > 0 => self.whole()?.checked(n),
            None => Err(format!(
                "commons_failed: {}: no post {n}",
                self.path.display()
            )),
        }
    }

    /// Post `n`, from 0.
    pub fn post(&self, n: usize) -> Result<Value, String> {
        let (_, line) = self.checked(n)?;
        match serde_json::from_slice(&line) {
            Ok(post) => Ok(post),
            // One whole line, but not a post's.
            Err(_) if self.indexed > 0 => self.whole()?.post(n),
            Err(e) => Err(format!("commons_failed: {}: {e}", self.path.display())),
        }
    }

    /// The lines of the posts from `from` on, read as they are taken.
    pub fn lines(
        &self,
        from: usize,
    ) -> Result<impl Iterator<Item = Result<Vec<u8>, String>>, String> {
        let start = match from < self.posts() {
            true => self.checked(from)?.0,
            false => self.head.bytes,
        };
        let mut file = std::fs::File::open(&self.path).map_err(failed(&self.path))?;
        file.seek(std::io::SeekFrom::Start(start))
            .map_err(failed(&self.path))?;
        let path = self.path.clone();
        let lines = std::io::BufReader::new(file.take(self.head.bytes - start)).split(b'\n');
        Ok(lines
            .map(move |line| line.map_err(failed(&path)))
            .filter(|line| {
                !line
                    .as_ref()
                    .is_ok_and(|line| line.iter().all(u8::is_ascii_whitespace))
            }))
    }

    /// The posts from `from` on, read as they are taken.
    pub fn from(&self, from: usize) -> Result<impl Iterator<Item = Result<Value, String>>, String> {
        let path = self.path.clone();
        Ok(self.lines(from)?.map(move |line| {
            serde_json::from_slice(&line?)
                .map_err(|e| format!("commons_failed: {}: {e}", path.display()))
        }))
    }

    /// `post` added to the thread, its start to `.idx` and the head
    /// rewritten, under the lock the caller holds.
    pub fn append(&mut self, post: &Value) -> Result<(), String> {
        // A line a writer was cut off in is cut off, as Kafka cuts a
        // segment's torn tail, so the post goes on after the last whole one.
        if std::fs::metadata(&self.path).is_ok_and(|log| log.len() > self.head.bytes) {
            let file = std::fs::OpenOptions::new().write(true).open(&self.path);
            (file.and_then(|log| log.set_len(self.head.bytes))).map_err(failed(&self.path))?;
        }
        let end = super::append(&self.path, post)?;
        self.tail.push(end - post.to_string().len() as u64 - 1);
        self.head.step(post, end);
        // The post is in: sidecars not written now are made good from the
        // log by the next read.
        let _ = self.write();
        Ok(())
    }

    /// The starts past `.idx`'s written there, then the head: the index
    /// in place, or anew when it held none the head agreed with, so a
    /// reader never finds it emptied.
    fn write(&mut self) -> Result<(), String> {
        let index = self.path.with_extension("idx");
        let starts: Vec<u8> = (self.tail.iter())
            .flat_map(|start| start.to_le_bytes())
            .collect();
        if self.indexed == 0 {
            replace(&index, &starts)?;
            self.index = OnceCell::new();
        } else {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .mode(0o600)
                .open(&index)
                .map_err(failed(&index))?;
            let at = self.indexed as u64 * 8;
            (file.write_all_at(&starts, at)).map_err(failed(&index))?;
            (file.set_len(at + starts.len() as u64)).map_err(failed(&index))?;
        }
        self.indexed += self.tail.len();
        self.tail.clear();
        let head = serde_json::to_vec(&self.head).unwrap_or_default();
        replace(&self.path.with_extension("head"), &head)
    }
}

/// `path` written anew as `bytes`, by rename, so a reader finds the old
/// or the new whole; not synced, since the log makes either good again.
fn replace(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let temporary = path.with_extension(format!(
        "{}.{}",
        path.extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default(),
        std::process::id()
    ));
    let written = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)?;
        std::io::Write::write_all(&mut file, bytes)?;
        std::fs::rename(&temporary, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written.map_err(failed(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sonny-log-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("t.jsonl")
    }

    /// A thread's line in a listing as Sonny read it before the head: its
    /// whole file, the work from its marked lines, the holder's last post
    /// found by its `"by":` in the text.
    fn summary_of(name: &str, text: &[u8]) -> Option<Value> {
        let all: Vec<&[u8]> = (text.split(|b| *b == b'\n'))
            .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
            .collect();
        let first: Value = serde_json::from_slice(all.first()?).ok()?;
        let last: Value = serde_json::from_slice(all.last()?).ok()?;
        let posts: Vec<Value> = (all.iter())
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        let mut summary = json!({"thread": name, "title": first["title"],
            "started_by": first["by"], "posts": all.len(), "last_by": last["by"], "at": last["at"]});
        if first["project"].is_string() {
            summary["project"] = first["project"].clone();
        }
        if first["board"].is_string() && first["do"].is_null() {
            summary["board"] = first["board"].clone();
        }
        if let Some(mut item) = crate::board::standing(&posts) {
            if let Some(holder) = item["holder"].as_str() {
                let by = format!("\"by\":{}", json!(holder));
                let wrote = (all.iter().rev())
                    .find(|line| line.windows(by.len()).any(|w| w == by.as_bytes()))
                    .and_then(|line| serde_json::from_slice::<Value>(line).ok());
                if let Some(at) = wrote.as_ref().and_then(|post| post["at"].as_i64()) {
                    item["holder_at"] = json!(at);
                }
            }
            summary["work"] = item;
        }
        let mut opening = first;
        opening.as_object_mut().map(|post| post.remove("text"));
        summary[super::super::OPENING] = opening;
        Some(summary)
    }

    /// Posts of every kind a thread holds, from `seed`: talk, and every
    /// step on work with the fields that change it.
    fn posts(seed: u64, count: usize) -> Vec<Value> {
        let mut state = seed | 1;
        let mut next = |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        let by = ["a.x", "a.y", "b.z"];
        let verbs = ["open", "take", "drop", "done", "pause", "fail", "set"];
        (0..count)
            .map(|n| {
                let mut post = json!({"by": by[next(3) as usize], "at": n as i64 + 1});
                if next(4) > 0 {
                    post["text"] = json!(format!("post {n} says \"by\": and \\n {}", next(1000)));
                }
                if n == 0 {
                    post["title"] = json!("A thread");
                    post["project"] = json!("a");
                }
                if next(2) == 0 {
                    let verb = verbs[next(verbs.len() as u64) as usize];
                    post["do"] = json!(verb);
                    if verb == "open" {
                        post["board"] = json!("a/b");
                        if next(2) == 0 {
                            post["title"] = json!(format!("Short {n}"));
                        }
                    }
                    if next(3) == 0 {
                        let value = match next(2) {
                            0 => Value::Null,
                            _ => json!(format!("v{n}")),
                        };
                        post["labels"] = json!({"area": value});
                    }
                    if next(4) == 0 {
                        post["needs"] = json!([format!("t{}", next(3))]);
                    }
                    if next(4) == 0 {
                        post["for"] = match next(2) {
                            0 => json!([]),
                            _ => json!(["a.x"]),
                        };
                    }
                    if verb == "done" && next(2) == 0 {
                        post["commit"] = json!("abc");
                    }
                    if next(3) == 0 {
                        post["by_id"] = json!(next(5) as i64);
                    }
                } else if n == 0 && next(2) == 0 {
                    post["board"] = json!("a/b");
                }
                post
            })
            .collect()
    }

    fn read_all(log: &Log) -> Vec<Value> {
        log.from(0).unwrap().map(Result::unwrap).collect()
    }

    #[test]
    fn the_head_and_index_say_what_reading_the_whole_thread_says() {
        for seed in 1..=60 {
            let path = thread(&format!("property-{seed}"));
            let posts = posts(seed, 1 + seed as usize % 40);
            let mut log = Log::new(&path);
            for (n, post) in posts.iter().enumerate() {
                log.append(post).unwrap();
                let opened = Log::open(&path).unwrap();
                assert_eq!(opened.head, log.head, "seed {seed} post {n}");
                let text = std::fs::read(&path).unwrap();
                assert_eq!(
                    Some(opened.head.summary("t")),
                    summary_of("t", &text),
                    "seed {seed} post {n}"
                );
                assert_eq!(opened.head.work, crate::board::standing(&posts[..=n]));
            }
            let opened = Log::open(&path).unwrap();
            assert_eq!(read_all(&opened), posts);
            for n in 0..posts.len() {
                assert_eq!(opened.post(n).unwrap(), posts[n], "seed {seed} post {n}");
                let from: Vec<Value> = opened.from(n).unwrap().map(Result::unwrap).collect();
                assert_eq!(from, posts[n..], "seed {seed} from {n}");
            }
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
    }

    #[test]
    fn a_head_or_index_lost_or_behind_is_made_good_from_the_log() {
        let path = thread("recovery");
        let posts = posts(7, 30);
        let mut log = Log::new(&path);
        for post in &posts[..20] {
            log.append(post).unwrap();
        }
        let whole = |path: &Path| {
            let log = Log::open(path).unwrap();
            let posts: Vec<Value> = (0..log.posts()).map(|n| log.post(n).unwrap()).collect();
            (log.head.clone(), posts, read_all(&log))
        };
        let good = whole(&path);
        let (head, index) = (path.with_extension("head"), path.with_extension("idx"));
        let breaks: [&dyn Fn(); 5] = [
            &|| std::fs::remove_file(&head).unwrap(),
            &|| std::fs::remove_file(&index).unwrap(),
            &|| std::fs::write(&head, b"{not json").unwrap(),
            &|| {
                let len = std::fs::metadata(&index).unwrap().len();
                let file = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&index)
                    .unwrap();
                file.set_len(len / 2).unwrap();
            },
            // An index longer than the head says: written, the head not.
            &|| {
                let mut file = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&index)
                    .unwrap();
                std::io::Write::write_all(&mut file, &999u64.to_le_bytes()).unwrap();
            },
        ];
        for (n, broken) in breaks.iter().enumerate() {
            let saved = (
                std::fs::read(&head).unwrap(),
                std::fs::read(&index).unwrap(),
            );
            broken();
            assert_eq!(whole(&path), good, "break {n}");
            // The next post writes both good again.
            let mut log = Log::open(&path).unwrap();
            log.append(&json!({"by": "a.x", "at": 99, "text": "after"}))
                .unwrap();
            let after = whole(&path);
            assert_eq!(after.0.posts, good.0.posts + 1, "break {n}");
            assert_eq!(after.1[..good.1.len()], good.1[..], "break {n}");
            assert_eq!(after.1, after.2, "break {n}");
            assert_eq!(
                Log::open(&path).unwrap().indexed,
                after.0.posts,
                "break {n}"
            );
            // Back to the twenty posts, sidecars and all.
            let text = std::fs::read(&path).unwrap();
            let cut =
                text.len() - format!("{}\n", json!({"by": "a.x", "at": 99, "text": "after"})).len();
            std::fs::write(&path, &text[..cut]).unwrap();
            std::fs::write(&head, &saved.0).unwrap();
            std::fs::write(&index, &saved.1).unwrap();
            assert_eq!(whole(&path), good, "break {n} restored");
        }
        // Posts written past the head, as an older Sonny writes them, and
        // half a line still being written, which waits for its end.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        for post in &posts[20..] {
            std::io::Write::write_all(&mut file, format!("{post}\n").as_bytes()).unwrap();
        }
        std::io::Write::write_all(&mut file, br#"{"by":"a.x","at":1,"te"#).unwrap();
        let log = Log::open(&path).unwrap();
        assert_eq!(read_all(&log), posts);
        assert_eq!(log.head.work, crate::board::standing(&posts));
        assert_eq!(log.post(25).unwrap(), posts[25]);
        assert_eq!(
            Some(log.head.summary("t")),
            summary_of(
                "t",
                &std::fs::read(&path).unwrap()[..log.head.bytes as usize]
            )
        );
        // What a reader made good is written for the next, whether nobody
        // held the lock or its own thread did.
        let dir = path.parent().unwrap();
        drop(super::super::lock(dir).unwrap()); // its file, as a commons has
        Log::open(&path).unwrap();
        assert_eq!(Log::read(&path).unwrap().indexed, posts.len());
        std::fs::remove_file(&head).unwrap();
        let held = super::super::lock(dir).unwrap();
        Log::open(&path).unwrap();
        assert_eq!(Log::read(&path).unwrap().indexed, posts.len());
        drop(held);
        // The half line was a writer cut off: the next post goes on after
        // the last whole one, and the thread reads whole from the log alone.
        let after = json!({"by": "a.x", "at": 100, "text": "after the cut"});
        Log::open(&path).unwrap().append(&after).unwrap();
        std::fs::remove_file(&head).unwrap();
        std::fs::remove_file(&index).unwrap();
        let log = Log::open(&path).unwrap();
        assert_eq!(read_all(&log), [&posts[..], &[after]].concat());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_index_of_the_right_length_but_astray_is_made_good_from_the_log() {
        let path = thread("astray");
        drop(super::super::lock(path.parent().unwrap()).unwrap()); // as a commons has
        let posts = posts(11, 20);
        let mut log = Log::new(&path);
        for post in &posts {
            log.append(post).unwrap();
        }
        let index = path.with_extension("idx");
        let good = std::fs::read(&index).unwrap();
        let entry = |n: usize| u64::from_le_bytes(good[n * 8..n * 8 + 8].try_into().unwrap());
        let set = |bytes: &mut Vec<u8>, n: usize, at: u64| {
            bytes[n * 8..n * 8 + 8].copy_from_slice(&at.to_le_bytes());
        };
        type Astray<'a> = &'a dyn Fn(&mut Vec<u8>);
        let astray: [Astray; 5] = [
            &|bytes| bytes.fill(0xff),
            &|bytes| bytes.fill(0),
            &|bytes| set(bytes, 5, entry(5) + 3),
            &|bytes| {
                set(bytes, 3, entry(4));
                set(bytes, 4, entry(3));
            },
            &|bytes| set(bytes, 7, entry(9)),
        ];
        for (n, astray) in astray.iter().enumerate() {
            // Under this thread's lock, so the index is written good again
            // for certain: a lock nobody holds can still read as taken for
            // a moment on macOS, while a process another test starts holds
            // a copy of its file. (The other test covers that path.)
            let _held = super::super::lock(path.parent().unwrap()).unwrap();
            let mut bytes = good.clone();
            astray(&mut bytes);
            std::fs::write(&index, &bytes).unwrap();
            let log = Log::open(&path).unwrap();
            for (k, post) in posts.iter().enumerate() {
                assert_eq!(&log.post(k).unwrap(), post, "astray {n}, post {k}");
            }
            std::fs::write(&index, &bytes).unwrap();
            let log = Log::open(&path).unwrap();
            for from in [0, 3, 5, 7, 19] {
                let read: Vec<Value> = log.from(from).unwrap().map(Result::unwrap).collect();
                assert_eq!(read, posts[from..], "astray {n}, from {from}");
            }
            assert_eq!(std::fs::read(&index).unwrap(), good, "astray {n} made good");
        }
        // An index pointing one post's line across most of a long thread
        // costs the reader that line, not the span.
        let long = path.with_file_name("long.jsonl");
        let mut log = Log::new(&long);
        let text = "x".repeat(2000);
        for at in 0..2000 {
            log.append(&json!({"by": "a.x", "at": at, "text": text}))
                .unwrap();
        }
        let long_index = long.with_extension("idx");
        let mut bytes = std::fs::read(&long_index).unwrap();
        let far = bytes[1999 * 8..2000 * 8].to_vec();
        bytes[8..16].copy_from_slice(&far);
        std::fs::write(&long_index, &bytes).unwrap();
        let log = Log::open(&long).unwrap();
        #[cfg(target_os = "linux")]
        let read = || -> u64 {
            let io = std::fs::read_to_string("/proc/thread-self/io").unwrap();
            let rchar = io.lines().find_map(|line| line.strip_prefix("rchar: "));
            rchar.unwrap().parse().unwrap()
        };
        #[cfg(target_os = "linux")]
        let before = read();
        assert_eq!(log.line(0).unwrap(), None);
        #[cfg(target_os = "linux")]
        assert!(read() - before < 3 * 4096, "read {}", read() - before);
        assert_eq!(log.post(0).unwrap()["at"], 0);
        assert_eq!(log.post(1).unwrap()["at"], 1);
        // Blank lines after a post are its own, not an index astray.
        std::io::Write::write_all(
            &mut std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap(),
            b"\n \n",
        )
        .unwrap();
        let after = json!({"by": "a.x", "at": 100, "text": "after blank lines"});
        Log::open(&path).unwrap().append(&after).unwrap();
        let log = Log::open(&path).unwrap();
        assert!(log.line(19).unwrap().is_some());
        assert_eq!(log.post(19).unwrap(), posts[19]);
        assert_eq!(log.post(20).unwrap(), after);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
