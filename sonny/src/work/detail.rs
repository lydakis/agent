//! One snapshot while the person is looking. Nothing read on arrow
//! movement, or on a redraw. A different selection owns a new receiver.
use super::*;
use ratatui::{crossterm::event::KeyCode, style::Stylize};
use std::path::PathBuf;
use tokio::sync::{Notify, oneshot};

type Read = Result<Snapshot, &'static str>;

pub struct Detail {
    socket: PathBuf,
    store: PathBuf,
    wake: Option<Arc<Notify>>,
    reading: Option<(tokio::task::JoinHandle<()>, oneshot::Receiver<Read>)>,
    snapshot: Option<Read>,
    position: usize,
    limit: usize,
    since: std::time::Instant,
}

impl Drop for Detail {
    fn drop(&mut self) {
        if let Some((job, _)) = self.reading.take() {
            job.abort()
        }
    }
}

impl Detail {
    pub fn open(
        socket: &Path,
        store: &Path,
        wake: Option<Arc<Notify>>,
        name: &str,
        selected: Option<(i64, &str, &str)>,
        height: usize,
    ) -> Box<Self> {
        let mut view = Box::new(Self {
            socket: socket.to_owned(),
            store: store.to_owned(),
            wake,
            reading: None,
            snapshot: None,
            position: 0,
            limit: height.saturating_sub(9).clamp(1, PAGE),
            since: std::time::Instant::now(),
        });
        if let Some((bot_id, lineage, identity)) = selected {
            view.ask(
                name,
                &Subject {
                    bot_id,
                    store: lineage.to_owned(),
                    identity: identity.to_owned(),
                },
                None,
            )
        } else {
            view.snapshot = Some(Err(UNAVAILABLE))
        }
        view
    }

    fn ask(&mut self, name: &str, subject: &Subject, after: Option<&str>) {
        let query = json!({"agent":name,"expect":subject,"after":after,"limit":self.limit});
        let (send, receive) = oneshot::channel();
        let (socket, store, wake) = (self.socket.clone(), self.store.clone(), self.wake.clone());
        let job = tokio::spawn(async move {
            let read = async {
                let (client, _events) = Client::connect(&socket).await.map_err(|_| UNAVAILABLE)?;
                read(&client, &store, &query, Access::Window).await
            };
            let result = tokio::time::timeout(Duration::from_secs(3), read)
                .await
                .unwrap_or(Err("Inspection timed out."));
            let _ = send.send(result);
            if let Some(wake) = wake {
                wake.notify_one()
            }
        });
        self.since = std::time::Instant::now();
        self.reading = Some((job, receive));
        self.snapshot = None;
        self.position = 0;
    }

    /// A window draws the result on the wake after it landed.
    pub fn landed(&mut self) -> bool {
        let Some((_, rx)) = &mut self.reading else {
            return false;
        };
        self.snapshot = Some(match rx.try_recv() {
            Ok(answer) => answer,
            Err(oneshot::error::TryRecvError::Empty) => return false,
            Err(oneshot::error::TryRecvError::Closed) => Err(UNAVAILABLE),
        });
        self.reading = None;
        true
    }

    pub fn press(&mut self, code: KeyCode) {
        let Some(Ok(view)) = &self.snapshot else {
            return;
        };
        let children = view
            .children
            .as_ref()
            .map_or(&[][..], |p| p.rows.as_slice());
        let header = view.header().len();
        match code {
            KeyCode::Up => self.position = self.position.saturating_sub(1),
            KeyCode::Down => {
                self.position = (self.position + 1).min((header + children.len()).saturating_sub(1))
            }
            KeyCode::Char('i')
                if let Some(row) = self
                    .position
                    .checked_sub(header)
                    .and_then(|i| children.get(i)) =>
            {
                let id = Subject {
                    bot_id: row.bot_id,
                    ..view.subject.clone()
                };
                self.ask(&row.name.clone(), &id, None);
            }
            KeyCode::Right
                if let Some(next) = view.children.as_ref().and_then(|page| page.resume.clone()) =>
            {
                self.ask(&view.agent.clone(), &view.subject.clone(), Some(&next));
            }
            _ => {}
        }
    }

