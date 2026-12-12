//! Durable guarded starts. At most one sweep runs, and only while a
//! queue exists. Never park an interpreter, task, slot or lease on disk.
use super::*;
use agent_runtime::{
    store::{DiskCommand, DiskDirectory, DiskRun},
    tools::DiskLaunch,
};
use std::path::Path;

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

impl Lifts {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::server) async fn guard(
        &self,
        capture: Arc<agent_runtime::store::Capture>,
        turn: i64,
        parent: &str,
        call_id: &str,
        root: &Path,
        folder: PathBuf,
        command: String,
        timeout_ms: Option<u64>,
        confined: bool,
        launch_until: Option<u64>,
        limits: agent_client::disk::Limits,
        generation: i64,
        cord: Cord,
        mut stopping: oneshot::Receiver<&'static str>,
    ) -> Result<Outcome> {
        let budget = self.registry.process_budget();
        let root = root.to_owned();
        let registry = self.registry.clone();
        let prepare = tokio::task::spawn_blocking(move || {
            let root =
                DiskDirectory::capture(&root).map_err(|_| Error::new("disk_workspace_unknown"))?;
            let folder = DiskDirectory::capture(&folder)
                .map_err(|_| Error::new("disk_workspace_unknown"))?;
            if folder.dev != limits.device {
                return Err(Error::new("disk_workspace_changed"));
            }
            let authority = DiskCommand::authority(&capture.bot)?;
            let request = DiskCommand {
                command,
                timeout_ms,
                confined,
                model: capture.model.clone(),
                effort: capture.effort.clone(),
                speed: capture.speed,
                authority,
                environment: environment_key(&registry),
            };
            Ok::<_, Error>((root, folder, request))
        });
        let (root, folder, request) = tokio::select! {
            biased;
            why = &mut stopping => return Err(Error::with("step_stopped", why.unwrap_or("its call ended"))),
            ready = cord.clone().until_pulled(async { prepare.await.map_err(|_| Error::new("disk_workspace_unknown"))? }) => ready?,
        };
        let (parent, call) = (parent.to_owned(), call_id.to_owned());
        self.register_disk(cord, stopping, move |db| {
            db.disk_enqueue(
                turn,
                &parent,
                &call,
                limits,
                &root,
                &folder,
                &request,
                launch_until,
                generation,
                budget,
            )
        })
        .await
    }

    /// Cancellation is ordered at the writer. After the check, wait for
    /// the registration's commit even when a pause reaches the step.
    pub(in crate::server) async fn register_disk(
        &self,
        cord: Cord,
        mut stopping: oneshot::Receiver<&'static str>,
        put: impl FnOnce(&mut Database) -> Result<i64> + Send + 'static,
    ) -> Result<Outcome> {
        let id = self
            .store
            .op("disk_enqueue", move |db| {
                use tokio::sync::oneshot::error::TryRecvError;
                match stopping.try_recv() {
                    Ok(why) => return Err(Error::with("step_stopped", why)),
                    Err(TryRecvError::Closed) => return Err(Error::new("step_stopped")),
                    Err(TryRecvError::Empty) => {}
                }
                cord.check()?;
                put(db)
            })
            .await?;
        self.handles.disk_changed();
        Ok(Outcome::text(
            json!({"handle":format!("proc:{id}"),"background":true}).to_string(),
        ))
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

    async fn reject_disk(&self, process: i64, why: &'static str) -> Result<()> {
        let ended = self
            .store
            .op("disk_end", move |db| db.disk_end(process, None, why))
            .await?;
        if let Some(Lifted::Ended { result, ready }) = ended {
            self.handles.process_finished(process, result);
            if ready {
                self.handles.turn_ready();
            }
        }
        Ok(())
    }

    /// Register the hand-off before submitting the writer job. Until a
    /// collector takes over, the daemon waits for this registration too.
    pub(in crate::server) async fn claim_disk<T: Send + 'static>(
        &self,
        cord: Cord,
        draining: Arc<AtomicBool>,
        claim: impl FnOnce(&mut Database) -> Result<Option<T>> + Send + 'static,
    ) -> Result<Option<(T, agent_runtime::tools::Recorded)>> {
        let recording = self.registry.recording();
        let run = self
            .store
            .op("disk_claim", move |db| {
                if cord.check().is_err() || draining.load(Relaxed) {
                    return Ok(None);
                }
                claim(db)
            })
            .await?;
        Ok(run.map(|run| (run, recording)))
    }

    async fn sweep_disk(&self, cord: Cord, draining: Arc<AtomicBool>) -> Result<Option<u64>> {
        let mut next = u64::MAX;
        let mut after = None;
        loop {
            let now = now_ms() as i64;
            let page = self
                .store
                .read("disk_candidates", move |db| db.disk_candidates(now, after))
                .await?;
            if !page.due.is_empty() {
                for (process, closed) in page.due {
                    self.reject_disk(
                        process,
                        if closed {
                            "disk_authority_changed"
                        } else {
                            "approval_expired"
                        },
                    )
                    .await?;
                }
                return Ok(Some(now_ms()));
            }
            if page.heads.is_empty() && after.is_none() {
                return Ok(None);
            }
            if let Some(at) = page.deadline {
                next = next.min(at as u64);
            }
            for candidate in page.heads {
                if cord.check().is_err() || draining.load(Relaxed) {
                    return Ok(None);
                }
                let process = candidate.process;
                if !self.registry.admits() {
                    continue;
                }
                let folder = candidate.folder.path.clone();
                let root = candidate.root.path.clone();
                let registry = self.registry.clone();
                let sample = tokio::task::spawn_blocking(move || {
                    let root = candidate
                        .root
                        .reopen()
                        .map_err(|_| "disk_workspace_changed")?;
                    let folder = candidate
                        .folder
                        .reopen()
                        .map_err(|_| "disk_workspace_changed")?;
                    let checked = std::time::Instant::now();
                    let run = agent_client::config::run().ok_or("disk_unavailable")?;
                    let permit = agent_client::disk::claim(&run, &folder, candidate.limits)
                        .map_err(|_| "disk_unavailable")?;
                    Ok::<_, &'static str>(permit.map(|permit| {
                        (
                            environment_key(&registry),
                            DiskLaunch {
                                root,
                                folder,
                                permit,
                                checked,
                                expires: candidate.expires,
                            },
                        )
                    }))
                })
                .await
                .unwrap_or(Err("disk_unavailable"));
                let (environment, disk) = match sample {
                    Ok(Some(disk)) => disk,
                    Ok(None) => continue,
                    Err(why) => {
                        self.reject_disk(process, why).await?;
                        next = now_ms();
                        continue;
                    }
                };
                let registry = self.registry.clone();
                let claim = self
                    .claim_disk(cord.clone(), draining.clone(), move |db| {
                        if disk.checked.elapsed() >= Duration::from_secs(2) {
                            return Ok(None);
                        }
                        let Some(queued) = registry.disk_slot(disk) else {
                            return Ok(None);
                        };
                        let Some(run) = db.disk_claim(process, &environment)? else {
                            return Ok(None);
                        };
                        Ok(Some((run, registry.stopper(process), queued)))
                    })
                    .await;
                let (
                    (
                        DiskRun {
                            bot,
                            turn,
                            call_id,
                            request,
                        },
                        stopper,
                        queued,
                    ),
                    recording,
                ) = match claim {
                    Ok(Some(run)) => run,
                    Ok(None) => continue,
                    Err(error)
                        if matches!(
                            error.code.as_str(),
                            "approval_expired" | "disk_authority_changed" | "bot_not_found"
                        ) =>
                    {
                        self.reject_disk(
                            process,
                            if error.code == "approval_expired" {
                                "approval_expired"
                            } else {
                                "disk_authority_changed"
                            },
                        )
                        .await?;
                        next = now_ms();
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                let (sender, receiver) = oneshot::channel();
                let outputs = Outputs::of(&bot, root.clone(), self.registry.daemon());
                let spill = outputs.clone().map(|outputs| outputs.spill(turn, &call_id));
                self.collect(
                    &bot.name, turn, process, &call_id, receiver, outputs, None, false,
                );
                drop(recording);
                let sandbox = if request.confined {
                    let (settings, daemon, id) = (
                        bot.settings.clone(),
                        self.registry.daemon().clone(),
                        bot.bot_id,
                    );
                    match tokio::task::spawn_blocking(move || {
                        bot_sandbox(&settings, &root, id, &daemon)
                    })
                    .await
                    {
                        Ok(Ok(Some(policy))) => Some(Arc::new(policy)),
                        _ => {
                            let _ = sender.send(fail("sandbox_unavailable"));
                            continue;
                        }
                    }
                } else {
                    None
                };
                let environment = commands_environment(
                    &bot,
                    &request.model,
                    (&bot.name, bot.bot_id),
                    turn,
                    (request.effort.as_deref(), request.speed),
                    bot.created_by.as_deref().zip(bot.created_by_id),
                );
                self.registry.background(
                    cord.clone(),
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
                next = now_ms();
            }
            after = page.after;
            if after.is_none() {
                // A long sweep must not keep the next one permanently due.
                return Ok(Some(next.min(now_ms() + 2000)));
            }
        }
    }
}
