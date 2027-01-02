//! Opt-in scheduler adapter with no service installation or configuration discovery.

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
use serde::{Deserialize, Serialize};

use super::{
    DESKTOP_NOT_RUNNING, ObservationLoss, PendingLaunch, Selectors,
    desktop::{Desktop, OBSERVATION_TIMEOUT, bounded_command_for},
    monitor::{HostTerminal, Monitor},
    preflight,
    recovery::{self, GuestIdentity, Scope},
    wrapper::{Recipe, Rendezvous, validate_prompt},
};
use crate::{
    scheduler::{self, Launch, LaunchFailure, Launcher, Liveness, Recovery},
    store::{EventKind, Execution, Status, Store},
};

/// Supplied by trusted host setup for the exact canonical cwd, after verifying
/// the installed PiVM mount plan and instance. This is not opened from a routine
/// or a guest report. Covers must include every host mount (a canonical
/// ancestor is sufficient) for the enforced no-handoffs mode.
#[derive(Clone, Serialize, Deserialize)]
pub struct GuestScope {
    pub workspace: PathBuf,
    pub mount_covers: Vec<PathBuf>,
    /// Host session mount subtree and the corresponding guest prefixes.
    pub session_root: PathBuf,
    pub guest_workspace: PathBuf,
    pub guest_session_root: PathBuf,
    pub guest_mounts: Vec<PathBuf>,
    pub excluded_handoff_mount: PathBuf,
    pub git_common: Option<PathBuf>,
    /// Host attestation for the effective PiVM/Pi configuration, not guest
    /// evidence. True only after checking that configured project loading and
    /// runtime-switch routes stay in this repository workspace. Unknown or
    /// known out-of-scope routes must leave this false.
    pub repository_trust_scope_verified: bool,
    pub limactl: PathBuf,
    pub lima_home: PathBuf,
    pub instance: String,
}

pub struct Config {
    pub home: PathBuf,
    pub database: PathBuf,
    pub desktop_app: PathBuf,
    pub desktop_bundle: PathBuf,
    /// Absolute Unix socket for the existing Core used by this Desktop profile.
    pub core_socket: PathBuf,
    pub pivm: PathBuf,
    /// Explicit owner opt-ins, constructed by the trusted host embedding.
    pub approved_repositories: Vec<RepositoryApproval>,
}

impl Config {
    fn ready_desktop(&self) -> Result<Desktop> {
        Desktop::ready(&self.desktop_app, &self.core_socket, &self.desktop_bundle)
    }
}

/// In-memory owner approval for one local Git common directory. A path reused
/// for a different repository does not inherit approval.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryApproval {
    common: PathBuf,
    identity: (u64, u64),
}

impl RepositoryApproval {
    pub fn from_worktree(owner_approved_worktree: &Path) -> Result<Self> {
        let cwd = owner_approved_worktree.canonicalize()?;
        let common = git_common(&cwd)?;
        let identity = directory_identity(&common)?;
        require_registered_worktree(
            &cwd,
            &git(&cwd, &["worktree", "list", "--porcelain", "-z"])?,
        )?;
        Ok(Self { common, identity })
    }

    fn workspace(&self) -> Result<&Path> {
        ensure!(
            self.common.file_name().is_some_and(|name| name == ".git"),
            "unsupported approved repository layout"
        );
        self.common
            .parent()
            .context("missing approved repository workspace")
    }

