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
use serde::Deserialize;
use serde_json::json;

use super::{
    ObservationLoss,
    desktop::{Desktop, Terminal},
    runner::{GuestScope, clean_absolute, now},
    wrapper::WrapperProcess,
};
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
    fn live(&self) -> Result<Terminal> {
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
            runtime: None,
            attached: false,
            outcome_bound: false,
            trust: false,
            move_target: None,
            handoff_deadline: None,
            handoff_paused: None,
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
                let row = retry_db(|| Ok(store.execution(self.id)?))?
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
                if retry_db(|| store.outcome_startup_deadline(self.id))?
                    .is_some_and(|deadline| now() >= deadline)
                {
                    return Err(ObservationLoss::StartupTimeout.into());
                }
                if self.handoff_paused.is_none()
                    && self
                        .handoff_deadline
                        .is_some_and(|deadline| Instant::now() >= deadline)
                {
                    return Err(ObservationLoss::HandoffTimeout.into());
                }
                let frame = self.next_frame()?;
                // A buffered settle cannot prove it preceded terminal loss.
                // Verify liveness *after* observing it, not from an earlier poll.
                let fresh = frame.as_ref().is_some_and(|frame| {
                    requires_fresh_proof(&frame.kind, self.move_target.is_some())
                });
                if fresh || Instant::now() >= next_core {
                    let core = retry_observation(|| host.live())?;
                    self.poll_trust(&mut store, &core)?;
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
        match result {
            Ok(true) => {
                let _ = self.mark("finished");
            }
            Ok(false) => {}
            Err(error) => {
                if let Some(signal) = loss_signal(&error)
                    && self.signal(&mut store, signal).is_ok()
                {
                    let _ = self.mark("finished");
                    return;
                }
                // Internal or exhausted transient error: leave the durable state
                // and arm intact for #11 instead of manufacturing an exit.
                eprintln!(
                    "Interactive assignment {}: monitor stopped; reconcile existing assignment",
                    self.id
                );
            }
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
            if self.handoff_deadline.is_some() {
                self.handoff_paused = Some(Instant::now());
            }
        } else if self.trust
            && status.app.as_deref() == Some("pi")
            && matches!(status.state.as_str(), "working" | "idle" | "done")
        {
            self.end_trust(store)?;
        }
        Ok(())
    }

    fn end_trust(&mut self, store: &mut Store) -> Result<()> {
        if self.trust {
            self.signal(store, Signal::TrustResume)?;
            self.trust = false;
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
            "stale or foreign lifecycle evidence"
        );
        self.next_frame += 1;
        if frame.kind == "attach" {
            return self.attach(store, guest, launch_cwd, frame);
        }
        let runtime = self
            .runtime
            .as_ref()
            .context("event before session identification")?;
        ensure!(
            frame.session == runtime.session
                && frame.file == runtime.file
                && frame.cwd == runtime.cwd
                && frame.pid == runtime.pid,
            "event does not match the current runtime"
        );
        match frame.kind.as_str() {
            "turn-start" => {
                if !self.attached {
                    self.signal(store, Signal::Attached)?;
                    self.attached = true;
                    self.outcome_bound = true;
                    self.handoff_deadline = None;
                }
                self.signal(store, Signal::Start(frame.turn.context("missing turn")?))?;
            }
            "turn-end" => self.signal(
                store,
                Signal::End {
                    turn: frame.turn.context("missing turn")?,
                    clean: frame.clean == Some(true),
                },
            )?,
            "question" => self.signal(store, Signal::Question)?,
            "resume" | "human-input" => {
                if !self.trust
                    && retry_db(|| Ok(store.execution(self.id)?))?
                        .is_some_and(|row| row.status == Status::Waiting)
                {
                    self.signal(store, Signal::Resume)?;
                }
            }
            "move-requested" => {
                ensure!(
                    self.attached && self.move_target.is_none(),
                    "overlapping runtime moves"
                );
                let target = frame.target.context("move did not identify a target")?;
                guest.verify_target(&guest.host_cwd(&target)?, self.original_repo)?;
                ensure!(target != runtime.cwd, "move target did not change cwd");
                self.move_target = Some(target);
                self.handoff_deadline = Some(Instant::now() + HANDOFF_LIMIT);
            }
            "settled" if self.move_target.is_some() => {
                ensure!(
                    frame.moving == Some(true) && frame.clean == Some(true),
                    "move did not settle cleanly"
                );
            }
            "settled" => {
                ensure!(frame.moving != Some(true), "unmatched move settlement");
                let loader = guest.guest_loader(&self.extension())?;
                if retry_observation(|| guest.guest_process(runtime.pid, &runtime.cwd, &loader))?
                    != runtime.process
                {
                    return Err(ObservationLoss::Identity.into());
                }
                self.signal(
                    store,
                    Signal::Settled {
                        clean: frame.clean == Some(true),
                    },
                )?;
            }
            "missed-attachment" => return Err(ObservationLoss::AttachmentTimeout.into()),
            _ => anyhow::bail!("missing or unsupported runtime lifecycle evidence"),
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
            "session file outside known guest scope"
        );
        // Pi may not create the file until its first model reply. Existing
        // ancestors and files must not resolve through a symlink.
        let mut existing = host_file.as_path();
        loop {
            match fs::symlink_metadata(existing) {
                Ok(metadata) => {
                    ensure!(
                        !metadata.file_type().is_symlink(),
                        "session path is a symlink"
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
            "session file scope changed"
        );
        if let Some(old) = &self.runtime {
            ensure!(
                self.attached
                    && self
                        .move_target
                        .as_deref()
                        .is_some_and(|target| frame.rebuilds(old, target)),
                "runtime replacement is not the tracked handoff"
            );
            guest.verify_target(&host_cwd, self.original_repo)?;
        } else {
            ensure!(
                frame.reason.as_deref() == Some("startup")
                    && host_cwd == launch_cwd
                    && frame.previous.is_none(),
                "unexpected initial runtime"
            );
        }
        let loader = guest.guest_loader(&self.extension())?;
        let process = retry_observation(|| guest.guest_process(frame.pid, &frame.cwd, &loader))?;
        if self
            .runtime
            .as_ref()
            .is_some_and(|old| old.process != process)
        {
            return Err(ObservationLoss::Identity.into());
        }
        self.end_trust(store)?;
        let moved = self.runtime.is_some();
        if moved {
            self.signal(store, Signal::Handoff)?;
            self.channel = store.replace_outcomes(self.id, &self.channel)?;
        } else {
            // Store identity is not yet attached to #8 until its ready record
            // exists (the observer's session hook runs first).
            retry_db(|| {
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
        retry_db(|| {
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
        let marker = if moved { "replacement" } else { "attached" };
        self.mark(&format!("{marker}-{}", frame.sequence))?;
        Ok(())
    }

    fn signal(&mut self, store: &mut Store, signal: Signal) -> Result<()> {
        let at = now().max(self.last_at);
        // Initial runtime observation can precede #8's own attachment. A
        // replacement, by contrast, retains the verified session in SQLite.
        let session = self
            .runtime
            .as_ref()
            .filter(|_| self.outcome_bound || matches!(signal, Signal::Attached))
            .map(|runtime| runtime.session.as_str());
        let applied = retry_db(|| {
            store.record_outcome(
                self.id,
                &self.channel,
                Observation {
                    sequence: self.next_signal,
                    at,
                    session,
                    signal,
                },
            )
        })?;
        ensure!(
            matches!(applied, Applied::Recorded | Applied::Disarmed),
            "outcome evidence was not accepted"
        );
        self.next_signal += 1;
        self.last_at = at;
        Ok(())
    }

    fn next_frame(&self) -> Result<Option<Frame>> {
        ensure!(self.next_frame <= 2048, "lifecycle frame quota exhausted");
        let name = std::ffi::CString::new(format!("{}.json", self.next_frame))?;
        // SAFETY: name is a NUL-terminated leaf name and dir is a pinned fd.
        let fd = unsafe {
            libc::openat(
                self.dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(error.into());
        }
        // SAFETY: successful openat returns a new, owned fd.
        let file = unsafe { File::from_raw_fd(fd) };
        ensure!(
            file.metadata()?.is_file(),
            "invalid lifecycle evidence file"
        );
        let mut bytes = Vec::new();
        file.take(4097).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 4096, "lifecycle frame is too large");
        Ok(Some(serde_json::from_slice(&bytes).map_err(|_| {
            anyhow::anyhow!("malformed scoped lifecycle frame")
        })?))
    }

    fn mark(&self, leaf: &str) -> Result<()> {
        let name = std::ffi::CString::new(leaf)?;
        // SAFETY: names are NUL-terminated fixed leaves and dir is a pinned fd.
        let fd = unsafe {
            libc::openat(
                self.dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: successful openat returns a new, owned fd.
        unsafe { File::from_raw_fd(fd) }.sync_all()?;
        Ok(())
    }
}

fn requires_fresh_proof(kind: &str, moving: bool) -> bool {
    kind == "attach" || kind == "settled" && !moving
}

fn loss_signal(error: &anyhow::Error) -> Option<Signal> {
    Some(match error.downcast_ref::<ObservationLoss>()? {
        ObservationLoss::Identity => Signal::Lost,
        ObservationLoss::StartupTimeout => Signal::StartupTimeout,
        ObservationLoss::HandoffTimeout => Signal::HandoffTimeout,
        ObservationLoss::AttachmentTimeout => Signal::AttachmentTimeout,
    })
}

/// Two attempts, with no deadline extension or retry for a proven identity loss.
pub(super) fn retry_observation<T>(mut f: impl FnMut() -> Result<T>) -> Result<T> {
    match f() {
        Err(error) if error.downcast_ref::<ObservationLoss>().is_none() => {
            thread::sleep(Duration::from_millis(100));
            f()
        }
        result => result,
    }
}

fn retry_db<T>(mut f: impl FnMut() -> Result<T>) -> Result<T> {
    for _ in 0..2 {
        match f() {
            Err(error) if error.chain().any(|cause| matches!(cause.downcast_ref::<rusqlite::Error>(), Some(rusqlite::Error::SqliteFailure(code, _)) if matches!(code.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked))) => thread::sleep(Duration::from_millis(50)),
            result => return result,
        }
    }
    f()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_commands_retry_but_do_not_invent_loss_when_exhausted() {
        let mut calls = 0;
        let value = retry_observation(|| {
            calls += 1;
            if calls == 1 {
                anyhow::bail!("synthetic command timeout");
            }
            Ok(12)
        })
        .unwrap();
        assert_eq!((calls, value), (2, 12));
        calls = 0;
        let error = retry_observation::<()>(|| {
            calls += 1;
            Err(ObservationLoss::Identity.into())
        })
        .unwrap_err();
        assert_eq!(calls, 1);
        assert!(matches!(loss_signal(&error), Some(Signal::Lost)));
        calls = 0;
        let error = retry_observation::<()>(|| {
            calls += 1;
            anyhow::bail!("indeterminate terminal query")
        })
        .unwrap_err();
        assert_eq!(calls, 2);
        assert!(loss_signal(&error).is_none());
    }

    #[test]
    fn busy_sqlite_writes_retry_but_internal_sql_errors_do_not() {
        let mut calls = 0;
        retry_db(|| {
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
        let error = retry_db::<()>(|| {
            calls += 1;
            Err(rusqlite::Error::InvalidQuery.into())
        })
        .unwrap_err();
        assert_eq!(calls, 4);
        assert!(loss_signal(&error).is_none());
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