    pub fn lines(&mut self, width: usize, height: usize) -> Vec<Line<'static>> {
        if width == 0 || height == 0 {
            return Vec::new();
        }
        self.landed();
        let clip = |s: &str| Line::from(crate::transcript::cut(s, width));
        let more = self
            .snapshot
            .as_ref()
            .and_then(|v| v.as_ref().ok())
            .and_then(|v| v.children.as_ref())
            .is_some_and(|c| c.resume.is_some());
        let hint = if more {
            "Work · esc back · ↑↓ pick · i inspect · → more"
        } else {
            "Work · esc back · ↑↓ pick · i inspect"
        };
        let mut lines = vec![clip(hint).bold()];
        if height == 1 {
            return lines;
        }
        let view = match &self.snapshot {
            Some(Ok(result)) => result,
            Some(Err(msg)) => {
                lines.push(clip(msg));
                return lines;
            }
            None => {
                lines.push(clip(&crate::reading::word(self.since)).dim());
                return lines;
            }
        };
        let room = height.saturating_sub(1);
        let first = (self.position + 1).saturating_sub(room);
        for (n, line) in view
            .lines(width)
            .into_iter()
            .enumerate()
            .skip(first)
            .take(room)
        {
            lines.push(if n == self.position {
                line.reversed()
            } else {
                line
            });
        }
        lines
    }
}

impl Snapshot {
    fn header(&self) -> Vec<String> {
        let time = crate::asks::clock(
            (self.observed_ms / 1000) as i64,
            (crate::now_ms() / 1000) as i64,
        );
        let mut lines = vec![format!("{} · as of {time}", self.agent)];
        let closed = if self.closed { "closed" } else { "open" };
        lines.push(match self.turn {
            Some(turn) => format!("Turn {turn} · {closed}"),
            None => format!("No running turn · {closed}"),
        });
        if let Some(wait) = &self.wait {
            let mode = match wait.any {
                Some(true) => "any of ",
                Some(false) => "all of ",
                None => "",
            };
            let names = if wait.handles.is_empty() {
                wait.kind.into()
            } else {
                wait.handles.join(", ")
            };
            let more = if wait.partial { " …" } else { "" };
            lines.push(format!("Wait · {mode}{names}{more}"));
        }
        if let Some(last) = &self.last {
            let at = last
                .finished_ms
                .map(|ms| {
                    format!(
                        " · {}",
                        crate::asks::clock((ms / 1000) as i64, (crate::now_ms() / 1000) as i64)
                    )
                })
                .unwrap_or_default();
            lines.push(format!("Last turn {} · {}{at}", last.turn, last.status));
        }
        if let Some(f) = &self.focus {
            let when = if self.turn == Some(f.turn) {
                "Turn plan"
            } else {
                "Last plan"
            };
            lines.push(format!("{when} · {} · {}", f.turn, f.step))
        } else {
            lines.push("Recent plan step unknown".into());
        }
        lines.push(format!(
            "Started for · {}",
            self.original_title.as_deref().unwrap_or("unknown")
        ));
        if self.board_sample.is_empty() {
            lines.push("Board work unknown".into())
        } else {
            lines.push("Board sample · same name and id, store unknown".into())
        }
        for item in &self.board_sample {
            lines.push(format!(
                "{} · taken: {} · {} #{}",
                item.board, item.title, item.thread, item.revision
            ))
        }
        lines.push(match &self.children {
            None => "Direct children unknown".into(),
            Some(page) => {
                let turns = page.rows.iter().filter(|b| b.turn.is_some()).count();
                let closed = page
                    .rows
                    .iter()
                    .filter(|b| b.closed && b.turn.is_none())
                    .count();
                let open = page.rows.len() - turns - closed;
                let scope = if page.partial { "sample" } else { "shown" };
                format!(
                    "Children {scope} · {turns} with turn · {open} open without · {closed} closed"
                )
            }
        });
        lines
    }

    pub(super) fn lines(&self, width: usize) -> Vec<Line<'static>> {
        let children = self
            .children
            .iter()
            .flat_map(|page| &page.rows)
            .map(|child| {
                let state = match (child.turn, child.closed) {
                    (Some(_), true) => "turn · closing",
                    (Some(_), false) => "turn",
                    (None, true) => "closed",
                    (None, false) if child.held => "held",
                    (None, false) => "open",
                };
                format!("  {} · {state}", child.name)
            });
        self.header()
            .into_iter()
            .chain(children)
            .map(|line| Line::from(crate::transcript::cut(&line, width)))
            .collect()
    }
}