    pub(super) fn verify(&self, cwd: &Path) -> Result<()> {
        let workspace = self.workspace()?;
        ensure!(
            cwd.starts_with(workspace)
                && cwd != self.common
                && cwd.canonicalize()?.as_path() == cwd
                && directory_identity(&self.common)? == self.identity
                && git_common(cwd)? == self.common,
            "approved repository identity changed or cwd is not a checkout"
        );
        // Installed PiVM mounts a checkout directly except for the Worktrunk
        // bare layout, where it mounts the parent of the common .git directory.
        ensure!(
            cwd == workspace
                || git(&self.common, &["rev-parse", "--is-bare-repository"])? == b"true\n",
            "approved checkout does not mount the repository workspace"
        );
        let listing = git(cwd, &["worktree", "list", "--porcelain", "-z"])?;
        require_registered_worktree(cwd, &listing)?;
        for entry in listing
            .split(|&byte| byte == 0)
            .filter_map(|line| line.strip_prefix(b"worktree "))
        {
            let target = Path::new(std::str::from_utf8(entry)?);
            ensure!(
                clean_absolute(target)
                    && target.starts_with(workspace)
                    && target.canonicalize()?.as_path() == target
                    && (target == self.common || git_common(target)? == self.common),
                "registered worktree is outside the approved repository workspace"
            );
        }
        Ok(())
    }
}

pub struct InteractiveLauncher {
    queue: SyncSender<Job>,
    stopped: Arc<AtomicBool>,
    home: PathBuf,
    database: PathBuf,
    config: Arc<Config>,
}

struct Job {
    pending: PendingLaunch,
    cwd: PathBuf,
    space: String,
    name: String,
    selectors: Selectors,
}

/// Compose the production adapter and event-driven scheduler on the same DB.
/// The embedding supplies verified scope and control events; no CLI is started.
pub fn run(
    config: Config,
    scope: impl Fn(&Path) -> Result<GuestScope> + Send + 'static,
    events: mpsc::Receiver<scheduler::Event>,
) -> Result<()> {
    let store = Store::open(&config.database)?;
    let _ledger_lock = store.lock_scheduler()?;
    let database = private_database(&config.database)?;
    let launcher = InteractiveLauncher::new(config, scope)?;
    crate::notifications::with_native(&database, || scheduler::run_locked(store, launcher, events))
}

/// Compose both modes with the same private store and durable native notifier.
pub fn run_both(
    config: Config,
    scope: impl Fn(&Path) -> Result<GuestScope> + Send + Sync + 'static,
    events: mpsc::Receiver<scheduler::Event>,
) -> Result<()> {
    let store = Store::open(&config.database)?;
    let _ledger_lock = store.lock_scheduler()?;
    let database = private_database(&config.database)?;
    let launcher = both(config, scope)?;
    crate::notifications::with_native(&database, || scheduler::run_locked(store, launcher, events))
}

pub(crate) fn both(
    config: Config,
    scope: impl Fn(&Path) -> Result<GuestScope> + Send + Sync + 'static,
) -> Result<impl Launcher> {
    let database = private_database(&config.database)?;
    let scope = Arc::new(scope);
    let headless = super::headless::HeadlessLauncher::new(
        super::headless::Config {
            home: config.home.clone(),
            database: database.clone(),
            pivm: config.pivm.clone(),
        },
        {
            let scope = scope.clone();
            move |cwd| scope(cwd)
        },
    )?;
    let interactive = InteractiveLauncher::new(config, move |cwd| scope(cwd))?;
    Ok(super::headless::ModeLauncher {
        interactive,
        headless,
    })
}

impl InteractiveLauncher {
    /// `scope` must validate the current, version-specific PiVM mount plan for
    /// this cwd, or reject it. No discovery of arbitrary guest or source state.
    /// Open against the scheduler's own private DB, on an independent connection.
    pub fn new(
        config: Config,
        scope: impl Fn(&Path) -> Result<GuestScope> + Send + 'static,
    ) -> Result<Self> {
        Self::with_desktop(config, scope, None, None, Config::ready_desktop)
    }

    /// Opt-in only for an operator-verified disposable `prepare.sh` fixture.
    /// The wrapper independently requires the synthetic marker before using approval.
    #[cfg(feature = "desktop-fixtures")]
    pub fn fixture(
        config: Config,
        scope: impl Fn(&Path) -> Result<GuestScope> + Send + 'static,
        installed_move: PathBuf,
    ) -> Result<Self> {
        let installed_move = installed_move.canonicalize()?;
        Self::with_desktop(
            config,
            scope,
            Some(installed_move),
            None,
            Config::ready_desktop,
        )
    }

