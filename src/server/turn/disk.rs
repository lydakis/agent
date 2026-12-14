//! Durable guarded starts. At most one sweep runs, and only while a
//! queue exists. Never park an interpreter, task, slot or lease on disk.
use super::*;
use crate::server::handles::Probe;
use agent_runtime::{
    store::{DiskCommand, DiskDirectory, DiskRun},
    tools::{DiskLaunch, Queued, Recorded},
};

/// The inherited environment can change on restart too. Compare its
/// effective values, including non-UTF8 ones, without storing them.
/// A different daemon socket is a transport detail, not new authority.
fn environment_key(registry: &Registry) -> Vec<u8> {
    use aws_lc_rs::digest::{Context, SHA256};
    use std::os::unix::ffi::OsStrExt;
    let (removed, set) = agent_runtime::tools::shell_environment(registry, &[]);
    let mut env: BTreeMap<_, _> = std::env::vars_os().collect();
    for key in removed {
        env.remove(std::ffi::OsStr::new(&key));
    }
    for (k, v) in set {
        env.insert(k.into(), v.into());
    }
    env.remove(std::ffi::OsStr::new("AGENT_SOCKET"));
    let mut digest = Context::new(&SHA256);
    for (name, value) in env {
        for field in [name, value] {
            digest.update(field.as_bytes());
            digest.update(&[0]);
        }
    }
    digest.finish().as_ref().to_vec()
}

type Grant = (DiskLaunch, Option<Arc<Policy>>);

/// No process slot while opening or sampling; claim only once.
fn sample(
    root: &DiskDirectory,
    folder: &DiskDirectory,
    limits: agent_client::disk::Limits,
    expires: Option<i64>,
    approval: bool,
    prepare: impl FnOnce() -> Result<Option<Arc<Policy>>>,
) -> std::result::Result<Option<Grant>, &'static str> {
    // Even a probe that never starts a command may make placeholders.
    // Verify both paths before setup; never operate on a known replacement.
    let workspace = root.reopen().map_err(|_| "disk_workspace_changed")?;
    let workdir = folder.reopen().map_err(|_| "disk_workspace_changed")?;
    let sandbox = prepare().map_err(|_| "sandbox_unavailable")?;
    let held = sandbox
        .as_deref()
        .map(agent_runtime::sandbox::Hold::prepare);
    if held.is_some() {
        // Setup itself can wait on a lock. Fence another replacement.
        root.reopen().map_err(|_| "disk_workspace_changed")?;
        folder.reopen().map_err(|_| "disk_workspace_changed")?;
    }
    let checked = std::time::Instant::now();
    let run = agent_client::config::run().ok_or("disk_unavailable")?;
    let permit =
        agent_client::disk::claim(&run, &workdir, limits).map_err(|_| "disk_unavailable")?;
    let Some(permit) = permit else {
        // Already off-thread; do not start a cleanup thread for every
        // unsuccessful reading of a confined volume.
        if let Some(hold) = held {
            hold.release();
        }
        return Ok(None);
    };
    Ok(Some((
        DiskLaunch {
            root: workspace,
            folder: workdir,
            permit,
            checked,
            expires,
            approval,
            held,
        },
        sandbox,
    )))
}

pub(in crate::server) fn not_started() -> Outcome {
    let mut outcome = Outcome::text(
        json!({"error":"disk_not_started","ran":false,"retryable":true,
                        "detail":"No immediate disk and process capacity. Nothing ran."})
        .to_string(),
    );
    outcome.failed = true;
    outcome
}

pub(in crate::server) fn receipt(id: i64) -> Outcome {
    Outcome::text(json!({"handle":format!("proc:{id}"),"background":true}).to_string())
}

/// The worker owns only data needed for capture. The parked step keeps
/// its command and is the only place that can submit a registration.
pub(in crate::server) struct Captured {
    root: DiskDirectory,
    folder: DiskDirectory,
    authority: Vec<u8>,
    environment: Vec<u8>,
    measured: Option<PendingGrant>,
}

