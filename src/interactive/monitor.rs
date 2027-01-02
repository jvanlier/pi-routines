//! Scoped, assignment-owned monitor. An unobservable runtime is not a wait or success.

use std::{
    fs::{self, File, OpenOptions},
    io::Read,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::OpenOptionsExt,
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{
    ObservationLoss,
    desktop::{Desktop, Terminal},
    recovery::GuestIdentity,
    runner::{GuestScope, clean_absolute, now},
    wrapper::WrapperProcess,
};
use crate::scheduler::Liveness;
use crate::store::{
    EventKind, Status, Store,
    outcomes::{Applied, Channel, Observation, Signal},
};

const HANDOFF_LIMIT: Duration = Duration::from_secs(60);
const ACTIVE_CORE_POLL: Duration = Duration::from_millis(750);
const WAITING_CORE_POLL: Duration = Duration::from_secs(3);

pub(super) struct Monitor {
    id: i64,
    channel: Channel,
    original_repo: Option<(u64, u64)>,
    root: PathBuf,
    dir: File,
    next_frame: u32,
    next_signal: i64,
    last_at: i64,
    startup_deadline: Option<i64>,
    runtime: Option<Runtime>,
    attached: bool,
    outcome_bound: bool,
    trust: bool,
    move_target: Option<PathBuf>,
    handoff_deadline: Option<Instant>,
    handoff_paused: Option<Instant>,
}

pub(super) struct HostTerminal {
    pub desktop: Desktop,
    pub terminal: Terminal,
    pub wrapper: WrapperProcess,
}

impl HostTerminal {
    pub(super) fn live(&self) -> Result<Terminal> {
        self.wrapper.verify_original()?;
        let core = self.desktop.observe_terminal(&self.terminal.address)?;
        if core.pid != self.terminal.pid
            || core.created_ms != self.terminal.created_ms
            || core.state != "live"
            || core.keep
        {
            return Err(ObservationLoss::Identity.into());
        }
        Ok(core)
    }
}

#[derive(Serialize, Deserialize)]
struct Cursor {
    next_frame: u32,
    next_signal: i64,
    runtime: Option<Runtime>,
    attached: bool,
    outcome_bound: bool,
    move_target: Option<PathBuf>,
    handoff_seconds: Option<i64>,
    saved_at: i64,
}

#[derive(Clone, Serialize, Deserialize)]
struct Runtime {
    session: String,
    cwd: PathBuf,
    file: PathBuf,
    pid: u32,
    process: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame {
    execution: i64,
    sequence: u32,
    session: String,
    cwd: PathBuf,
    file: PathBuf,
    pid: u32,
    kind: String,
    reason: Option<String>,
    previous: Option<PathBuf>,
    parent: Option<PathBuf>,
    target: Option<PathBuf>,
    turn: Option<u32>,
    clean: Option<bool>,
    moving: Option<bool>,
}

impl Frame {
    fn rebuilds(&self, old: &Runtime, target: &Path) -> bool {
        self.cwd == target
            && self.reason.as_deref() == Some("resume")
            && self.session == old.session
            && self.pid == old.pid
            && self.previous.as_ref() == Some(&old.file)
            && self.parent.as_ref() == Some(&old.file)
            && self.file != old.file
    }
}

impl Monitor {
    pub(super) fn prepare(
        id: i64,
        channel: Channel,
        original_repo: Option<(u64, u64)>,
        guest: &GuestScope,
    ) -> Result<Self> {
        let loader = channel.extension();
        let root = loader
            .parent()
            .context("missing outcome loader directory")?
            .join("observe");
        fs::create_dir(&root)?;
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&root)?;
        let path = serde_json::to_string(&guest.guest_loader(&loader)?)?;
        fs::write(
            root.join("observe.ts"),
            format!(
                "import outcomes from {path};\n{}",
                include_str!("../../extensions/outcomes/observe.ts")
            ),
        )?;
        fs::write(
            root.join("scope.json"),
            json!({"execution": id}).to_string(),
        )?;
        Ok(Self {
            id,
            channel,
            original_repo,
            root,
            dir,
            next_frame: 1,
            next_signal: 1,
            last_at: now(),
            startup_deadline: None,
            runtime: None,
            attached: false,
            outcome_bound: false,
            trust: false,
            move_target: None,
            handoff_deadline: None,
            handoff_paused: None,
        })
    }

    pub(super) fn recover(
        id: i64,
        store: &mut Store,
        guest: &GuestScope,
        original_repo: Option<(u64, u64)>,
    ) -> Result<Self> {
        let channel = store.reopen_outcomes(id, &guest.workspace)?;
        let root = channel
            .extension()
            .parent()
            .context("missing outcome loader directory")?
            .join("observe");
        let dir = channel.observer_directory()?;
        store.note_recovery_gap(id, now())?;
        let (next_signal, last_at, trust) = store
            .outcome_cursor(id)?
            .context("missing outcome cursor")?;
        let cursor = store
            .launch_state(id)?
            .cursor
            .map(|value| serde_json::from_str::<Cursor>(&value))
            .transpose()?;
        ensure!(
            cursor.as_ref().map_or(1, |cursor| cursor.next_signal) == next_signal,
            "observer stopped between cursor and outcome commits"
        );
        let mut monitor = Self {
            id,
            channel,
            original_repo,
            root,
            dir,
            next_frame: 1,
            next_signal,
            last_at,
            startup_deadline: None,
            runtime: None,
            attached: false,
            outcome_bound: false,
            trust,
            move_target: None,
            handoff_deadline: None,
            handoff_paused: None,
        };
        if let Some(cursor) = cursor {
            monitor.next_frame = cursor.next_frame;
            monitor.runtime = cursor.runtime;
            monitor.attached = cursor.attached;
            monitor.outcome_bound = cursor.outcome_bound;
            monitor.move_target = cursor.move_target;
            if let Some(seconds) = cursor.handoff_seconds {
                let here = Instant::now();
                let elapsed = if trust {
                    0
                } else {
                    now().saturating_sub(cursor.saved_at).max(0)
                };
                monitor.handoff_deadline =
                    Some(here + Duration::from_secs(seconds.saturating_sub(elapsed).max(0) as u64));
                monitor.handoff_paused = trust.then_some(here);
            }
        }
        Ok(monitor)
    }

    fn cursor(&self, next_signal: i64, next_frame: u32) -> Result<String> {
        let observation_time = self.handoff_paused.unwrap_or_else(Instant::now);
        let cursor = Cursor {
            next_frame,
            next_signal,
            runtime: self.runtime.clone(),
            attached: self.attached,
            outcome_bound: self.outcome_bound,
            move_target: self.move_target.clone(),
            handoff_seconds: self.handoff_deadline.map(|deadline| {
                deadline
                    .saturating_duration_since(observation_time)
                    .as_secs() as i64
            }),
            saved_at: now(),
        };
        Ok(serde_json::to_string(&cursor)?)
    }

    fn checkpoint(&self, store: &Store) -> Result<()> {
        let cursor = self.cursor(self.next_signal, self.next_frame)?;
        retry_db(self.budget(), || {
            Ok(store.checkpoint_monitor(self.id, &cursor)?)
        })
    }

    pub(super) fn extension(&self) -> PathBuf {
        self.root.join("observe.ts")
    }

    pub(super) fn run(
        &mut self,
        mut store: Store,
        host: HostTerminal,
        guest: GuestScope,
        cwd: PathBuf,
        stopped: Arc<AtomicBool>,
    ) {
        let result: Result<bool> = (|| {
            store.bound_monitor_contention()?;
            let mut next_core = Instant::now();
            loop {
                let row = retry_db(Budget::default(), || Ok(store.execution(self.id)?))?
                    .context("assignment disappeared")?;
                if matches!(
                    row.status,
                    Status::Succeeded | Status::Failed | Status::Cancelled
                ) {
                    return Ok(true);
                }
                // Internal shutdown is not evidence that the guest or tab was lost.
                if stopped.load(Ordering::Acquire) {
                    return Ok(false);
                }
                if row.status == Status::Stopping {
                    return self.stop(&mut store, &host, &guest, "interactive cancellation");
                }
                self.startup_deadline = retry_db(Budget::default(), || {
                    store.outcome_startup_deadline(self.id)
                })?;
                self.budget().check()?;
                let frame = self.next_frame()?;
                // A buffered settle cannot prove it preceded terminal loss.
                // Verify liveness *after* observing it, not from an earlier poll.
                let fresh = frame.as_ref().is_some_and(|frame| {
                    requires_fresh_proof(&frame.kind, self.move_target.is_some())
                });
                if fresh || Instant::now() >= next_core {
                    let core = retry_observation(
                        self.budget(),
                        "Core terminal observation unavailable after retry; verify original terminal",
                        || host.live(),
                    )?;
                    let before = self.trust;
                    self.poll_trust(&mut store, &core)?;
                    if self.trust != before {
                        self.checkpoint(&store)?;
                    }
                    let cadence = if row.status == Status::Waiting && self.move_target.is_none() {
                        WAITING_CORE_POLL
                    } else {
                        ACTIVE_CORE_POLL
                    };
                    next_core = Instant::now() + cadence;
                }
                if stopped.load(Ordering::Acquire) {
                    return Ok(false);
                }
                if let Some(frame) = frame {
                    self.observe(&mut store, &guest, &cwd, frame)?;
                    self.checkpoint(&store)?;
                } else {
                    thread::sleep(
                        if row.status == Status::Waiting && self.move_target.is_none() {
                            Duration::from_millis(400)
                        } else {
                            Duration::from_millis(80)
                        },
                    );
                }
            }
        })();
        let result = if result.is_err()
            && store
                .execution(self.id)
                .ok()
                .flatten()
                .is_some_and(|row| row.status == Status::Stopping)
        {
            self.stop(&mut store, &host, &guest, "interactive cancellation")
        } else if result.as_ref().err().is_some_and(|error| {
            matches!(
                error.downcast_ref::<ObservationLoss>(),
                Some(
                    ObservationLoss::StartupTimeout
                        | ObservationLoss::AttachmentTimeout
                        | ObservationLoss::HandoffTimeout
                )
            )
        }) {
            let reason = result.as_ref().unwrap_err().to_string();
            self.stop(&mut store, &host, &guest, &reason)
        } else if result.is_err()
            && GuestIdentity::load(&store, self.id)
                .is_ok_and(|identity| identity.liveness(&guest) == Liveness::Absent)
        {
            store
                .finish_stopped(
                    self.id,
                    now(),
                    "interactive interrupted: original guest verified absent",
                )
                .map(|()| true)
                .map_err(Into::into)
        } else {
            result
        };
        self.finish(&mut store, result, &stopped);
    }

    fn stop(
        &mut self,
        store: &mut Store,
        host: &HostTerminal,
        guest: &GuestScope,
        reason: &str,
    ) -> Result<bool> {
        let confirmed = self
            .interrupt(store, host, guest, Duration::from_secs(8))
            .unwrap_or_else(|_| {
                GuestIdentity::load(store, self.id)
                    .is_ok_and(|identity| identity.liveness(guest) == Liveness::Absent)
            });
        let detail = match (reason, confirmed) {
            ("interactive cancellation", true) => "interactive cancellation: stop verified",
            ("interactive cancellation", false) => "interactive cancellation: stop unconfirmed",
            // Preserve the exact timeout reason consumed by the notifier.
            _ => reason,
        };
        if confirmed {
            store.finish_stopped(self.id, now(), detail)?;
        } else {
            store.record_monitor_fault(self.id, now(), detail)?;
        }
        Ok(true)
    }

    fn interrupt(
        &mut self,
        store: &Store,
        host: &HostTerminal,
        guest: &GuestScope,
        timeout: Duration,
    ) -> Result<bool> {
        let identity = GuestIdentity::load(store, self.id);
        if identity
            .as_ref()
            .is_ok_and(|identity| identity.liveness(guest) == Liveness::Absent)
        {
            return Ok(true);
        }
        host.live()?;
        // Publish only to the original assignment's observer. Even before a
        // guest PID is known a delayed startup must not take its initial input.
        self.mark("interrupt")?;
        let identity = identity?;
        let Some(runtime) = &self.runtime else {
            return Ok(false);
        };
        if self.move_target.is_some() || !self.outcome_bound {
            return Ok(false);
        }
        ensure!(
            runtime.pid == identity.pid && runtime.process == identity.key,
            "interrupt target changed"
        );
        ensure!(
            identity.liveness(guest) == Liveness::Live,
            "interrupt guest not proven live"
        );
        let until = Instant::now() + timeout;
        let mut acknowledgement = false;
        while Instant::now() < until {
            if let Some(frame) = self.next_frame()? {
                ensure!(
                    frame.sequence == self.next_frame
                        && frame.execution == self.id
                        && frame.pid == runtime.pid
                        && frame.cwd == runtime.cwd
                        && frame.file == runtime.file
                        && frame.session == runtime.session,
                    "interrupt evidence no longer matches runtime"
                );
                self.next_frame += 1;
                match frame.kind.as_str() {
                    "interrupted" => acknowledgement = true,
                    "turn-start" | "resume" | "human-input" | "question" => acknowledgement = false,
                    "attach" | "move-requested" | "missed-attachment" => break,
                    _ => (),
                }
                continue;
            }
            // An observer file alone cannot clear exclusion. The original Core
            // must also independently report a settled Pi on the exact tab.
            if acknowledgement {
                let settled = host
                    .live()?
                    .status
                    .as_ref()
                    .is_some_and(|status| status.is_pi_settled());
                if settled
                    && identity.liveness(guest) != Liveness::Unknown
                    && self.next_frame()?.is_none()
                {
                    return Ok(true);
                }
            }
            thread::sleep(Duration::from_millis(80));
        }
        Ok(identity.liveness(guest) == Liveness::Absent)
    }

    fn finish(&self, store: &mut Store, result: Result<bool>, stopped: &AtomicBool) {
        match result {
            Ok(true) => {
                let _ = self.mark("finished");
                let _ = self.channel.disarm();
            }
            Ok(false) => {}
            Err(error) => {
                let fault = error
                    .downcast_ref::<ObservationLoss>()
                    .copied()
                    .unwrap_or(ObservationLoss::Internal);
                self.persist_fault(store, fault, stopped);
            }
        }
    }

    fn budget(&self) -> Budget {
        Budget {
            startup: self.startup_deadline,
            handoff: self
                .handoff_deadline
                .filter(|_| self.handoff_paused.is_none()),
        }
    }

    fn persist_fault(&self, store: &mut Store, fault: ObservationLoss, stopped: &AtomicBool) {
        let reason = fault.to_string();
        let mut delay = Duration::from_millis(250);
        loop {
            // Do not require a valid guest file, channel or input cursor to fail
            // closed. Keep retrying this host-only write while the daemon lives;
            // the already durable active claim excludes until it succeeds.
            if retry_db(Budget::default(), || {
                Ok(store.record_monitor_fault(self.id, now(), &reason)?)
            })
            .is_ok()
            {
                let _ = self.mark("finished");
                let _ = self.channel.disarm();
                return;
            }
            if delay == Duration::from_millis(250) {
                eprintln!(
                    "Interactive assignment {}: {reason}; cannot persist yet, claim remains excluded",
                    self.id
                );
            }
            if stopped.load(Ordering::Acquire) {
                return;
            }
            thread::sleep(delay);
            delay = (delay * 2).min(Duration::from_secs(2));
        }
    }

    fn poll_trust(&mut self, store: &mut Store, terminal: &Terminal) -> Result<()> {
        // Observe the actual native Pi OSC status record, not screen text or
        // pre-trust hook calls. The initial or replacing runtime is not bound yet.
        if self.runtime.is_some() && self.move_target.is_none() {
            return Ok(());
        }
        let Some(status) = terminal.status.as_ref() else {
            return Ok(());
        };
        if status.is_project_trust() && !self.trust {
            self.signal(store, Signal::TrustWait)?;
            self.trust = true;
            self.startup_deadline = None;
            if self.handoff_deadline.is_some() {
                self.handoff_paused = Some(Instant::now());
            }
        } else if self.trust
            && status.app.as_deref() == Some("pi")
            && matches!(status.state.as_str(), "working" | "idle" | "done")
        {
            self.end_trust(store, false)?;
        }
        Ok(())
    }

    fn end_trust(&mut self, store: &mut Store, revisit_frame: bool) -> Result<()> {
        if self.trust {
            self.signal_with_cursor(store, Signal::TrustResume, revisit_frame)?;
            self.trust = false;
            self.startup_deadline = retry_db(Budget::default(), || {
                store.outcome_startup_deadline(self.id)
            })?;
            if let Some(paused) = self.handoff_paused.take() {
                self.handoff_deadline = self
                    .handoff_deadline
                    .map(|deadline| deadline + paused.elapsed());
            }
        }
        Ok(())
    }

    fn observe(
        &mut self,
        store: &mut Store,
        guest: &GuestScope,
        launch_cwd: &Path,
        frame: Frame,
    ) -> Result<()> {
        ensure!(
            frame.execution == self.id && frame.sequence == self.next_frame && frame.pid > 1,
            ObservationLoss::Evidence(
                "foreign or out-of-sequence lifecycle frame; verify observer identity"
            )
        );
        self.next_frame += 1;
        if frame.kind == "attach" {
            return self.attach(store, guest, launch_cwd, frame);
        }
        let runtime = self.runtime.as_ref().context(ObservationLoss::Evidence(
            "lifecycle event before verified attachment",
        ))?;
        ensure!(
            frame.session == runtime.session
                && frame.file == runtime.file
                && frame.cwd == runtime.cwd
                && frame.pid == runtime.pid,
            ObservationLoss::Evidence("lifecycle frame does not match the attached runtime")
        );
        match frame.kind.as_str() {
            "turn-start" => {
                if !self.attached {
                    self.attached = true;
                    self.outcome_bound = true;
                    self.handoff_deadline = None;
                    self.signal_with_cursor(store, Signal::Attached, true)?;
                }
                self.signal(
                    store,
                    Signal::Start(
                        frame
                            .turn
                            .context(ObservationLoss::Evidence("turn start missing turn number"))?,
                    ),
                )?;
            }
            "turn-end" => self.signal(
                store,
                Signal::End {
                    turn: frame
                        .turn
                        .context(ObservationLoss::Evidence("turn end missing turn number"))?,
                    clean: frame
                        .clean
                        .context(ObservationLoss::Evidence("turn end missing outcome"))?,
                },
            )?,
            "question" => self.signal(store, Signal::Question)?,
            "resume" | "human-input" => {
                if !self.trust
                    && retry_db(self.budget(), || Ok(store.execution(self.id)?))?
                        .is_some_and(|row| row.status == Status::Waiting)
                {
                    self.signal(store, Signal::Resume)?;
                }
            }
            "move-requested" => {
                ensure!(
                    self.attached && self.move_target.is_none(),
                    ObservationLoss::Evidence(
                        "move requested without a verified attachment or during another move"
                    )
                );
                let target = frame.target.context(ObservationLoss::Evidence(
                    "move result has no canonical target",
                ))?;
                ensure!(
                    target != runtime.cwd,
                    ObservationLoss::Evidence("move target did not change cwd")
                );
                let host_target = guest.host_cwd(&target)?;
                // The handoff budget starts at the move evidence, not after verification.
                self.handoff_deadline = Some(Instant::now() + HANDOFF_LIMIT);
                self.verify_target(guest, &host_target)?;
                self.move_target = Some(target);
            }
            "settled" if self.move_target.is_some() => {
                ensure!(
                    frame.moving == Some(true) && frame.clean == Some(true),
                    ObservationLoss::Evidence(
                        "settle did not match the pending clean worktree handoff"
                    )
                );
            }
            "settled" => {
                ensure!(
                    frame.moving == Some(false),
                    ObservationLoss::Evidence(
                        "agent settle has no matching handoff or is malformed"
                    )
                );
                let loader = guest.guest_loader(&self.extension())?;
                if retry_observation(
                    self.budget(),
                    "guest process observation unavailable at settle; verify scoped Lima transport",
                    || guest.guest_process(runtime.pid, &runtime.cwd, &loader),
                )? != runtime.process
                {
                    return Err(ObservationLoss::Identity.into());
                }
                self.signal(
                    store,
                    Signal::Settled {
                        clean: frame
                            .clean
                            .context(ObservationLoss::Evidence("settle missing outcome"))?,
                    },
                )?;
            }
            "missed-attachment" => return Err(ObservationLoss::AttachmentTimeout.into()),
            _ => anyhow::bail!(ObservationLoss::Evidence(
                "unsupported lifecycle frame; verify installed Pi observer version"
            )),
        }
        Ok(())
    }

    fn attach(
        &mut self,
        store: &mut Store,
        guest: &GuestScope,
        launch_cwd: &Path,
        frame: Frame,
    ) -> Result<()> {
        let host_file = guest.host_session(&frame.file)?;
        let host_cwd = guest.host_cwd(&frame.cwd)?;
        ensure!(
            clean_absolute(&host_file) && host_file.extension().is_some_and(|ext| ext == "jsonl"),
            ObservationLoss::Evidence("session file outside verified guest mount scope")
        );
        // Pi may not create the file until its first model reply. Existing
        // ancestors and files must not resolve through a symlink.
        let mut existing = host_file.as_path();
        loop {
            match fs::symlink_metadata(existing) {
                Ok(metadata) => {
                    ensure!(
                        !metadata.file_type().is_symlink(),
                        ObservationLoss::Evidence(
                            "session file path is a symlink; verify guest mount scope"
                        )
                    );
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    existing = existing.parent().context("missing session path scope")?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        ensure!(
            existing.canonicalize()?.as_path() == existing,
            ObservationLoss::Evidence("session file resolved outside its verified mount path")
        );
        if let Some(old) = &self.runtime {
            ensure!(
                self.attached
                    && self
                        .move_target
                        .as_deref()
                        .is_some_and(|target| frame.rebuilds(old, target)),
                ObservationLoss::Evidence(
                    "replacement runtime did not match the verified worktree handoff"
                )
            );
            self.verify_target(guest, &host_cwd)?;
        } else {
            ensure!(
                frame.reason.as_deref() == Some("startup")
                    && host_cwd == launch_cwd
                    && frame.previous.is_none(),
                ObservationLoss::Evidence(
                    "initial runtime does not match the validated launch directory"
                )
            );
        }
        let loader = guest.guest_loader(&self.extension())?;
        let identity = retry_observation(
            self.budget(),
            "guest process observation unavailable at attachment; verify scoped Lima transport",
            || GuestIdentity::bind(guest, frame.pid, &frame.cwd, &loader),
        )?;
        retry_db(self.budget(), || {
            Ok(store.pin_guest(self.id, &serde_json::to_string(&identity)?)?)
        })?;
        let process = identity.key;
        if self
            .runtime
            .as_ref()
            .is_some_and(|old| old.process != process)
        {
            return Err(ObservationLoss::Identity.into());
        }
        self.end_trust(store, true)?;
        let moved = self.runtime.is_some();
        if moved {
            self.signal(store, Signal::Handoff)?;
            // Do not retry the whole replacement: the binding may already
            // have committed before publication failed.
            self.channel = store.replace_outcomes(self.id, &self.channel).context(
                ObservationLoss::Evidence(
                    "could not publish verified runtime replacement; reconcile outcome channel",
                ),
            )?;
        } else {
            // Store identity is not yet attached to #8 until its ready record
            // exists (the observer's session hook runs first).
            retry_db(self.budget(), || {
                Ok(store.record_next(
                    self.id,
                    now(),
                    EventKind::Observation("verified guest process"),
                    &format!("initial guest process {} identity {process}", frame.pid),
                )?)
            })?;
        }
        let file_ref = host_file
            .to_str()
            .context("invalid session path encoding")?;
        retry_db(self.budget(), || {
            Ok(store.record_next(
                self.id,
                now(),
                EventKind::Session(file_ref),
                "current scoped Pi session file",
            )?)
        })?;
        self.runtime = Some(Runtime {
            session: frame.session,
            cwd: frame.cwd,
            file: frame.file,
            pid: frame.pid,
            process,
        });
        self.move_target = None;
        self.attached = false;
        if moved {
            self.channel
                .acknowledge_replacement(&self.dir, frame.sequence)?;
        } else {
            self.mark(&format!("attached-{}", frame.sequence))?;
        }
        Ok(())
    }

    fn signal(&mut self, store: &mut Store, signal: Signal) -> Result<()> {
        self.signal_with_cursor(store, signal, false)
    }

    fn signal_with_cursor(
        &mut self,
        store: &mut Store,
        signal: Signal,
        revisit_frame: bool,
    ) -> Result<()> {
        let at = now().max(self.last_at);
        // Initial runtime observation can precede #8's own attachment. A
        // replacement, by contrast, retains the verified session in SQLite.
        let session = self
            .runtime
            .as_ref()
            .filter(|_| self.outcome_bound || matches!(signal, Signal::Attached))
            .map(|runtime| runtime.session.as_str());
        let cursor = if matches!(signal, Signal::Handoff) {
            // Handoff also replaces the channel and publishes a new binding.
            // An interruption inside that protocol fails closed on restart.
            None
        } else {
            Some(self.cursor(
                self.next_signal + 1,
                self.next_frame - u32::from(revisit_frame),
            )?)
        };
        let applied = retry_db(self.budget(), || {
            store.record_interactive_outcome(
                self.id,
                &self.channel,
                Observation {
                    sequence: self.next_signal,
                    at,
                    session,
                    signal,
                },
                cursor.as_deref(),
            )
        })?;
        ensure!(
            matches!(applied, Applied::Recorded | Applied::Disarmed),
            ObservationLoss::Evidence(
                "outcome receiver rejected lifecycle evidence; reconcile channel"
            )
        );
        self.next_signal += 1;
        self.last_at = at;
        Ok(())
    }

    fn next_frame(&self) -> Result<Option<Frame>> {
        // Fixed marker names only: do not copy guest-controlled reason text.
        for (marker, reason) in [
            ("fault-quota", "lifecycle frame quota exhausted"),
            (
                "fault-frame",
                "observer could not encode scoped lifecycle evidence",
            ),
            (
                "fault-write",
                "observer could not persist scoped lifecycle evidence",
            ),
        ] {
            if self.open_leaf(marker)?.is_some() {
                return Err(ObservationLoss::Evidence(reason).into());
            }
        }
        ensure!(
            self.next_frame <= 2048,
            ObservationLoss::Evidence("lifecycle frame quota exhausted")
        );
        let Some(file) = self.open_leaf(&format!("{}.json", self.next_frame))? else {
            return Ok(None);
        };
        ensure!(
            file.metadata()?.is_file(),
            ObservationLoss::Evidence("lifecycle evidence is not a regular file")
        );
        let mut bytes = Vec::new();
        file.take(4097).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= 4096,
            ObservationLoss::Evidence("lifecycle frame exceeded byte quota")
        );
        Ok(Some(serde_json::from_slice(&bytes).map_err(|_| {
            ObservationLoss::Evidence("malformed scoped lifecycle frame")
        })?))
    }

    fn verify_target(&self, guest: &GuestScope, target: &Path) -> Result<()> {
        retry_observation(
            self.budget(),
            "worktree verification unavailable after retry; verify original repository",
            || guest.verify_target(target, self.original_repo),
        )
    }

    fn open_leaf(&self, leaf: &str) -> Result<Option<File>> {
        open_leaf(&self.dir, leaf)
    }

    fn mark(&self, leaf: &str) -> Result<()> {
        mark(&self.dir, leaf)
    }
}

pub(super) fn repair_finished(channel: &Channel) -> Result<()> {
    match channel.observer_directory() {
        Ok(dir) => mark(&dir, "finished"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()), // Headless.
        Err(error) => Err(error.into()),
    }
}

fn open_leaf(dir: &File, leaf: &str) -> Result<Option<File>> {
    let name = std::ffi::CString::new(leaf)?;
    // SAFETY: name is a NUL-terminated leaf name and dir is a pinned fd.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        if error.raw_os_error() == Some(libc::ELOOP) {
            return Err(ObservationLoss::Evidence("observer evidence path is a symlink").into());
        }
        return Err(error.into());
    }
    // SAFETY: successful openat returns a new, owned fd.
    Ok(Some(unsafe { File::from_raw_fd(fd) }))
}

fn mark(dir: &File, leaf: &str) -> Result<()> {
    let name = std::ffi::CString::new(leaf)?;
    // SAFETY: names are NUL-terminated fixed leaves and dir is a pinned fd.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::AlreadyExists
            && open_leaf(dir, leaf)?.is_some_and(|file| {
                file.metadata()
                    .is_ok_and(|metadata| metadata.is_file() && metadata.len() == 0)
            })
        {
            return Ok(());
        }
        return Err(error.into());
    }
    // SAFETY: successful openat returns a new, owned fd.
    unsafe { File::from_raw_fd(fd) }.sync_all()?;
    dir.sync_all()?;
    Ok(())
}