    /// Isolated warm-Desktop trust qualification using production PiVM options.
    #[cfg(feature = "desktop-fixtures")]
    pub fn native_trust_fixture(
        config: Config,
        scope: impl Fn(&Path) -> Result<GuestScope> + Send + 'static,
    ) -> Result<Self> {
        let home = config.home.canonicalize()?;
        ensure!(
            home == Path::new("/Users/pi-routines-fixture"),
            "native trust fixture requires the dedicated disposable login"
        );
        Self::with_desktop(config, scope, None, Some(home), Config::ready_desktop)
    }

    fn with_desktop(
        config: Config,
        scope: impl Fn(&Path) -> Result<GuestScope> + Send + 'static,
        fixture_move: Option<PathBuf>,
        expected_home: Option<PathBuf>,
        open_desktop: impl Fn(&Config) -> Result<Desktop> + Send + 'static,
    ) -> Result<Self> {
        ensure!(
            config.approved_repositories.is_empty()
                || (fixture_move.is_none() && expected_home.is_none()),
            "repository approvals are not allowed in fixture mode"
        );
        let database = private_database(&config.database)?;
        let mut store = Store::open(&database)?;
        let worker_database = database.clone();
        let pivm = config.pivm.canonicalize()?;
        let (queue, receiver) = mpsc::sync_channel::<Job>(32);
        let stopped = Arc::new(AtomicBool::new(false));
        let stop_worker = stopped.clone();
        let home = config.home.clone();
        let fixture_home = fixture_move
            .as_ref()
            .map(|_| config.home.canonicalize())
            .transpose()?;
        let config = Arc::new(config);
        let worker_config = Arc::clone(&config);
        thread::Builder::new()
            .name("desktop-launch".into())
            .spawn(move || {
                let config = worker_config;
                let database = worker_database;
                // Exactly one coordinator serializes local space selection and create.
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
                        check_startup_budget(row.claimed_at)?;
                        // Observe Desktop presence before scope resolution or Core allocation.
                        // This generation is pinned for the assignment, never adopted mid-launch.
                        let mut desktop = open_desktop(&config)?;
                        let mut guest = scope(&job.cwd)?;
                        guest.validate(&job.cwd, &database)?;
                        let repo_approval =
                            guest.repository_approval(&job.cwd, &config.approved_repositories)?;
                        let (original_repo, launch_home) = match &repo_approval {
                            Some(approval) => {
                                (Some(approval.identity), Some(config.home.canonicalize()?))
                            }
                            None => (guest.repo_identity()?, expected_home.clone()),
                        };
                        let monitor_store = Store::open(&database)?;
                        let channel = store.arm_outcomes(row.id, &guest.workspace)?;
                        armed_mount = Some(guest.workspace.clone());
                        let mut monitor = Monitor::prepare(row.id, channel, original_repo, &guest)?;
                        let mut extensions = vec![guest.guest_loader(&monitor.extension())?];
                        extensions.extend(fixture_move.iter().cloned());
                        let rendezvous = Rendezvous::bind(
                            &job.pending,
                            &guest.mount_covers,
                            Recipe {
                                cwd: job.cwd.clone(),
                                pivm: pivm.clone(),
                                extensions,
                                selectors: job.selectors,
                                repo_approval,
                                fixture: fixture_move.is_some(),
                                fixture_home: fixture_home.clone(),
                                expected_home: launch_home,
                            },
                        )?;
                        let argv = rendezvous.argv(&job.pending)?;
                        ensure!(!stop_worker.load(Ordering::Acquire), "launcher stopped");
                        check_startup_budget(row.claimed_at)?;
                        let scope = Scope {
                            guest: guest.clone(),
                            cwd: job.cwd.clone(),
                            original_repo,
                        };
                        let scope = serde_json::to_string(&scope)?;
                        let allocation = desktop.allocate_tracked(
                            &job.space,
                            &job.name,
                            &job.cwd,
                            &argv,
                            || {
                                ensure!(!stop_worker.load(Ordering::Acquire), "launcher stopped");
                                check_startup_budget(row.claimed_at)?;
                                ensure!(
                                    store.reserve_dispatch(row.id, &scope)?,
                                    "dispatch no longer authorized"
                                );
                                creating = true;
                                Ok(())
                            },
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
                        store.pin_desktop(row.id, &serde_json::to_string(&desktop.pin(&kept))?)?;
                        ensure!(!stop_worker.load(Ordering::Acquire), "launcher stopped");
                        let process =
                            rendezvous.release(&job.pending, &mut store, &desktop, &kept)?;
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
                    if let Err(error) = result {
                        fail(&mut store, id, creating, &error);
                        if let Some(mount) = armed_mount {
                            let _ = store.reopen_outcomes(id, &mount);
                        }
                    }
                }
            })?;
        Ok(Self {
            queue,
            stopped,
            home,
            database,
            config,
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
        validate_prompt(&launch.prompt.prompt).map_err(LaunchFailure::Rejected)?;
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
                selectors: checked.selectors().clone(),
            })
            .map_err(|_| LaunchFailure::NotStarted)
    }