impl Captured {
    pub(in crate::server) fn has_grant(&self) -> bool {
        self.measured.is_some()
    }
    pub(in crate::server) fn keep_lane(&mut self, lane: Probe) {
        self.measured.as_mut().expect("a zero-wait grant").lane = Some(lane);
    }
}

/// A late success owns descriptors and may own a sandbox hold. Before
/// handoff it is already on a blocking worker. After handoff keep that
/// lane charged through disposal, even if the run loop is shutting down.
struct PendingGrant {
    grant: Option<Grant>,
    lane: Option<Probe>,
    #[cfg(test)]
    observer: Option<Box<dyn FnOnce() + Send>>,
}

impl PendingGrant {
    fn new(grant: Grant) -> Self {
        Self {
            grant: Some(grant),
            lane: None,
            #[cfg(test)]
            observer: None,
        }
    }
}

/// No await between accepting a grant and submitting the writer job.
/// A full writer drops the guarded grant untouched; the sweep can try
/// its still-eligible row next time, a zero-hold request cannot wait.
struct Offer<'a> {
    slot: Slot<'a>,
    lane: Option<Probe>,
    grant: Option<Grant>,
}

fn offer(store: &Store, mut pending: Option<PendingGrant>) -> Result<Option<Offer<'_>>> {
    let Some(slot) = store.try_slot()? else {
        return Ok(None);
    };
    let grant = pending.as_mut().and_then(|p| p.grant.take());
    let lane = pending.as_mut().and_then(|p| p.lane.take());
    Ok(Some(Offer { slot, lane, grant }))
}

impl Drop for PendingGrant {
    fn drop(&mut self) {
        let Some((mut disk, sandbox)) = self.grant.take() else {
            return;
        };
        #[cfg(test)]
        let observer = self.observer.take();
        let dispose = move || {
            #[cfg(test)]
            if let Some(observe) = observer {
                observe();
            }
            if let Some(held) = disk.held.take() {
                held.release();
            }
            drop((disk, sandbox));
        };
        if let Some(lane) = self.lane.take() {
            tokio::task::spawn_blocking(move || {
                dispose();
                drop(lane);
            });
        } else {
            dispose();
        }
    }
}

pub(in crate::server) fn expired(
    held_until: Option<u64>,
    approval: Option<u64>,
) -> Result<Outcome> {
    if approval.is_some_and(|at| held_until.is_none_or(|held| at <= held)) {
        return Err(Error::new("approval_expired"));
    }
    let mut out = Outcome::text(
        json!({"error":"disk_hold_expired","ran":false,"retryable":true,
        "detail":"The hold expired before registration. Nothing ran."})
        .to_string(),
    );
    out.failed = true;
    Ok(out)
}

