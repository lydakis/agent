//! A replacement program, not an ordinary switch. The active draft is
//! first and says exactly how many records follow. Each is independently
//! bounded; an incomplete file cannot masquerade as a smaller terminal.
//! Unbound text stays recoverable in the file, never in a bot's composer.
use super::{App, Draft, Drafts, Identity, Quote, SAVED_BYTES, attach, attachments, prompt};
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, BufWriter, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

// The active composer may be larger than one send (quotes, long paste).
// Reserve it the same space as all saved drafts together. JSON adds
// escaping and picture encoding. Stop rather than truncate either budget.
const FILE_BYTES: u64 = 32 << 20;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Picture {
    media_type: String,
    data: String,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Active,
    Saved,
    Lookup,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    text: String,
    #[serde(deserialize_with = "limited")]
    pictures: Vec<Option<Picture>>,
    #[serde(default, deserialize_with = "limited")]
    quotes: Vec<Quote>,
    owner: Option<Identity>,
    name: Option<String>,
    kind: Option<Kind>,
    cursor: Option<(usize, Option<usize>)>,
    #[serde(default)]
    more: usize,
}

// A short array element (especially null) must not amplify a small file
// into an arbitrarily large vector of slots.
fn limited<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<T>, D::Error> {
    struct List<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for List<T> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("draft attachments")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
            let mut values = Vec::new();
            while let Some(value) = seq.next_element()? {
                if values.len() >= SAVED_BYTES / std::mem::size_of::<T>() {
                    return Err(serde::de::Error::custom("too many attachments"));
                }
                values.push(value);
            }
            Ok(values)
        }
    }
    d.deserialize_seq(List(std::marker::PhantomData))
}

impl Record {
    fn new(
        owner: &Identity,
        name: &str,
        kind: Kind,
        input: &prompt::Prompt,
        pictures: &[Option<attach::Picture>],
        quotes: &[Quote],
    ) -> Result<Self, String> {
        if input.len() + attachments(pictures, quotes) + name.len() > SAVED_BYTES {
            return Err("draft too large for automatic upgrade".into());
        }
        let pictures = pictures
            .iter()
            .enumerate()
            .map(|(at, p)| {
                p.as_ref()
                    .filter(|_| input.contains(&attach::placeholder(at + 1)))
                    .map(|p| Picture {
                        media_type: p.media_type.into(),
                        data: base64::engine::general_purpose::STANDARD.encode(&p.data),
                    })
            })
            .collect();
        Ok(Self {
            text: input.to_string(),
            pictures,
            quotes: quotes.to_vec(),
            owner: Some(owner.clone()),
            name: Some(name.into()),
            kind: Some(kind),
            cursor: Some(input.position()),
            more: 0,
        })
    }

    fn unpack(self, who: &Identity) -> Result<(Identity, Kind, Draft), String> {
        let owner = self
            .owner
            .ok_or("unbound draft: copy the text from the private file")?;
        if owner.0 != who.0 || owner.1 <= 0 {
            return Err("draft belongs to another store or agent".into());
        }
        let bound = self
            .name
            .filter(|name| !name.is_empty())
            .ok_or("missing draft name")?;
        let kind = self.kind.ok_or("missing draft destination")?;
        let (at, anchor) = self.cursor.ok_or("missing draft cursor")?;
        let mut input = prompt::Prompt::default();
        input.set(&self.text);
        input.select(anchor.unwrap_or(at), at);
        if anchor.is_none() {
            input.unselect();
        }
        if input.position() != (at, anchor) {
            return Err("invalid draft cursor".into());
        }
        let mut pictures = Vec::new();
        for slot in self.pictures {
            pictures.push(match slot {
                Some(p) => {
                    let media_type = ["image/png", "image/jpeg", "image/gif", "image/webp"]
                        .into_iter()
                        .find(|m| *m == p.media_type)
                        .ok_or("unknown picture type")?;
                    let mut data = base64::engine::general_purpose::STANDARD
                        .decode(p.data)
                        .map_err(|_| "invalid picture")?;
                    if data.len() > attach::MOST_BYTES {
                        return Err("oversized picture".into());
                    }
                    data.shrink_to_fit();
                    Some(attach::Picture { media_type, data })
                }
                None => None,
            });
        }
        let mut draft = Draft {
            bound,
            input,
            pictures,
            quotes: self.quotes,
        };
        draft.quotes.iter_mut().for_each(|q| q.said.shrink_to_fit());
        if draft.bytes() > SAVED_BYTES {
            return Err("oversized draft".into());
        }
        Ok((owner, kind, draft))
    }
}