    fn dispatch_is_fenced(&self) -> bool {
        true
    }

    fn repair_finalized(&mut self, store: &mut Store) -> Result<()> {
        recovery::repair_finalized(store)
    }

    fn liveness(&mut self, store: &Store, row: &Execution) -> Liveness {
        match recovery::liveness(store, row) {
            // Before guest attachment (e.g. at native trust), an exact live
            // host wrapper is positive obstruction, never proof of absence.
            Liveness::Unknown if restore_host(store, row).is_ok() => Liveness::Live,
            state => state,
        }
    }

    fn focus(&mut self, store: &Store, row: &Execution) -> Result<()> {
        let reference = row
            .terminal_ref
            .as_deref()
            .context("missing Desktop terminal reference")?;
        let saved = store
            .launch_state(row.id)?
            .desktop
            .context("missing pinned Desktop identity")?;
        Desktop::focus_saved(
            &self.config.desktop_app,
            &self.config.core_socket,
            &self.config.desktop_bundle,
            reference,
            &saved,
        )
        .map_err(|_| anyhow::anyhow!("could not confirm focus of the original Desktop terminal"))
    }

    fn recover(&mut self, store: &mut Store, row: &Execution) -> Result<Recovery> {
        if !store.dispatched(row.id)? {
            return Ok(Recovery::NotLaunched);
        }
        let launch = store.launch_state(row.id)?;
        if launch.desktop.is_some() && !launch.redeemed {
            return Ok(Recovery::NotLaunched);
        }
        let Ok(scope) = Scope::load(store, row.id) else {
            return Ok(Recovery::Unknown);
        };
        if let Ok(identity) = GuestIdentity::load(store, row.id) {
            match identity.liveness(&scope.guest) {
                // Uncommitted on-disk frames cannot prove that the settle
                // preceded the loss of the original terminal or guest.
                Liveness::Absent => return Ok(Recovery::Absent),
                Liveness::Unknown => return Ok(Recovery::Unknown),
                Liveness::Live => (),
            }
        }
        let Ok(host) = restore_host(store, row) else {
            return Ok(Recovery::Unknown);
        };
        let Ok(mut monitor) = Monitor::recover(row.id, store, &scope.guest, scope.original_repo)
        else {
            return Ok(Recovery::Unknown);
        };
        let store = Store::open(&self.database)?;
        let stopped = self.stopped.clone();
        thread::Builder::new()
            .name(format!("desktop-recovered-{}", row.id))
            .spawn(move || monitor.run(store, host, scope.guest, scope.cwd, stopped))?;
        Ok(Recovery::Watching)
    }
}