impl Lifts {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::server) fn capture_disk(
        &self,
        waiter: Waiter,
        mut lane: Probe,
        capture: Arc<agent_runtime::store::Capture>,
        root: PathBuf,
        folder: PathBuf,
        confined: bool,
        launch_until: Option<u64>,
        limits: agent_client::disk::Limits,
    ) {
        let registry = self.registry.clone();
        tokio::task::spawn_blocking(move || {
            let mut read = || -> Result<Box<Captured>> {
                // No client assertion can create a worker beyond the shared
                // width. Verify the working device before reading the root.
                if !lane.pin_path(&folder) {
                    return Err(Error::new("disk_workspace_changed"));
                }
                let folder = DiskDirectory::capture(&folder)
                    .map_err(|_| Error::new("disk_workspace_unknown"))?;
                if folder.dev != limits.device {
                    return Err(Error::new("disk_workspace_changed"));
                }
                let root = DiskDirectory::capture(&root)
                    .map_err(|_| Error::new("disk_workspace_unknown"))?;
                let authority = DiskCommand::authority(&capture.bot)?;
                let environment = environment_key(&registry);
                let measured = if capture.bot.settings.hold_ms() == 0 {
                    sample(
                        &root,
                        &folder,
                        limits,
                        launch_until.map(|at| at as i64),
                        true,
                        || {
                            if !confined {
                                return Ok(None);
                            }
                            let policy = bot_sandbox(
                                &capture.bot.settings,
                                &root.path,
                                capture.bot.bot_id,
                                registry.daemon(),
                            )?
                            .ok_or_else(|| Error::new("sandbox_unavailable"))?;
                            Ok(Some(Arc::new(policy)))
                        },
                    )
                    .map_err(Error::new)?
                } else {
                    None
                };
                Ok(Box::new(Captured {
                    root,
                    folder,
                    authority,
                    environment,
                    measured: measured.map(PendingGrant::new),
                }))
            };
            let result = read();
            lane.finish_capture(waiter, result);
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::server) async fn guard(
        &self,
        capture: Arc<agent_runtime::store::Capture>,
        turn: i64,
        parent: &str,
        step: String,
        call_id: &str,
        captured: Captured,
        command: String,
        timeout_ms: Option<u64>,
        confined: bool,
        launch_until: Option<u64>,
        held_until: Option<u64>,
        limits: agent_client::disk::Limits,
        generation: i64,
        cord: Cord,
        stopping: oneshot::Receiver<&'static str>,
    ) -> Result<Outcome> {
        let budget = self.registry.process_budget();
        let expected_hold = capture.bot.settings.hold_ms();
        let Captured {
            root,
            folder,
            authority,
            environment,
            measured,
        } = captured;
        let request = DiskCommand {
            command,
            timeout_ms,
            confined,
            model: capture.model.clone(),
            effort: capture.effort.clone(),
            speed: capture.speed,
            authority,
            environment,
        };
        let (parent, call) = (parent.to_owned(), call_id.to_owned());
        if expected_hold == 0 {
            // One immediate attempt: a miss creates no executable row.
            let registry = self.registry.clone();
            let recording = registry.recording();
            let Some(Offer { slot, lane, grant }) = offer(&self.store, measured)? else {
                return Ok(not_started());
            };
            let (grant, sandbox) = match grant {
                Some((disk, sandbox)) => (Some(disk), sandbox),
                None => (None, None),
            };
            let submitted = Self::register_disk(slot, cord.clone(), stopping, move |db| {
                let queued = grant
                    .filter(|disk| disk.checked.elapsed() < Duration::from_secs(2))
                    .and_then(|disk| registry.disk_slot(disk));
                let (id, run) = db.disk_now(
                    turn,
                    &parent,
                    &call,
                    &step,
                    limits,
                    request,
                    launch_until,
                    generation,
                    queued.is_some(),
                )?;
                Ok((
                    id,
                    run,
                    registry.stopper(id),
                    queued.expect("grant checked"),
                ))
            });
            drop(lane);
            let (id, run, stopper, queued) = match submitted.await {
                Ok(start) => start,
                Err(error) if error.code == "disk_not_started" => {
                    return Ok(not_started());
                }
                Err(error) => return Err(error),
            };
            self.launch_disk(
                id,
                run,
                stopper,
                queued,
                recording,
                cord,
                root.path,
                folder.path,
                sandbox,
            );
            return Ok(receipt(id));
        }
        let registered = Self::register_disk(self.store.slot().await?, cord, stopping, move |db| {
            db.disk_enqueue(
                turn,
                &parent,
                &call,
                &step,
                limits,
                &root,
                &folder,
                &request,
                launch_until,
                generation,
                expected_hold,
                held_until.ok_or_else(|| Error::new("disk_authority_changed"))?,
                budget,
            )
        })
        .await;
        let (id, expires) = match registered {
            Ok(result) => result,
            Err(e) if e.code == "disk_hold_expired" => return expired(held_until, launch_until),
            Err(e) => return Err(e),
        };
        self.handles.disk_deadline(expires);
        self.handles.disk_changed();
        Ok(receipt(id))
    }

    /// Cancellation is ordered at the writer. After the check, wait for
    /// the registration's commit even when a pause reaches the step.
    pub(in crate::server) fn register_disk<T: Send + 'static>(
        slot: Slot<'_>,
        cord: Cord,
        mut stopping: oneshot::Receiver<&'static str>,
        put: impl FnOnce(&mut Database) -> Result<T> + Send + 'static,
    ) -> Answer<T> {
        slot.op("disk_enqueue", move |db| {
            use tokio::sync::oneshot::error::TryRecvError;
            match stopping.try_recv() {
                Ok(why) => return Err(Error::with("step_stopped", why)),
                Err(TryRecvError::Closed) => return Err(Error::new("step_stopped")),
                Err(TryRecvError::Empty) => {}
            }
            cord.check()?;
            put(db)
        })
    }

    /// Never wait for a sweep, approval, process or volume. The same
    /// writer chooses between expiry, explicit kill and launch.
    pub(in crate::server) fn expire_disk(self) {
        let recording = self.registry.recording();
        tokio::spawn(async move {
            let _recording = recording;
            let expired = self
                .store
                .op("disk_expire", |db| {
                    let due = db.disk_due(now_ms() as i64)?;
                    let mut ended = Vec::with_capacity(due.len());
                    for (process, why) in due {
                        if let Some(Lifted::Ended { result, ready }) =
                            db.disk_end(process, None, why)?
                        {
                            ended.push((process, result, ready));
                        }
                    }
                    Ok((ended, db.disk_deadline()?))
                })
                .await;
            match expired {
                Ok((ended, deadline)) => {
                    self.handles.disk_expiry_checked(deadline);
                    if deadline.is_some() && !ended.is_empty() {
                        self.handles.disk_changed();
                    }
                    for (process, result, ready) in ended {
                        self.handles.process_finished(process, result);
                        if ready {
                            self.handles.turn_ready();
                        }
                    }
                }
                Err(error) => {
                    let _ = self.failures.send(error);
                }
            }
        });
    }

    pub(in crate::server) fn check_disk(self, draining: Arc<AtomicBool>) {
        let cord = self.registry.cord();
        tokio::spawn(async move {
            match self.sweep_disk(cord, draining).await {
                Ok(next) => self.handles.disk_checked(next),
                Err(error) => {
                    self.handles.disk_checked(None);
                    let _ = self.failures.send(error);
                }
            }
        });
    }

    async fn reject_disk(
        &self,
        process: i64,
        why: &'static str,
        cord: &Cord,
        draining: &Arc<AtomicBool>,
    ) -> Result<()> {
        let ended = self
            .decide_disk(
                self.store.slot().await?,
                "disk_end",
                cord.clone(),
                draining.clone(),
                move |db| db.disk_end(process, None, why),
            )
            .await?;
        if let Some((Lifted::Ended { result, ready }, _recording)) = ended {
            self.handles.process_finished(process, result);
            if ready {
                self.handles.turn_ready();
            }
        }
        Ok(())
    }

    /// Register the hand-off before submitting the writer job. Until a
    /// collector takes over, the daemon waits for this registration too.
    pub(in crate::server) fn decide_disk<T: Send + 'static>(
        &self,
        slot: Slot<'_>,
        label: &'static str,
        cord: Cord,
        draining: Arc<AtomicBool>,
        claim: impl FnOnce(&mut Database) -> Result<Option<T>> + Send + 'static,
    ) -> impl Future<Output = Result<Option<(T, Recorded)>>> {
        let recording = self.registry.recording();
        let submitted = slot.op(label, move |db| {
            if cord.check().is_err() || draining.load(Relaxed) {
                return Ok(None);
            }
            claim(db)
        });
        async move { Ok(submitted.await?.map(|run| (run, recording))) }
    }

    /// Dispatch each volume independently. Never join the whole page:
    /// a hung syscall retains only its own device and worker. When all
    /// workers are occupied, the first release resumes at the saved key.
    async fn sweep_disk(&self, cord: Cord, draining: Arc<AtomicBool>) -> Result<Option<u64>> {
        let mut cursor = self.handles.disk_cursor();
        loop {
            let (devices, high) = self
                .store
                .read("disk_devices", move |db| db.disk_devices(cursor))
                .await?;
            if devices.is_empty() {
                return Ok(cursor.map(|_| now_ms() + 2000));
            }
            for device in devices {
                if cord.check().is_err() || draining.load(Relaxed) {
                    return Ok(None);
                }
                let lane = self.handles.probe(device, Some((device, high)));
                if device < high {
                    cursor = Some((device + 1, high));
                } else {
                    cursor = None;
                }
                let lane = match lane {
                    Err(_) => return Ok(None),
                    Ok(None) => continue,
                    Ok(Some(lane)) => lane,
                };
                self.start_probe(device, lane, cord.clone(), draining.clone());
            }
            if cursor.is_none() {
                return Ok(Some(now_ms() + 2000));
            }
        }
    }

    pub(in crate::server) fn start_probe(
        &self,
        device: i64,
        lane: Probe,
        cord: Cord,
        draining: Arc<AtomicBool>,
    ) {
        let lifts = self.clone();
        tokio::spawn(async move {
            let result = lifts.probe_device(device, lane, cord, draining).await;
            match result {
                Ok(true) => lifts.handles.disk_changed(),
                Ok(false) => {}
                Err(error) => {
                    let _ = lifts.failures.send(error);
                }
            }
        });
    }

    async fn probe_device(
        &self,
        device: i64,
        mut lane: Probe,
        cord: Cord,
        draining: Arc<AtomicBool>,
    ) -> Result<bool> {
        let mut progress = false;
        let mut after = None;
        loop {
            let page = self
                .store
                .read("disk_candidates", move |db| {
                    db.disk_candidates(device, after)
                })
                .await?;
            for candidate in page.heads {
                if candidate.expires <= now_ms() as i64 {
                    self.handles.disk_deadline(0);
                    continue;
                }
                if cord.check().is_err() || draining.load(Relaxed) {
                    return Ok(false);
                }
                let process = candidate.process;
                if !self.registry.admits() {
                    continue;
                }
                let folder = candidate.folder.path.clone();
                let root = candidate.root.path.clone();
                let registry = self.registry.clone();
                let policy = if candidate.confined {
                    match self
                        .store
                        .read("disk_sandbox", move |db| db.disk_sandbox(process))
                        .await
                    {
                        Ok(Some(policy)) => Some(policy),
                        Ok(None) => continue,
                        Err(error)
                            if matches!(
                                error.code.as_str(),
                                "disk_authority_changed" | "bot_not_found"
                            ) =>
                        {
                            self.reject_disk(process, "disk_authority_changed", &cord, &draining)
                                .await?;
                            continue;
                        }
                        Err(error) => return Err(error),
                    }
                } else {
                    None
                };
                let sample = tokio::task::spawn_blocking(move || {
                    // Finish all potentially blocking sandbox work before
                    // acquiring either the shared lease or a process slot.
                    let observed = sample(
                        &candidate.root,
                        &candidate.folder,
                        candidate.limits,
                        Some(candidate.expires),
                        candidate.approval,
                        || match policy {
                            Some((settings, id)) => {
                                let policy = bot_sandbox(
                                    &settings,
                                    &candidate.root.path,
                                    id,
                                    registry.daemon(),
                                )?
                                .ok_or_else(|| Error::new("sandbox_unavailable"))?;
                                Ok(Some(Arc::new(policy)))
                            }
                            None => Ok(None),
                        },
                    );
                    match observed {
                        Ok(Some(grant)) => {
                            let mut pending = PendingGrant::new(grant);
                            pending.lane = Some(lane);
                            Ok((environment_key(&registry), pending))
                        }
                        Ok(None) => Err((lane, None)),
                        Err(why) => Err((lane, Some(why))),
                    }
                })
                .await;
                // Discard even an error from a worker a pause outlived.
                // Success rechecks expiry, owner and stop at the writer.
                if cord.check().is_err() || draining.load(Relaxed) {
                    return Ok(false);
                }
                let (environment, pending) = match sample {
                    Ok(Ok(read)) => read,
                    Ok(Err((returned, why))) => {
                        lane = returned;
                        if let Some(why) = why {
                            self.reject_disk(process, why, &cord, &draining).await?;
                            progress = true;
                        }
                        continue;
                    }
                    Err(_) => {
                        self.reject_disk(process, "disk_unavailable", &cord, &draining)
                            .await?;
                        return Ok(true);
                    }
                };
                let Some(ready) = offer(&self.store, Some(pending))? else {
                    // No progress signal: retry on the next ordinary pass.
                    return Ok(false);
                };
                lane = ready.lane.expect("a sampled device");
                let (disk, sandbox) = ready.grant.expect("a sampled grant");
                let registry = self.registry.clone();
                let confined = sandbox.is_some();
                let claim = self
                    .decide_disk(
                        ready.slot,
                        "disk_claim",
                        cord.clone(),
                        draining.clone(),
                        move |db| {
                            if disk.checked.elapsed() >= Duration::from_secs(2) {
                                return Ok(None);
                            }
                            let Some(queued) = registry.disk_slot(disk) else {
                                return Ok(None);
                            };
                            let Some(run) =
                                db.disk_claim(process, &environment, confined, device)?
                            else {
                                return Ok(None);
                            };
                            Ok(Some((run, registry.stopper(process), queued)))
                        },
                    )
                    .await;
                let ((run, stopper, queued), recording) = match claim {
                    Ok(Some(run)) => run,
                    Ok(None) => continue,
                    Err(error)
                        if matches!(
                            error.code.as_str(),
                            "approval_expired"
                                | "disk_hold_expired"
                                | "disk_authority_changed"
                                | "bot_not_found"
                        ) =>
                    {
                        self.reject_disk(
                            process,
                            match error.code.as_str() {
                                "approval_expired" => "approval_expired",
                                "disk_hold_expired" => "disk_hold_expired",
                                _ => "disk_authority_changed",
                            },
                            &cord,
                            &draining,
                        )
                        .await?;
                        progress = true;
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                self.launch_disk(
                    process,
                    run,
                    stopper,
                    queued,
                    recording,
                    cord.clone(),
                    root,
                    folder,
                    sandbox,
                );
                progress = true;
            }
            after = page.after;
            if after.is_none() {
                return Ok(progress);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn launch_disk(
        &self,
        process: i64,
        run: DiskRun,
        stopper: Stopper,
        queued: Queued,
        recording: Recorded,
        cord: Cord,
        root: PathBuf,
        folder: PathBuf,
        sandbox: Option<Arc<Policy>>,
    ) {
        let DiskRun {
            bot,
            turn,
            call_id,
            request,
        } = run;
        let (sender, receiver) = oneshot::channel();
        let outputs = Outputs::of(&bot, root.clone(), self.registry.daemon());
        let spill = outputs.clone().map(|outputs| outputs.spill(turn, &call_id));
        self.collect(
            &bot.name, turn, process, &call_id, receiver, outputs, None, false,
        );
        drop(recording);
        let environment = commands_environment(
            &bot,
            &request.model,
            (&bot.name, bot.bot_id),
            turn,
            (request.effort.as_deref(), request.speed),
            bot.created_by.as_deref().zip(bot.created_by_id),
        );
        self.registry.background(
            cord,
            stopper,
            bot.bot_id,
            request.command,
            folder,
            request.timeout_ms,
            environment,
            sandbox,
            queued,
            sender,
            spill,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stale_zero_grants_are_disposed_off_loop_outside_the_lock_and_still_charged() {
        let path = crate::server::tests::disk_scratch("late-grant");
        let folder = DiskDirectory::capture(&path).unwrap();
        let limits = agent_client::disk::Limits {
            device: folder.dev,
            min_free_bytes: 1,
            bytes_per_active: 1,
            max_parallel: 1,
        };
        let device = folder.dev as i64;
        let workdir = folder.reopen().unwrap();
        let scratch = crate::server::tests::disk_scratch("writer-slots");
        let (store, _events) = Store::open(&scratch.join("state.sqlite")).await.unwrap();
        // Reserve, but submit nothing. A full queue is not a reason to
        // retain a sampled grant, or to enqueue a registration later.
        let mut held = Vec::new();
        while let Some(slot) = store.try_slot().unwrap() {
            held.push(slot);
        }
        assert!(!held.is_empty());
        for stage in ["late", "queued", "shutdown", "zero-full", "sweep-full"] {
            let h = Handles::new(tokio::sync::mpsc::unbounded_channel().0);
            let w = h.request_waiter();
            let lane = if stage == "sweep-full" {
                h.probe(device, None).unwrap().unwrap()
            } else {
                h.prepare_disk(w, device, None, true).unwrap().unwrap()
            };
            let permit = agent_client::disk::claim(&path, &workdir, limits)
                .unwrap()
                .unwrap();
            let disk = DiskLaunch {
                permit,
                root: folder.reopen().unwrap(),
                folder: folder.reopen().unwrap(),
                checked: std::time::Instant::now(),
                expires: None,
                approval: true,
                held: None,
            };
            let event_loop = std::thread::current().id();
            let observed = h.clone();
            let (sent, done) = oneshot::channel();
            let mut measured = PendingGrant::new((disk, None));
            measured.observer = Some(Box::new(move || {
                let _ = sent.send((
                    std::thread::current().id() != event_loop,
                    observed.charged_without_blocking(device),
                ));
            }));
            let captured = Box::new(Captured {
                root: folder.clone(),
                folder: folder.clone(),
                authority: vec![],
                environment: vec![],
                measured: Some(measured),
            });
            if stage == "late" {
                h.forget(w);
            }
            if stage == "sweep-full" {
                let mut pending = captured.measured.unwrap();
                pending.lane = Some(lane);
                assert!(offer(&store, Some(pending)).unwrap().is_none());
            } else {
                tokio::task::spawn_blocking(move || lane.finish_capture(w, Ok(captured)))
                    .await
                    .unwrap();
            }
            if !matches!(stage, "late" | "sweep-full") {
                assert!(h.probe(device, None).unwrap().is_none());
                if stage == "shutdown" {
                    drop(h.shutdown());
                } else if stage == "zero-full" {
                    let (_, result) = h.take_captures().pop().unwrap();
                    let pending = result.unwrap().unwrap().measured.unwrap();
                    assert!(offer(&store, Some(pending)).unwrap().is_none());
                } else {
                    h.forget(w);
                    drop(h.take_captures());
                }
            }
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), done)
                    .await
                    .unwrap()
                    .unwrap(),
                (true, true)
            );
            tokio::time::timeout(Duration::from_secs(5), async {
                while h.probe(device, None).unwrap().is_none() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(h.take_captures().is_empty());
            assert!(
                agent_client::disk::claim(&path, &workdir, limits)
                    .unwrap()
                    .is_some()
            );
        }
        drop(held);
        assert!(store.try_slot().unwrap().is_some());
        drop(store);
        let _ = std::fs::remove_dir_all(scratch);
        std::fs::remove_file(path.join(format!("disk-{device:x}.lock"))).unwrap();
        std::fs::remove_dir(path).unwrap();
    }

    #[test]
    fn stale_guarded_paths_are_refused_before_any_sandbox_setup() {
        let folder = DiskDirectory::capture(&std::env::temp_dir()).unwrap();
        let mut replaced = folder.clone();
        replaced.ino ^= 1;
        let limits = agent_client::disk::Limits {
            device: folder.dev,
            min_free_bytes: 1,
            bytes_per_active: 1,
            max_parallel: 1,
        };
        for (root, workdir) in [(&replaced, &folder), (&folder, &replaced)] {
            let stage = sample(root, workdir, limits, None, false, || {
                panic!("attempted sandbox preparation on a replaced path")
            });
            assert!(matches!(stage, Err("disk_workspace_changed")));
        }
    }
}
