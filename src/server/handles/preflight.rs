//! Capture and polling share the same device lanes. Queued work keeps
//! only a waiter number, device and deadline here. The step owns its
//! command; even a blocked syscall never needs to own the command.
use super::*;
use crate::server::turn::disk::Captured;
use std::path::{Path, PathBuf};

type CapturedResult = Result<Box<Captured>>;

#[derive(Default)]
pub(super) struct Captures {
    owners: HashMap<Waiter, (i64, Option<u64>)>,
    lines: BTreeMap<i64, BTreeSet<Waiter>>,
    // Exactly the oldest request for each free device. No scan past a
    // long line for a blocked volume, even on cancellation or expiry.
    ready: BTreeSet<(Waiter, i64)>,
    results: Vec<(Waiter, Option<CapturedResult>)>,
    paths: BTreeMap<PathBuf, i64>,
    // A sweep which encounters a running capture gets its device next.
    // Keep only its id here, never a Probe owning an Arc back to us.
    pub(super) skipped: BTreeSet<i64>,
    handoffs: Vec<i64>,
    prefer_sweep: bool,
    pub(super) resuming: bool,
}

impl Inner {
    fn index_device(&mut self, device: i64) {
        if !self.disk_devices.contains(&device)
            && let Some(&w) = self.captures.lines.get(&device).and_then(BTreeSet::first)
        {
            self.captures.ready.insert((w, device));
            self.sooner.notify_one();
        }
    }
    pub(super) fn claim_device(&mut self, device: i64, capture: bool) {
        self.disk_devices.insert(device);
        if let Some(&w) = self.captures.lines.get(&device).and_then(BTreeSet::first) {
            self.captures.ready.remove(&(w, device));
        }
        self.captures.prefer_sweep = capture;
        if !capture {
            self.captures.resuming = false;
        }
    }
    pub(super) fn release_device(&mut self, device: i64, worker: Option<Waiter>) {
        let missed = self.captures.skipped.remove(&device);
        if let Some(waiter) = worker {
            // Includes a panic or a task cancelled before it entered.
            if self.remove_capture(waiter) {
                self.capture_ready(
                    waiter,
                    Some(Err(agent_runtime::Error::new("disk_workspace_unknown"))),
                );
            }
            self.captures.paths.retain(|_, owner| *owner != device);
            if missed {
                self.captures.handoffs.push(device);
                self.sooner.notify_one();
                return;
            }
        }
        self.disk_devices.remove(&device);
        self.index_device(device);
        if !self.captures.ready.is_empty() {
            self.sooner.notify_one();
        }
    }
    fn unline(&mut self, waiter: Waiter, device: i64) {
        if let Some(line) = self.captures.lines.get_mut(&device) {
            line.remove(&waiter);
            if line.is_empty() {
                self.captures.lines.remove(&device);
            }
        }
        self.captures.ready.remove(&(waiter, device));
        self.index_device(device);
    }
    pub(super) fn remove_capture(&mut self, waiter: Waiter) -> bool {
        let Some((device, deadline)) = self.captures.owners.remove(&waiter) else {
            return false;
        };
        if let Some(at) = deadline {
            self.schedule.remove(&(at, Due::Capture(waiter)));
        }
        self.unline(waiter, device);
        true
    }
    pub(super) fn capture_ready(&mut self, waiter: Waiter, result: Option<CapturedResult>) {
        self.captures.results.push((waiter, result));
        self.sooner.notify_one();
    }
    pub(super) fn capture_turn(&self) -> bool {
        !self.captures.ready.is_empty() && !self.captures.prefer_sweep
    }
    fn room(&self, width: usize) -> bool {
        // Alternate the last place with an interrupted sweep, including
        // the interval in which it reads the saved cursor's next page.
        let sweep =
            self.captures.prefer_sweep && (self.disk_cursor.is_some() || self.captures.resuming);
        self.disk_devices.len() + usize::from(sweep) < width
    }
    pub(super) fn has_capture(&self, width: usize) -> bool {
        !self.captures.results.is_empty()
            || !self.captures.handoffs.is_empty()
            || (!self.captures.ready.is_empty() && self.room(width))
    }
}