fn restore_host(store: &Store, row: &Execution) -> Result<HostTerminal> {
    let saved = store
        .launch_state(row.id)?
        .desktop
        .context("missing Desktop identity")?;
    let (desktop, terminal) = Desktop::reattach(serde_json::from_str(&saved)?)?;
    let process = row
        .process_ref
        .as_deref()
        .context("missing original wrapper")?;
    let mut fields = process
        .strip_prefix("wrapper:")
        .context("invalid wrapper ref")?
        .split(':');
    let mut next = || fields.next().context("invalid wrapper ref");
    let wrapper = super::wrapper::WrapperProcess {
        pid: next()?.parse()?,
        started: (next()?.parse()?, next()?.parse()?),
    };
    ensure!(
        wrapper.pid > 1 && fields.next().is_none(),
        "invalid wrapper ref"
    );
    let host = HostTerminal {
        desktop,
        terminal,
        wrapper,
    };
    host.live()?;
    Ok(host)
}

fn check_startup_budget(claimed_at: i64) -> Result<()> {
    if now() >= claimed_at.saturating_add(600) {
        return Err(ObservationLoss::StartupTimeout.into());
    }
    Ok(())
}

fn fail(store: &mut Store, id: i64, creating: bool, error: &anyhow::Error) {
    if let Ok(Some(row)) = store.execution(id) {
        if !row.status.active() {
            return;
        }
        if row.status == Status::Stopping
            && store
                .launch_state(id)
                .is_ok_and(|launch| launch.desktop.is_some() && !launch.redeemed)
        {
            if store
                .finish_stopped(id, now(), "Desktop prompt grant was not released")
                .is_err()
            {
                eprintln!("Interactive assignment {id}: could not persist cancellation");
            }
            return;
        }
    }
    let detail = if matches!(
        error.downcast_ref::<ObservationLoss>(),
        Some(ObservationLoss::StartupTimeout)
    ) {
        "interactive startup timed out before allocation"
    } else if creating {
        "Desktop allocation or grant uncertain"
    } else if matches!(
        error.downcast_ref::<ObservationLoss>(),
        Some(ObservationLoss::DesktopNotRunning)
    ) {
        DESKTOP_NOT_RUNNING
    } else if let Some(ObservationLoss::Evidence(detail)) = error.downcast_ref::<ObservationLoss>()
    {
        detail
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

pub(super) fn private_database(database: &Path) -> Result<PathBuf> {
    let database = database.canonicalize()?;
    let parent = database
        .parent()
        .context("missing private database directory")?;
    let metadata = fs::metadata(parent)?;
    // SAFETY: geteuid has no preconditions.
    ensure!(
        metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 == 0,
        "database directory is not private"
    );
    Ok(database)
}

impl GuestScope {
    pub(super) fn validate(&mut self, cwd: &Path, database: &Path) -> Result<()> {
        self.workspace = self.workspace.canonicalize()?;
        ensure!(
            cwd.starts_with(&self.workspace) && cwd.canonicalize()?.as_path() == cwd,
            "cwd does not match verified workspace"
        );
        ensure!(
            clean_absolute(&self.session_root)
                && self.session_root != self.workspace
                && clean_absolute(&self.guest_workspace)
                && clean_absolute(&self.guest_session_root)
                && !self.guest_session_root.starts_with(&self.guest_workspace),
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
        for mount in &self.mount_covers {
            check_planned_path(mount)?;
            ensure!(
                database
                    .parent()
                    .is_some_and(|parent| !parent.starts_with(mount) && !mount.starts_with(parent)),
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
        ensure!(
            clean_absolute(&self.excluded_handoff_mount)
                && self.guest_mounts.iter().all(|mount| clean_absolute(mount)
                    && !mount.starts_with(&self.excluded_handoff_mount))
                && self
                    .guest_mounts
                    .iter()
                    .any(|mount| self.guest_workspace.starts_with(mount))
                && self
                    .guest_mounts
                    .iter()
                    .any(|mount| self.guest_session_root.starts_with(mount)),
            "missing or unsafe mounted guest scope"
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

    pub(super) fn host_cwd(&self, guest: &Path) -> Result<PathBuf> {
        scoped_path(guest, &self.guest_workspace, &self.workspace)
    }

    pub(super) fn host_session(&self, guest: &Path) -> Result<PathBuf> {
        scoped_path(guest, &self.guest_session_root, &self.session_root)
    }

    pub(super) fn guest_loader(&self, host: &Path) -> Result<PathBuf> {
        scoped_path(host, &self.workspace, &self.guest_workspace)
    }

    fn repository_approval(
        &self,
        cwd: &Path,
        approvals: &[RepositoryApproval],
    ) -> Result<Option<RepositoryApproval>> {
        let Some(approval) = approvals
            .iter()
            .find(|approval| Some(&approval.common) == self.git_common.as_ref())
        else {
            return Ok(None);
        };
        let workspace = approval.workspace()?;
        ensure!(
            self.repository_trust_scope_verified
                && self.workspace == workspace
                && exact_workspace_mount(&self.mount_covers, workspace)
                && exact_workspace_mount(&self.guest_mounts, &self.guest_workspace),
            ObservationLoss::Evidence(
                "repository approval requires verified runtime routes and an exact workspace mount"
            )
        );
        approval.verify(cwd).map_err(|_| {
            ObservationLoss::Evidence(
                "repository approval rejected; verify Git identity and registered worktree paths",
            )
        })?;
        Ok(Some(RepositoryApproval {
            common: approval.common.clone(),
            identity: approval.identity,
        }))
    }

    pub(super) fn repo_identity(&self) -> Result<Option<(u64, u64)>> {
        self.git_common
            .as_deref()
            .map(directory_identity)
            .transpose()
    }

    pub(super) fn verify_target(
        &self,
        cwd: &Path,
        original_repo: Option<(u64, u64)>,
    ) -> Result<()> {
        let common = self.git_common.as_ref().context(ObservationLoss::Evidence(
            "move has no verified repository scope",
        ))?;
        ensure!(
            clean_absolute(cwd)
                && cwd != common
                && cwd.starts_with(&self.workspace)
                && cwd
                    .canonicalize()
                    .context(ObservationLoss::Evidence(
                        "move target cannot be resolved in the verified workspace"
                    ))?
                    .as_path()
                    == cwd
                && git_common(cwd)? == *common
                && original_repo.is_some()
                && self.repo_identity()? == original_repo,
            ObservationLoss::Evidence("move target is outside the original repository mount")
        );
        require_registered_worktree(cwd, &git(cwd, &["worktree", "list", "--porcelain", "-z"])?)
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
            pid=$1 cwd_expected=$2 loader=$3 excluded=$4
            shift 4
            targets=$(findmnt -rn -o TARGET)
            for mount do
                if ! findmnt -rn -M "$mount" >/dev/null; then printf 'mount-violation\n'; exit 0; fi
            done
            if printf '%s\n' "$targets" | awk -v excluded="$excluded" '$0 == excluded || index($0, excluded "/") == 1 { found = 1 } END { exit !found }'; then
                printf 'mount-violation\n'; exit 0
            fi
            test -r /proc/self/stat
            if ! test -d "/proc/$pid"; then printf 'absent\n'; exit 0; fi
            cwd=$(readlink "/proc/$pid/cwd")
            if test "$cwd" != "$cwd_expected"; then printf 'mismatch\n'; exit 0; fi
            start=$(awk '{sub(/^.*\) /, ""); print $20}' "/proc/$pid/stat")
            test -n "$start"
            p=$pid
            for hop in 1 2 3 4 5; do
                if grep -Fzxq -- "$loader" "/proc/$p/cmdline"; then
                    printf '%s:%s\n' "$(cat /proc/sys/kernel/random/boot_id)" "$start"
                    exit 0
                else
                    probe_rc=$?
                    test "$probe_rc" -eq 1 || exit "$probe_rc"
                fi
                p=$(awk '/^PPid:/ { print $2 }' "/proc/$p/status")
                test -n "$p"
                if test "$p" -le 1; then break; fi
            done
            printf 'ancestry-mismatch\n'
        "#;
        let mut args = vec![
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
            self.excluded_handoff_mount
                .to_str()
                .context("unsupported excluded guest path")?,
        ];
        for mount in &self.guest_mounts {
            args.push(mount.to_str().context("unsupported guest mount path")?);
        }
        let (status, bytes) =
            bounded_command_for(Path::new("/usr/bin/env"), &args, OBSERVATION_TIMEOUT)?;
        ensure!(
            status.success(),
            "exact guest process could not be verified"
        );
        guest_identity(&bytes)
    }

    /// Signal a pidfd only after verifying boot and start ticks. A numeric PID
    /// is never passed to kill, including when a process is replaced mid-probe.
    pub(super) fn terminate_guest(&self, pid: u32, identity: &str) -> Result<()> {
        let (boot, start) = identity
            .split_once(':')
            .context("invalid process identity")?;
        let script = r#"
import os, signal, sys
pid, boot, start = sys.argv[1:]
with open('/proc/sys/kernel/random/boot_id') as f:
    if f.read().strip() != boot:
        sys.exit(1)
fd = os.pidfd_open(int(pid))
with open('/proc/' + pid + '/stat') as f:
    fields = f.read().rsplit(') ', 1)[1].split()
if fields[19] != start or fields[0] == 'Z':
    sys.exit(1)
signal.pidfd_send_signal(fd, signal.SIGTERM)
"#;
        let (status, _) = self.guest_lifecycle_command(&[
            "/usr/bin/python3",
            "-c",
            script,
            &pid.to_string(),
            boot,
            start,
        ])?;
        ensure!(status.success(), "guest termination request unconfirmed");
        Ok(())
    }

    fn guest_lifecycle_command(
        &self,
        command: &[&str],
    ) -> Result<(std::process::ExitStatus, Vec<u8>)> {
        let home = format!(
            "LIMA_HOME={}",
            self.lima_home.to_str().context("invalid Lima home")?
        );
        let mut args = vec![
            &*home,
            self.limactl.to_str().context("invalid Lima executable")?,
            "shell",
            "--start=false",
            "--tty=false",
            "--workdir",
            "/",
            &self.instance,
            "--",
        ];
        args.extend_from_slice(command);
        bounded_command_for(Path::new("/usr/bin/env"), &args, OBSERVATION_TIMEOUT)
    }

    /// Confirm only the previously verified guest process is no longer running.
    /// A failed probe (including a stopped/unreachable VM) is not confirmation.
    pub(super) fn guest_stopped(&self, pid: u32, identity: &str) -> Result<bool> {
        let (boot, start) = identity
            .split_once(':')
            .context("invalid process identity")?;
        let script = r#"
            pid=$1 expected_boot=$2 expected_start=$3
            test -r /proc/self/stat
            boot=$(cat /proc/sys/kernel/random/boot_id)
            printf '%s\n' "$boot" | grep -Eq '^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$'
            if test "$boot" != "$expected_boot"; then printf 'stopped\n'; exit 0; fi
            if ! test -d "/proc/$pid"; then printf 'stopped\n'; exit 0; fi
            stat=$(awk '{sub(/^.*\) /, ""); print $1, $20}' "/proc/$pid/stat")
            set -- $stat
            test "$#" -eq 2
            case $2 in ''|*[!0-9]*) exit 1 ;; esac
            if test "$1" = Z || test "$2" != "$expected_start"; then
                printf 'stopped\n'
            else
                printf 'running\n'
            fi
        "#;
        let (status, bytes) = self.guest_lifecycle_command(&[
            "/bin/sh",
            "-ec",
            script,
            "sh",
            &pid.to_string(),
            boot,
            start,
        ])?;
        ensure!(status.success(), "guest cleanup could not be verified");
        match bytes.as_slice() {
            b"stopped\n" => Ok(true),
            b"running\n" => Ok(false),
            _ => anyhow::bail!("invalid guest cleanup response"),
        }
    }
}

fn guest_identity(bytes: &[u8]) -> Result<String> {
    let evidence = ObservationLoss::Evidence("invalid guest process identity response");
    let key = std::str::from_utf8(bytes).context(evidence)?.trim();
    match key {
        "absent" | "mismatch" | "ancestry-mismatch" => return Err(ObservationLoss::Identity.into()),
        "mount-violation" => {
            return Err(ObservationLoss::Evidence(
                "guest mount scope changed; verify required mounts and absence of handoff mount",
            )
            .into());
        }
        _ => {}
    }
    let (boot, ticks) = key.split_once(':').context(evidence)?;
    ensure!(
        boot.len() == 36
            && boot.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
            && ticks.parse::<u64>().is_ok(),
        evidence
    );
    Ok(key.into())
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
    let (status, bytes) =
        bounded_command_for(Path::new("/usr/bin/env"), &command, OBSERVATION_TIMEOUT)?;
    ensure!(status.success(), "cannot verify worktree identity");
    Ok(bytes)
}

fn scoped_path(path: &Path, from: &Path, to: &Path) -> Result<PathBuf> {
    ensure!(
        clean_absolute(path),
        ObservationLoss::Evidence("invalid path in verified guest mount scope")
    );
    let relative = path.strip_prefix(from).context(ObservationLoss::Evidence(
        "path outside verified guest mount scope",
    ))?;
    // Joining an empty path appends a slash that /proc/<pid>/cwd does not report.
    if relative.as_os_str().is_empty() {
        return Ok(to.to_path_buf());
    }
    Ok(to.join(relative))
}

/// A disposable VM's per-instance mount dirs can be absent until first boot.
/// Every existing ancestor must resolve to itself; never accept a symlink.
pub fn check_planned_path(path: &Path) -> Result<()> {
    ensure!(clean_absolute(path), "invalid planned host mount path");
    let mut existing = path;
    loop {
        match fs::symlink_metadata(existing) {
            Ok(metadata) => {
                ensure!(
                    !metadata.file_type().is_symlink()
                        && existing.canonicalize()?.as_path() == existing,
                    "host mount path is not canonical"
                );
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                existing = existing.parent().context("missing mount ancestor")?
            }
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests;

fn exact_workspace_mount(mounts: &[PathBuf], workspace: &Path) -> bool {
    mounts.iter().any(|mount| mount == workspace)
        && !mounts.iter().any(|mount| {
            mount != workspace && (workspace.starts_with(mount) || mount.starts_with(workspace))
        })
}

pub(super) fn directory_identity(path: &Path) -> Result<(u64, u64)> {
    let metadata = fs::metadata(path)?;
    ensure!(metadata.is_dir(), "Git common directory is not a directory");
    Ok((metadata.dev(), metadata.ino()))
}

fn require_registered_worktree(cwd: &Path, listing: &[u8]) -> Result<()> {
    let expected = cwd.to_str().context("unsupported worktree path")?;
    let mut fields = listing.split(|&byte| byte == 0);
    ensure!(
        fields.any(|line| line.strip_prefix(b"worktree ") == Some(expected.as_bytes()))
            && !fields
                .take_while(|line| !line.is_empty())
                .any(|line| line == b"bare" || line.starts_with(b"prunable ")),
        ObservationLoss::Evidence("cwd is not a registered worktree")
    );
    Ok(())
}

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
