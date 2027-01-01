//! Opt-in scheduler adapter; no daemon service, control CLI, or default installation.

use std::{
    env, fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};

use super::{
    PendingLaunch,
    desktop::{Desktop, bounded_command},
    monitor::{HostTerminal, Monitor},
    preflight,
    wrapper::{Recipe, Rendezvous},
};
use crate::{
    scheduler::{self, Launch, LaunchFailure, Launcher},
    store::{EventKind, Status, Store},
};

/// Supplied by trusted host setup for the exact canonical cwd, after verifying
/// the installed PiVM mount plan and instance. This is not opened from a routine
/// or a guest report. Covers must include every host mount (a canonical
/// ancestor is sufficient) for the enforced no-handoffs mode.
pub struct GuestScope {
    pub workspace: PathBuf,
    pub mount_covers: Vec<PathBuf>,
    pub session_root: PathBuf,
    pub git_common: Option<PathBuf>,
    pub limactl: PathBuf,
    pub lima_home: PathBuf,
    pub instance: String,
}

pub struct Config {
    pub home: PathBuf,
    pub database: PathBuf,
    pub desktop_app: PathBuf,
    pub desktop_bundle: PathBuf,
    pub core: PathBuf,
    pub pivm: PathBuf,
}

pub struct InteractiveLauncher {
    queue: SyncSender<Job>,
    stopped: Arc<AtomicBool>,
    home: PathBuf,
}

struct Job {
    pending: PendingLaunch,
    cwd: PathBuf,
    space: String,
    name: String,
    disable_resources: bool,
}

/// Compose the production adapter and event-driven scheduler on the same DB.
/// The embedding supplies verified scope and control events; no CLI is started.
pub fn run(
    config: Config,
    scope: impl Fn(&Path) -> Result<GuestScope> + Send + 'static,
    events: mpsc::Receiver<scheduler::Event>,
) -> Result<()> {
    let store = Store::open(&config.database)?;
    let launcher = InteractiveLauncher::new(config, scope)?;
    scheduler::run(store, launcher, events)
}

impl InteractiveLauncher {
    /// `scope` must validate the current, version-specific PiVM mount plan for
    /// this cwd, or reject it. No discovery of arbitrary guest or source state.
    /// Open against the scheduler's own private DB, on an independent connection.
    pub fn new(
        config: Config,
        scope: impl Fn(&Path) -> Result<GuestScope> + Send + 'static,
    ) -> Result<Self> {
        let database = config.database.canonicalize()?;
        let parent = database
            .parent()
            .context("missing private database directory")?;
        let metadata = fs::metadata(parent)?;
        // SAFETY: geteuid has no preconditions.
        ensure!(
            metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 == 0,
            "database directory is not private"
        );
        let mut store = Store::open(&database)?;
        let pivm = config.pivm.canonicalize()?;
        let (queue, receiver) = mpsc::sync_channel::<Job>(32);
        let stopped = Arc::new(AtomicBool::new(false));
        let stop_worker = stopped.clone();
        let home = config.home.clone();
        thread::Builder::new()
            .name("desktop-launch".into())
            .spawn(move || {
                // Exactly one coordinator serializes local space selection and create.
                let mut desktop = None;
                while let Ok(job) = receiver.recv() {
                    let id = job.pending.execution;
                    let mut creating = false;
                    let mut armed_mount = None;
                    let result = (|| {
                        ensure!(!stop_worker.load(Ordering::Acquire), "launcher stopped");
                        let row = store
                            .execution(job.pending.execution)?
                            .context("missing assignment")?;
                        ensure!(
                            row.status == Status::Starting
                                && row.intent_at.is_some()
                                && row.prompt_digest.as_deref()
                                    == Some(job.pending.digest.as_str()),
                            "missing fresh launch intent"
                        );
                        ensure!(
                            now() < row.claimed_at.saturating_add(600),
                            "startup budget expired before allocation"
                        );
                        let mut guest = scope(&job.cwd)?;
                        guest.validate(&job.cwd, &database)?;
                        if desktop.is_none() {
                            desktop = Some(Desktop::ready(
                                &config.desktop_app,
                                &config.core,
                                &config.desktop_bundle,
                            )?);
                        }
                        let channel = store.arm_outcomes(row.id, &guest.workspace)?;
                        armed_mount = Some(guest.workspace.clone());
                        let mut monitor =
                            Monitor::prepare(row.id, channel, guest.repo_identity()?)?;
                        let rendezvous = Rendezvous::bind(
                            &job.pending,
                            &guest.mount_covers,
                            Recipe {
                                cwd: job.cwd.clone(),
                                pivm: pivm.clone(),
                                extensions: vec![monitor.extension()],
                                disable_resources: job.disable_resources,
                                fixture: false,
                            },
                        )?;
                        let argv = rendezvous.argv(&job.pending)?;
                        let desktop = desktop.as_mut().expect("desktop was initialized");
                        ensure!(!stop_worker.load(Ordering::Acquire), "launcher stopped");
                        ensure!(
                            now() < row.claimed_at.saturating_add(600),
                            "startup budget expired before allocation"
                        );
                        let allocation = desktop.allocate_tracked(
                            &job.space,
                            &job.name,
                            &job.cwd,
                            &argv,
                            || creating = true,
                        )?;
                        let terminal = desktop.terminal(&allocation.terminal)?;
                        ensure!(
                            terminal.matches_wrapper(&job.cwd, &argv),
                            "Core launch does not match allocation"
                        );
                        let kept = desktop.disable_recovery(&allocation.terminal)?;
                        ensure!(
                            kept.pid == terminal.pid && kept.created_ms == terminal.created_ms,
                            "terminal changed while disabling recovery"
                        );
                        store.record_next(
                            row.id,
                            now(),
                            EventKind::Terminal(&terminal.address),
                            "exact Desktop terminal",
                        )?;
                        ensure!(!stop_worker.load(Ordering::Acquire), "launcher stopped");
                        let process =
                            rendezvous.release(&job.pending, &mut store, desktop, &kept)?;
                        store.record_next(
                            row.id,
                            now(),
                            EventKind::Process(&format!(
                                "wrapper:{}:{}:{}",
                                process.pid, process.started.0, process.started.1
                            )),
                            "original host PiVM launcher",
                        )?;
                        let monitor_store = Store::open(&database)?;
                        let desktop = desktop.clone();
                        let stopped = stop_worker.clone();
                        thread::Builder::new()
                            .name(format!("desktop-monitor-{}", row.id))
                            .spawn(move || {
                                monitor.run(
                                    monitor_store,
                                    HostTerminal {
                                        desktop,
                                        terminal: kept,
                                        wrapper: process,
                                    },
                                    guest,
                                    job.cwd,
                                    stopped,
                                );
                            })?;
                        Ok::<_, anyhow::Error>(())
                    })();
                    if result.is_err() {
                        fail(&mut store, id, creating);
                        if let Some(mount) = armed_mount {
                            let _ = store.reopen_outcomes(id, &mount);
                        }
                        // A later independent assignment may observe a new Core.
                        // Never repeat this assignment's allocation on a new Core.
                        desktop = None;
                    }
                }
            })?;
        Ok(Self {
            queue,
            stopped,
            home,
        })
    }
}