fn read(reader: impl BufRead, who: &Identity, name: &str) -> Result<(Draft, Drafts), String> {
    let mut records = reader.lines().map(|line| {
        let line = line.map_err(|e| e.to_string())?;
        serde_json::from_str::<Record>(&line)
            .map_err(|_| "incomplete or damaged draft file".to_string())
    });
    let first = records.next().ok_or("empty draft file")??;
    let more = first.more;
    let (owner, kind, active) = first.unpack(who)?;
    if owner != *who || kind != Kind::Active || active.bound != name {
        return Err("draft belongs to another agent".into());
    }
    let mut drafts = Drafts::default();
    for _ in 0..more {
        let record = records.next().ok_or("incomplete draft file")??;
        if record.more != 0 {
            return Err("unexpected draft header".into());
        }
        let (owner, kind, draft) = record.unpack(who)?;
        if draft.empty() {
            return Err("empty saved draft".into());
        }
        drafts.bytes += draft.bytes();
        if drafts.bytes > SAVED_BYTES {
            return Err("too many saved drafts".into());
        }
        let prior = match kind {
            Kind::Saved if owner != *who => drafts.saved.insert(owner, draft),
            Kind::Lookup => drafts
                .unresolved
                .insert((owner, draft.bound.clone()), draft),
            _ => return Err("duplicate active draft".into()),
        };
        if prior.is_some() {
            return Err("duplicate draft".into());
        }
    }
    if records.next().is_some() {
        return Err("extra draft record".into());
    }
    Ok((active, drafts))
}