impl Handles {
    #[cfg(test)]
    pub(in crate::server) fn charged_without_blocking(&self, device: i64) -> bool {
        self.inner
            .try_lock()
            .is_ok_and(|inner| inner.disk_devices.contains(&device))
    }

    pub(in crate::server) fn prepare_disk(
        &self,
        w: Waiter,
        device: i64,
        deadline: Option<u64>,
        immediate: bool,
    ) -> std::result::Result<Option<Probe>, ProbeFull> {
        let mut inner = self.inner.lock().unwrap();
        if immediate
            && (!inner.room(self.disk_width)
                || inner.disk_devices.contains(&device)
                || !inner.captures.ready.is_empty()
                || inner.captures.lines.contains_key(&device))
        {
            return Err(ProbeFull);
        }
        inner.captures.owners.insert(w, (device, deadline));
        if let Some(at) = deadline {
            Self::schedule_locked(&mut inner, &self.sooner, at, Due::Capture(w));
        }
        if immediate {
            inner.claim_device(device, true);
            Ok(Some(Probe {
                handles: Arc::downgrade(&self.inner),
                device,
                capture: Some(w),
            }))
        } else {
            inner.captures.lines.entry(device).or_default().insert(w);
            inner.index_device(device);
            Ok(None)
        }
    }
    pub(in crate::server) fn take_handoffs(&self) -> Vec<(i64, Probe)> {
        let devices = std::mem::take(&mut self.inner.lock().unwrap().captures.handoffs);
        devices
            .into_iter()
            .map(|device| {
                (
                    device,
                    Probe {
                        handles: Arc::downgrade(&self.inner),
                        device,
                        capture: None,
                    },
                )
            })
            .collect()
    }

    pub(in crate::server) fn next_capture(&self) -> Option<(Waiter, Probe)> {
        let mut inner = self.inner.lock().unwrap();
        if !inner.room(self.disk_width) {
            return None;
        }
        let (w, device) = inner.captures.ready.pop_first()?;
        inner.claim_device(device, true);
        inner.unline(w, device);
        Some((
            w,
            Probe {
                handles: Arc::downgrade(&self.inner),
                device,
                capture: Some(w),
            },
        ))
    }
    pub(in crate::server) fn take_captures(&self) -> Vec<(Waiter, Option<CapturedResult>)> {
        std::mem::take(&mut self.inner.lock().unwrap().captures.results)
    }
}

impl Probe {
    /// Reject a second concurrent capture of the same folder even if a
    /// caller names a different device. Aliases cannot be resolved without
    /// I/O: the shared width remains authoritative in every case.
    pub(in crate::server) fn pin_path(&mut self, path: &Path) -> bool {
        let Some(handles) = self.handles.upgrade() else {
            return false;
        };
        let mut inner = handles.lock().unwrap();
        if self
            .capture
            .is_none_or(|w| !inner.captures.owners.contains_key(&w))
            || inner.captures.paths.contains_key(path)
        {
            return false;
        }
        inner.captures.paths.insert(path.to_owned(), self.device);
        true
    }
    pub(in crate::server) fn finish_capture(self, waiter: Waiter, mut result: CapturedResult) {
        // A cancelled worker disposes its answer in-place, after dropping
        // the lock and before returning the lane. A queued grant instead
        // owns the lane until consumed by registration or cleaned up.
        if let Some(handles) = self.handles.upgrade() {
            let mut inner = handles.lock().unwrap();
            if inner.remove_capture(waiter) {
                if let Ok(captured) = &mut result
                    && captured.has_grant()
                {
                    captured.keep_lane(self);
                }
                inner.capture_ready(waiter, Some(result));
                return;
            }
        }
        drop(result);
    }
}