impl Drop for InteractiveLauncher {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
    }
}

impl Launcher for InteractiveLauncher {
    fn launch(&mut self, launch: Launch<'_>) -> std::result::Result<(), LaunchFailure> {
        let checked = preflight(
            launch.definition,
            Some(&self.home),
            env::var_os("PI_ENABLE").as_deref(),
        )
        .map_err(|_| LaunchFailure::NotStarted)?;
        let pending = PendingLaunch::new(&launch).map_err(|_| LaunchFailure::NotStarted)?;
        self.queue
            .try_send(Job {
                pending,
                cwd: checked.cwd().into(),
                space: checked.space().into(),
                name: format!("{} #{}", launch.id, launch.execution),
                disable_resources: checked.disable_optional_resources(),
            })
            .map_err(|_| LaunchFailure::NotStarted)
    }
}

fn fail(store: &mut Store, id: i64, creating: bool) {
    let detail = if creating {
        "Desktop allocation or grant uncertain"
    } else {
        "interactive preflight or readiness rejected launch"
    };
    if store
        .record_next(
            id,
            now(),
            EventKind::Transition {
                to: Status::Failed,
                unresolved: creating,
            },
            detail,
        )
        .is_err()
    {
        // Keep the durable claim excluded on write failure; never replay.
        eprintln!("Interactive assignment {id}: could not persist launch failure");
    }
}

pub(super) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs() as i64
}

pub(super) fn clean_absolute(path: &Path) -> bool {
    path.is_absolute()
        && !path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
}

impl GuestScope {
    fn validate(&mut self, cwd: &Path, database: &Path) -> Result<()> {
        self.workspace = self.workspace.canonicalize()?;
        ensure!(
            cwd.starts_with(&self.workspace) && cwd.canonicalize()?.as_path() == cwd,
            "cwd does not match verified workspace"
        );
        ensure!(
            clean_absolute(&self.session_root) && self.session_root != self.workspace,
            "invalid guest session scope"
        );
        ensure!(
            self.instance.len() <= 63
                && !self.instance.is_empty()
                && !self.instance.starts_with('-')
                && self
                    .instance
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "invalid verified Lima instance"
        );
        self.limactl = self.limactl.canonicalize()?;
        self.lima_home = self.lima_home.canonicalize()?;
        for mount in &mut self.mount_covers {
            *mount = mount.canonicalize()?;
            ensure!(
                database.parent().is_some_and(
                    |parent| !parent.starts_with(&*mount) && !mount.starts_with(parent)
                ),
                "host state directory overlaps a guest mount"
            );
        }
        ensure!(
            self.mount_covers
                .iter()
                .any(|mount| self.workspace.starts_with(mount))
                && self
                    .mount_covers
                    .iter()
                    .any(|mount| self.session_root.starts_with(mount)),
            "missing workspace or session mount coverage"
        );
        if let Some(common) = &mut self.git_common {
            *common = common.canonicalize()?;
            ensure!(
                git_common(cwd)? == *common,
                "cwd does not belong to the verified repository"
            );
        }
        Ok(())
    }