fn file_name(store: &Path, nanos: u128) -> PathBuf {
    let mut path = store.as_os_str().to_owned();
    path.push(format!(".draft-{}-{nanos}", std::process::id()));
    path.into()
}
fn create(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}
fn open(store: &Path, path: &Path) -> io::Result<File> {
    let suffix = path
        .as_os_str()
        .as_encoded_bytes()
        .strip_prefix(store.as_os_str().as_encoded_bytes())
        .and_then(|s| s.strip_prefix(b".draft-"))
        .and_then(|s| std::str::from_utf8(s).ok())
        .and_then(|s| s.split_once('-'));
    if !suffix
        .is_some_and(|(pid, nanos)| pid.parse::<u32>().is_ok() && nanos.parse::<u128>().is_ok())
    {
        return Err(io::Error::other("unexpected draft path"));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    file.try_lock().map_err(io::Error::other)?;
    let meta = file.metadata()?;
    // SAFETY: geteuid has no arguments or preconditions.
    let uid = unsafe { libc::geteuid() };
    if !meta.is_file()
        || meta.uid() != uid
        || meta.nlink() != 1
        || meta.mode() & 0o777 != 0o600
        || meta.len() > FILE_BYTES
    {
        return Err(io::Error::other("not a bounded private draft file"));
    }
    Ok(file)
}
fn remove(path: &Path, file: &File) -> io::Result<()> {
    let at = fs::symlink_metadata(path)?;
    let own = file.metadata()?;
    if (at.dev(), at.ino()) != (own.dev(), own.ino()) {
        return Err(io::Error::other("draft file replaced"));
    }
    fs::remove_file(path)
}

/// Dropping before the first complete frame leaves the file recoverable.
pub(crate) struct Installed {
    path: PathBuf,
    file: File,
}
impl Installed {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn finish(self) -> Result<(), String> {
        remove(&self.path, &self.file)
            .map_err(|e| format!("draft restored; remove {}: {e}", self.path.display()))
    }
}

impl App {
    /// Cancel the operation, not the words. In particular a held
    /// /switch must not turn the following Enter into a source send.
    pub(crate) fn prepare_upgrade_input(&mut self) {
        self.send_waiting = None;
        for event in std::mem::take(&mut self.typed_ahead) {
            if let Some(lookup) = self.lookup.as_mut() {
                lookup.edit(event);
            } else if crate::is_letter(&event)
                && let crate::Event::Key(event) = event
                && let crate::KeyCode::Char(c) = event.code
            {
                self.input.insert(c.encode_utf8(&mut [0; 4]));
            } else if let crate::Event::Paste(text) = event {
                self.input
                    .insert(&text.replace("\r\n", "\n").replace('\r', "\n"));
            }
        }
        if self.lookup.is_some() {
            self.stay_here();
            self.quit = true;
        }
    }

    pub(crate) fn draw_recovery(&mut self, frame: &mut ratatui::Frame<'_>) {
        use crate::{Line, Paragraph, Rect};
        let area = frame.area();
        if area.width < 4 || area.height < 2 {
            return;
        }
        let width = area.width as usize;
        let action = if !self.upgraded {
            "check the private draft file · esc back"
        } else if self.reopen_on.is_some() {
            "retrying upgrade"
        } else if self.retry_upgrade.is_some() {
            "ctrl+l retry upgrade · keep this window open"
        } else {
            "keep this window open · drafts not saved"
        };
        let mut why = crate::transcript::wrap_cell(
            Line::from(self.upgrade_problem.clone().unwrap_or_default()),
            width,
        );
        let keys = crate::transcript::wrap_cell(Line::from(action), width);
        let used = keys.len().min(area.height as usize - 1);
        let text = area.height as usize - used;
        why.truncate(text - 1);
        let room = text - why.len();
        let typed = crate::typed(width);
        let layout = self.input.layout(typed);
        let (row, col) = self.input.cursor(&layout);
        let first = layout.len().saturating_sub(room).min(row);
        let shown = &layout[first..(first + room).min(layout.len())];
        let at = text - shown.len();
        let input = Rect::new(0, at as u16, area.width, shown.len() as u16);
        self.composer_at = Some((input, first, typed));
        frame.render_widget(Paragraph::new(why), area);
        let selected = self.input.selection();
        let marks = self.input.marks(shown[0].start..shown[shown.len() - 1].end);
        let rows: Vec<_> = shown
            .iter()
            .map(|part| {
                let mut spans = vec![crate::Span::raw(if part.start == 0 {
                    "› "
                } else {
                    "  "
                })];
                spans.extend(prompt::spans(
                    &self.input,
                    part.start..part.end,
                    &marks,
                    selected.as_ref(),
                ));
                Line::from(spans)
            })
            .collect();
        frame.render_widget(Paragraph::new(rows), input);
        frame.render_widget(
            Paragraph::new(keys),
            Rect::new(0, text as u16, area.width, used as u16),
        );
        frame.set_cursor_position((col.min(width - 1) as u16, (at + row - first) as u16));
    }

    pub(crate) fn recovery_key(&mut self, event: crate::Event) {
        use crate::{Event, KeyCode, KeyEventKind, KeyModifiers};
        match &event {
            Event::Mouse(mouse) => {
                self.composer_mouse(mouse);
            }
            Event::Resize(_, _) | Event::FocusGained => self.stale = true,
            Event::Key(key)
                if key.kind == KeyEventKind::Press
                    && key.modifiers == KeyModifiers::CONTROL
                    && key.code == KeyCode::Char('l') =>
            {
                self.stale = true;
                if self.upgrade_visible
                    && let Some(program) = self.retry_upgrade.take()
                {
                    self.upgrade_visible = false;
                    self.reopen_on = Some(program);
                    self.quit = true;
                }
            }
            Event::Key(key)
                if key.kind == KeyEventKind::Press
                    && key.modifiers == KeyModifiers::CONTROL
                    && key.code == KeyCode::Char('c') =>
            {
                if self.blank() {
                    self.quit = true;
                } else {
                    self.discard();
                }
            }
            Event::Key(key)
                if key.kind == KeyEventKind::Press
                    && key.modifiers == KeyModifiers::CONTROL
                    && key.code == KeyCode::Char('d')
                    && self.blank() =>
            {
                self.quit = true
            }
            Event::Key(_) | Event::Paste(_) => {
                let mut editor = super::Opening::new(
                    String::new(),
                    Draft {
                        input: std::mem::take(&mut self.input),
                        ..Draft::default()
                    },
                );
                editor.limit = SAVED_BYTES;
                editor.edit(event);
                self.input = editor.draft.input;
            }
            _ => {}
        }
    }

    pub(crate) fn save_upgrade(&mut self) -> Result<Option<PathBuf>, String> {
        let more = self.drafts.saved.len() + self.drafts.unresolved.len();
        if self.input.is_empty() && self.quotes.is_empty() && more == 0 {
            return Ok(None);
        }
        let who = self.recipient.as_ref().ok_or("cannot verify draft owner")?;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_nanos();
        let path = file_name(&self.options.store, nanos);
        if path.to_str().is_none() {
            return Err("draft path is not UTF-8".into());
        }
        let file = create(&path).map_err(|e| e.to_string())?;
        let write = || -> Result<(), String> {
            let mut out = BufWriter::new(&file);
            let mut left = FILE_BYTES;
            let mut put = |record: Record| -> Result<(), String> {
                let line = serde_json::to_vec(&record).map_err(|e| e.to_string())?;
                left = left
                    .checked_sub(line.len() as u64 + 1)
                    .ok_or("draft file too large")?;
                out.write_all(&line)
                    .and_then(|()| out.write_all(b"\n"))
                    .map_err(|e| e.to_string())
            };
            let mut active = Record::new(
                who,
                &self.bot,
                Kind::Active,
                &self.input,
                &self.pictures,
                &self.quotes,
            )?;
            active.more = more;
            put(active)?;
            for (owner, draft) in &self.drafts.saved {
                put(Record::new(
                    owner,
                    &draft.bound,
                    Kind::Saved,
                    &draft.input,
                    &draft.pictures,
                    &draft.quotes,
                )?)?;
            }
            for ((owner, name), draft) in &self.drafts.unresolved {
                put(Record::new(
                    owner,
                    name,
                    Kind::Lookup,
                    &draft.input,
                    &draft.pictures,
                    &draft.quotes,
                )?)?;
            }
            out.flush()
                .and_then(|()| file.sync_all())
                .map_err(|e| e.to_string())?;
            let check = open(&self.options.store, &path).map_err(|e| e.to_string())?;
            let meta = check.metadata().map_err(|e| e.to_string())?;
            let original = file.metadata().map_err(|e| e.to_string())?;
            if (meta.dev(), meta.ino(), meta.len())
                != (original.dev(), original.ino(), FILE_BYTES - left)
            {
                return Err("draft file changed while writing".into());
            }
            read(BufReader::new(check.take(FILE_BYTES)), who, &self.bot)?;
            Ok(())
        };
        if let Err(error) = write() {
            if let Err(cleanup) = remove(&path, &file) {
                // Do not offer a second file until we know the first
                // one was removed. Keep all words in the old window.
                self.reopen_on = None;
                return Err(format!("{error}; check {}: {cleanup}", path.display()));
            }
            return Err(error);
        }
        Ok(Some(path))
    }

    pub(crate) fn restore_upgrade(&mut self, path: &Path) -> Result<Installed, String> {
        let who = self.recipient.as_ref().ok_or("cannot verify draft owner")?;
        let file = open(&self.options.store, path).map_err(|e| e.to_string())?;
        let (active, drafts) = read(BufReader::new((&file).take(FILE_BYTES)), who, &self.bot)?;
        self.drafts = drafts;
        active.land(self);
        Ok(Installed {
            path: path.to_owned(),
            file,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn a_second_exec_replaces_only_the_update_notice() {
        let args = [
            "--agent",
            "b",
            "--updated-from",
            "1",
            "--draft-file",
            "kept",
            "--reopened",
        ];
        let forwarded = crate::update_args(args.into_iter().map(std::ffi::OsString::from));
        assert_eq!(
            forwarded,
            ["--agent", "b", "--draft-file", "kept", "--reopened"]
        );
    }

    #[test]
    fn selected_text_quotes_and_only_referenced_pictures_survive_together() {
        let owner = Identity("here".into(), 1);
        let mut input = prompt::Prompt::default();
        input.set("look at [Image #1]");
        input.select(4, 0);
        let first = attach::Picture {
            media_type: "image/png",
            data: vec![1, 2, 3],
        };
        let deleted = attach::Picture {
            media_type: "image/jpeg",
            data: vec![4],
        };
        let quotes = vec![
            Quote {
                said: "Fixed.".into(),
            },
            Quote {
                said: "✎ Plan".into(),
            },
        ];
        let row = Record::new(
            &owner,
            "b",
            Kind::Active,
            &input,
            &[Some(first.clone()), Some(deleted), None],
            &quotes,
        )
        .unwrap();
        let encoded = serde_json::to_vec(&row).unwrap();
        let (restored, _) = read(encoded.as_slice(), &owner, "b").unwrap();
        assert_eq!(&*restored.input, "look at [Image #1]");
        assert_eq!(restored.input.position(), (0, Some(4)));
        assert_eq!(restored.pictures, vec![Some(first), None, None]);
        assert_eq!(restored.quotes, quotes);
    }

    #[test]
    fn ownership_is_exclusive_and_cleanup_never_takes_a_replacement() {
        let dir = std::env::temp_dir().join(format!("sonny-handoff-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let store = dir.join("state");
        let path = file_name(&store, 10);
        let original = create(&path).unwrap();
        assert_eq!(
            original.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(create(&path).is_err());
        assert!(path.exists());
        let renamed = dir.join("other");
        std::fs::rename(&path, &renamed).unwrap();
        symlink(&renamed, &path).unwrap();
        assert!(open(&store, &path).is_err());
        assert!(remove(&path, &original).is_err());
        assert!(renamed.exists());
        std::fs::remove_file(&path).unwrap();
        let replacement = create(&path).unwrap();
        assert!(remove(&path, &original).is_err());
        replacement
            .set_permissions(std::fs::Permissions::from_mode(0o644))
            .unwrap();
        assert!(open(&store, &path).is_err());
        assert!(open(&store, &renamed).is_err());
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(renamed).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn unbound_truncated_misaddressed_and_duplicate_records_are_not_installable() {
        let who = Identity("here".into(), 1);
        let entry = |id, kind, count| {
            serde_json::json!({
                "owner": ["here",id], "kind":kind, "name":"b","more":count,
                "text":"abc","pictures":[],"quotes":[], "cursor":[3,null]
            })
            .to_string()
        };
        let active = entry(1, "active", 0);
        let check = |data: &str, recipient: &Identity| read(data.as_bytes(), recipient, "b");
        assert!(check(&active, &who).is_ok());
        assert!(check(&active, &Identity("elsewhere".into(), 1)).is_err());
        assert!(check(&active, &Identity("here".into(), 2)).is_err());
        assert!(
            check(r#"{"text":"unsent","pictures":[]}"#, &who)
                .err()
                .unwrap()
                .contains("unbound")
        );
        let saved = entry(2, "saved", 0);
        for data in [
            entry(1, "active", 1),
            format!("{active}\n{saved}"),
            format!("{}\n{saved}\n{saved}", entry(1, "active", 2)),
            format!("{}\n{}", entry(1, "active", 1), entry(1, "saved", 0)),
            active.replace("[3,null]", "[99,null]"),
            active.replace("[]", "[{}]"),
        ] {
            assert!(check(&data, &who).is_err());
        }
    }
}