fn requires_fresh_proof(kind: &str, moving: bool) -> bool {
    kind == "attach" || kind == "settled" && !moving
}

#[derive(Clone, Copy, Default)]
struct Budget {
    startup: Option<i64>,
    handoff: Option<Instant>,
}

impl Budget {
    fn check(self) -> Result<()> {
        if self.startup.is_some_and(|deadline| now() >= deadline) {
            return Err(ObservationLoss::StartupTimeout.into());
        }
        if self
            .handoff
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(ObservationLoss::HandoffTimeout.into());
        }
        Ok(())
    }
}

/// Two bounded probe attempts. Never retry contradictory evidence and never
/// accept a result or extend the budget after a deadline, even during backoff.
fn retry_observation<T>(
    budget: Budget,
    unavailable: &'static str,
    mut f: impl FnMut() -> Result<T>,
) -> Result<T> {
    for attempt in 0..2 {
        budget.check()?;
        let result = f();
        budget.check()?;
        match result {
            Err(error) if error.downcast_ref::<ObservationLoss>().is_none() => {
                if attempt == 0 {
                    thread::sleep(Duration::from_millis(100));
                }
            }
            result => return result,
        }
    }
    Err(ObservationLoss::Unavailable(unavailable).into())
}

fn retry_db<T>(budget: Budget, mut f: impl FnMut() -> Result<T>) -> Result<T> {
    for attempt in 0..3 {
        budget.check()?;
        match f() {
            Err(error) if error.chain().any(|cause| matches!(cause.downcast_ref::<rusqlite::Error>(), Some(rusqlite::Error::SqliteFailure(code, _)) if matches!(code.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked))) => {
                if attempt < 2 { thread::sleep(Duration::from_millis(50 << attempt)); }
            }
            // Do not discard a successful commit merely because time advanced.
            result => return result,
        }
    }
    budget.check()?;
    Err(ObservationLoss::DatabaseContention.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_commands_retry_but_exhaustion_is_a_distinct_health_fault() {
        let mut calls = 0;
        let budget = Budget::default();
        let reason = "probe unavailable after retry";
        let value = retry_observation(budget, reason, || {
            calls += 1;
            if calls == 1 {
                anyhow::bail!("synthetic command timeout");
            }
            Ok(12)
        })
        .unwrap();
        assert_eq!((calls, value), (2, 12));
        calls = 0;
        let error = retry_observation::<()>(budget, reason, || {
            calls += 1;
            Err(ObservationLoss::Identity.into())
        })
        .unwrap_err();
        assert_eq!(calls, 1);
        assert!(matches!(
            error.downcast_ref::<ObservationLoss>(),
            Some(ObservationLoss::Identity)
        ));
        calls = 0;
        let error = retry_observation::<()>(budget, reason, || {
            calls += 1;
            anyhow::bail!("indeterminate terminal query")
        })
        .unwrap_err();
        assert_eq!(calls, 2);
        assert!(matches!(
            error.downcast_ref::<ObservationLoss>(),
            Some(ObservationLoss::Unavailable(
                "probe unavailable after retry"
            ))
        ));
    }

    #[test]
    fn busy_sqlite_writes_retry_but_internal_sql_errors_do_not() {
        let mut calls = 0;
        retry_db(Budget::default(), || {
            calls += 1;
            if calls < 3 {
                return Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                    None,
                )
                .into());
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(calls, 3);
        let error = retry_db::<()>(Budget::default(), || {
            calls += 1;
            Err(rusqlite::Error::InvalidQuery.into())
        })
        .unwrap_err();
        assert_eq!(calls, 4);
        assert!(error.downcast_ref::<rusqlite::Error>().is_some());
    }

    #[test]
    fn backoff_does_not_make_another_probe_after_the_handoff_deadline() {
        let mut calls = 0;
        let budget = Budget {
            handoff: Some(Instant::now() + Duration::from_millis(50)),
            ..Budget::default()
        };
        let error = retry_observation::<()>(budget, "synthetic unavailable", || {
            calls += 1;
            anyhow::bail!("synthetic busy")
        })
        .unwrap_err();
        assert!(calls <= 1);
        assert!(matches!(
            error.downcast_ref::<ObservationLoss>(),
            Some(ObservationLoss::HandoffTimeout)
        ));
    }

    #[test]
    fn shutdown_leaves_active_but_bad_evidence_is_durably_unresolved() {
        use crate::store::{Claim, Definition, RoutineId, Snapshot, Trigger};
        for (case, expected) in [
            ("stop", None),
            ("db-stop", None),
            ("restart-trust", None),
            ("restart-finalized", None),
            ("interrupt-settled", None),
            ("interrupt-working", None),
            ("interrupt-stale", None),
            ("malformed", Some("malformed scoped lifecycle frame")),
            (
                "foreign",
                Some("foreign or out-of-sequence lifecycle frame; verify observer identity"),
            ),
            ("mount", Some("path outside verified guest mount scope")),
            ("quota", Some("lifecycle frame quota exhausted")),
        ] {
            let root = tempfile::tempdir().unwrap();
            let root = root.path().canonicalize().unwrap();
            let workspace = root.join("workspace");
            fs::create_dir(&workspace).unwrap();
            let database = root.join("state.sqlite");
            let mut store = Store::open(&database).unwrap();
            let routine = || RoutineId {
                source: "probe",
                name: "synthetic",
            };
            store
                .deploy(
                    Snapshot {
                        alias: "probe",
                        repository: &workspace,
                        revision: "synthetic",
                        routines: &[Definition {
                            name: "synthetic".into(),
                            schedule: "0 9 * * *".into(),
                            timezone: "UTC".into(),
                            body: "+++\nschedule = '0 9 * * *'\ncwd = '.'\n+++\nSynthetic".into(),
                        }],
                    },
                    1,
                )
                .unwrap();
            let claimed = if case == "restart-trust" { now() } else { 20 };
            let trigger = Trigger::Manual {
                reference_at: claimed,
            };
            let Claim::Claimed(id) = store.claim(routine(), 1, trigger, claimed).unwrap() else {
                panic!("expected launch claim");
            };
            assert!(
                store
                    .authorize_launch(id, "synthetic-digest", claimed)
                    .unwrap()
            );
            let channel = store.arm_outcomes(id, &workspace).unwrap();
            let mut guest = GuestScope {
                workspace: workspace.clone(),
                mount_covers: vec![workspace.clone()],
                session_root: root.join("sessions"),
                guest_workspace: PathBuf::from("/guest/workspace"),
                guest_session_root: PathBuf::from("/guest/sessions"),
                guest_mounts: vec![],
                excluded_handoff_mount: PathBuf::from("/handoffs"),
                git_common: None,
                repository_trust_scope_verified: false,
                limactl: PathBuf::new(),
                lima_home: PathBuf::new(),
                instance: "unused".into(),
            };
            let mut monitor = Monitor::prepare(id, channel, None, &guest).unwrap();
            if case.starts_with("interrupt-") {
                use super::super::{
                    desktop::tests::fake_core, recovery::Scope, runner::directory_identity,
                    wrapper::process_started,
                };
                use std::os::unix::fs::PermissionsExt;
                guest.lima_home = root.clone();
                guest.limactl = root.join("synthetic-lima");
                fs::write(&guest.limactl, "#!/bin/sh\nprintf 'running\\n'\n").unwrap();
                fs::set_permissions(&guest.limactl, fs::Permissions::from_mode(0o700)).unwrap();
                let instance = root.join(&guest.instance);
                fs::create_dir(&instance).unwrap();
                let scoped = Scope {
                    guest,
                    cwd: workspace.clone(),
                    original_repo: None,
                };
                store
                    .reserve_dispatch(id, &serde_json::to_string(&scoped).unwrap())
                    .unwrap();
                let key = "00000000-0000-0000-0000-000000000001:1234";
                store.pin_guest(id, &json!({"pid":42,"key":key,"instance_dir":directory_identity(&instance).unwrap()}).to_string()).unwrap();
                let socket = fake_core(&root);
                let pid = std::process::id() as i32;
                let pi_state = if case == "interrupt-working" {
                    "working"
                } else {
                    "done"
                };
                fs::write(root.join("terminal.json"), json!({"address":"t1", "pid":pid, "created_ms":10,
                    "keep":false, "state":"live", "cwd":workspace, "argv":[], "status":{"app":"pi", "state":pi_state}}).to_string()).unwrap();
                let desktop = Desktop::connect(PathBuf::new(), &socket, None).unwrap();
                let terminal = desktop.observe_terminal("t1").unwrap();
                let host = HostTerminal {
                    desktop,
                    terminal,
                    wrapper: WrapperProcess {
                        pid,
                        started: process_started(pid).unwrap(),
                    },
                };
                monitor.runtime = Some(Runtime {
                    session: "synthetic".into(),
                    cwd: "/guest/workspace".into(),
                    file: "/guest/sessions/test.jsonl".into(),
                    pid: 42,
                    process: key.into(),
                });
                monitor.outcome_bound = true;
                store.cancel(id, now(), true).unwrap();
                fs::write(monitor.root.join("1.json"), json!({"execution":id, "sequence":1, "kind":"interrupted",
                    "session":"synthetic", "cwd":"/guest/workspace", "file":"/guest/sessions/test.jsonl",
                    "pid":if case == "interrupt-stale" { 43 } else { 42 }}).to_string()).unwrap();
                if case == "interrupt-working" {
                    assert!(
                        !monitor
                            .interrupt(&store, &host, &scoped.guest, Duration::from_millis(150))
                            .unwrap()
                    );
                    assert_eq!(
                        store.execution(id).unwrap().unwrap().status,
                        Status::Stopping
                    );
                } else {
                    monitor
                        .stop(&mut store, &host, &scoped.guest, "interactive cancellation")
                        .unwrap();
                    let row = store.execution(id).unwrap().unwrap();
                    if case == "interrupt-settled" {
                        assert_eq!(row.status, Status::Cancelled);
                    } else {
                        assert_eq!(row.status, Status::Failed);
                        assert!(row.unresolved);
                    }
                }
                assert!(monitor.root.join("interrupt").exists());
                continue;
            }
            if case == "restart-finalized" {
                let scope = super::super::recovery::Scope {
                    guest,
                    cwd: workspace.clone(),
                    original_repo: None,
                };
                store
                    .reserve_dispatch(id, &serde_json::to_string(&scope).unwrap())
                    .unwrap();
                // Simulate process loss immediately after a terminal DB commit,
                // before either finalization marker reached the mounted channel.
                store
                    .finish_stopped(id, now(), "synthetic verified terminal failure")
                    .unwrap();
                let events = store.events(id).unwrap();
                assert!(!monitor.root.join("finished").exists());
                drop(store);
                let mut store = Store::open(&database).unwrap();
                super::super::recovery::repair_finalized(&mut store).unwrap();
                assert!(monitor.root.join("finished").exists());
                assert!(store.unfinished_disarms().unwrap().is_empty());
                assert_eq!(store.events(id).unwrap(), events);
                continue;
            }
            if case == "restart-trust" {
                // Crash immediately after the outcome commit, before the next
                // ordinary observer checkpoint. The trust budget stays suspended.
                monitor.signal(&mut store, Signal::TrustWait).unwrap();
                assert_eq!(store.outcome_startup_deadline(id).unwrap(), None);
                drop(monitor);
                drop(store);
                let mut store = Store::open(&database).unwrap();
                let mut monitor = Monitor::recover(id, &mut store, &guest, None).unwrap();
                assert!(monitor.trust);
                monitor.end_trust(&mut store, false).unwrap();
                assert!(store.outcome_startup_deadline(id).unwrap().unwrap() >= claimed + 600);
                assert_eq!(
                    store.execution(id).unwrap().unwrap().status,
                    Status::Starting
                );
                continue;
            }
            let outcome = match case {
                "stop" => Ok(false),
                "db-stop" => Err(ObservationLoss::Internal.into()),
                "malformed" => {
                    fs::write(monitor.root.join("1.json"), b"not json").unwrap();
                    monitor.next_frame().map(|_| true)
                }
                "quota" => {
                    fs::write(monitor.root.join("fault-quota"), b"").unwrap();
                    monitor.next_frame().map(|_| true)
                }
                _ => {
                    let frame = serde_json::from_value(json!({ "execution": if case == "foreign" { id + 1 } else { id }, "sequence": 1, "session": "synthetic", "cwd": "/guest/workspace", "file": "/outside/session.jsonl", "pid": 2, "kind": "attach", "reason": "startup" })).unwrap();
                    monitor
                        .observe(&mut store, &guest, &workspace, frame)
                        .map(|_| true)
                }
            };
            let locked = if case == "db-stop" {
                store.bound_monitor_contention().unwrap();
                let other = rusqlite::Connection::open(&database).unwrap();
                other.execute_batch("BEGIN IMMEDIATE;").unwrap();
                Some(other)
            } else {
                None
            };
            monitor.finish(
                &mut store,
                outcome,
                &AtomicBool::new(case.ends_with("stop")),
            );
            drop(locked);
            let mut reopened = Store::open(&database).unwrap();
            let row = reopened.execution(id).unwrap().unwrap();
            if let Some(reason) = expected {
                assert_eq!(row.status, Status::Failed);
                assert!(row.unresolved);
                assert_eq!(reopened.events(id).unwrap().last().unwrap().detail, reason);
                assert!(monitor.root.join("finished").exists());
            } else {
                assert_eq!(row.status, Status::Starting);
                assert!(!monitor.root.join("finished").exists());
            }
            assert_eq!(
                reopened.claim(routine(), 1, trigger, 30).unwrap(),
                Claim::Blocked(id)
            );
        }
    }

    #[test]
    fn final_settle_always_needs_liveness_after_seeing_the_frame() {
        assert!(requires_fresh_proof("settled", false));
        assert!(!requires_fresh_proof("settled", true));
        assert!(requires_fresh_proof("attach", true));
    }

    #[test]
    fn rebuild_requires_same_pid_session_and_both_file_links_to_the_expected_target() {
        let old = Runtime {
            pid: 40,
            session: "session".into(),
            cwd: "/checkout/main".into(),
            file: "/sessions/main.jsonl".into(),
            process: "boot:123".into(),
        };
        let target = Path::new("/checkout/topic");
        let make_frame = || Frame {
            execution: 1,
            sequence: 5,
            session: old.session.clone(),
            cwd: target.into(),
            file: "/sessions/topic.jsonl".into(),
            pid: old.pid,
            kind: "attach".into(),
            reason: Some("resume".into()),
            previous: Some(old.file.clone()),
            parent: Some(old.file.clone()),
            target: None,
            turn: None,
            clean: None,
            moving: None,
        };
        assert!(make_frame().rebuilds(&old, target));
        assert!(!make_frame().rebuilds(&old, Path::new("/checkout/other")));
        assert!(
            !Frame {
                pid: 42,
                ..make_frame()
            }
            .rebuilds(&old, target)
        );
        assert!(
            !Frame {
                parent: None,
                ..make_frame()
            }
            .rebuilds(&old, target)
        );
        assert!(
            !Frame {
                previous: Some("/sessions/older.jsonl".into()),
                ..make_frame()
            }
            .rebuilds(&old, target)
        );
        assert!(
            !Frame {
                reason: Some("reload".into()),
                ..make_frame()
            }
            .rebuilds(&old, target)
        );
    }
}