    pub(super) fn repo_identity(&self) -> Result<Option<(u64, u64)>> {
        self.git_common
            .as_ref()
            .map(|common| {
                let metadata = fs::metadata(common)?;
                Ok((metadata.dev(), metadata.ino()))
            })
            .transpose()
    }

    pub(super) fn verify_target(
        &self,
        cwd: &Path,
        original_repo: Option<(u64, u64)>,
    ) -> Result<()> {
        let common = self
            .git_common
            .as_ref()
            .context("assignment has no approved worktree scope")?;
        ensure!(
            clean_absolute(cwd)
                && cwd.starts_with(&self.workspace)
                && cwd.canonicalize()?.as_path() == cwd
                && git_common(cwd)? == *common
                && original_repo.is_some()
                && self.repo_identity()? == original_repo,
            "move target is not in the original repository mount"
        );
        let bytes = git(cwd, &["worktree", "list", "--porcelain", "-z"])?;
        let expected = cwd.to_str().context("unsupported worktree path")?;
        ensure!(
            bytes
                .split(|&byte| byte == 0)
                .any(|line| line.strip_prefix(b"worktree ") == Some(expected.as_bytes())),
            "target is not a registered worktree"
        );
        Ok(())
    }

    /// Independently observe an exact guest process, with no startup or prompt.
    /// Match the assignment's explicit observer argument in its own ancestry;
    /// never read or return argv, only the boot ID and process start ticks.
    pub(super) fn guest_process(&self, pid: u32, cwd: &Path, loader: &Path) -> Result<String> {
        ensure!(pid > 1, "invalid observed guest pid");
        let lima_home = format!(
            "LIMA_HOME={}",
            self.lima_home.to_str().context("unsupported Lima home")?
        );
        let pid = pid.to_string();
        let script = r#"
            test "$(readlink "/proc/$1/cwd")" = "$2"
            start=$(awk '{sub(/^.*\) /, ""); print $20}' "/proc/$1/stat")
            test -n "$start"
            p=$1
            for hop in 1 2 3 4 5; do
                if grep -Fzxq -- "$3" "/proc/$p/cmdline"; then
                    printf '%s:%s\n' "$(cat /proc/sys/kernel/random/boot_id)" "$start"
                    exit 0
                fi
                p=$(awk '/^PPid:/ { print $2 }' "/proc/$p/status")
                test "$p" -gt 1
            done
            exit 1
        "#;
        let (status, bytes) = bounded_command(
            Path::new("/usr/bin/env"),
            &[
                &lima_home,
                self.limactl
                    .to_str()
                    .context("unsupported Lima executable")?,
                "shell",
                "--start=false",
                "--tty=false",
                "--workdir",
                "/",
                &self.instance,
                "--",
                "/bin/sh",
                "-ec",
                script,
                "sh",
                &pid,
                cwd.to_str().context("unsupported guest cwd")?,
                loader.to_str().context("unsupported observer path")?,
            ],
        )?;
        ensure!(
            status.success(),
            "exact guest process could not be verified"
        );
        let key = std::str::from_utf8(&bytes)?.trim();
        ensure!(
            key.len() <= 80
                && key
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() || matches!(b, b'-' | b':'))
                && key.contains(':'),
            "invalid guest process identity"
        );
        Ok(key.into())
    }
}

fn git(cwd: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let mut command = vec![
        "-i",
        "PATH=/usr/bin:/bin",
        "GIT_CONFIG_GLOBAL=/dev/null",
        "GIT_CONFIG_NOSYSTEM=1",
        "/usr/bin/git",
        "-C",
        cwd.to_str().context("unsupported git cwd")?,
    ];
    command.extend(args);
    let (status, bytes) = bounded_command(Path::new("/usr/bin/env"), &command)?;
    ensure!(status.success(), "cannot verify worktree identity");
    Ok(bytes)
}

#[cfg(test)]
mod tests;

fn git_common(cwd: &Path) -> Result<PathBuf> {
    let bytes = git(
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let path = Path::new(
        std::str::from_utf8(&bytes)?
            .strip_suffix('\n')
            .context("invalid Git path reply")?,
    );
    ensure!(clean_absolute(path), "invalid Git common directory");
    Ok(path.canonicalize()?)
}
