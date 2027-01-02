//! Opt-in PiVM RPC launcher. No Desktop, Core, session restoration or replay.

mod process;

use std::{
    env,
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

use self::process::{Input, POLL, Process};
use super::{
    Selectors, checked_inputs,
    recovery::{self, GuestIdentity, Scope as LaunchScope},
    runner::{GuestScope, now, private_database},
    wrapper::validate_prompt,
};
use crate::{
    scheduler::{Launch, LaunchFailure, Launcher, Liveness, Recovery, prompt_digest},
    store::{
        EventKind, Execution, Status, Store,
        outcomes::{Applied, Channel, Observation, Signal},
    },
};

pub struct Config {
    pub home: PathBuf,
    pub database: PathBuf,
    pub pivm: PathBuf,
}

type Scope = dyn Fn(&Path) -> Result<GuestScope> + Send + Sync;

pub struct HeadlessLauncher {
    config: Arc<Config>,
    scope: Arc<Scope>,
    stopped: Arc<AtomicBool>,
}

/// Opt-in mode dispatch for an embedding that supports both adapters. There
/// is no fallback if the selected adapter rejects or cannot launch a routine.
pub struct ModeLauncher<I, H> {
    pub interactive: I,
    pub headless: H,
}

impl<I: Launcher, H: Launcher> Launcher for ModeLauncher<I, H> {
    fn launch(&mut self, launch: Launch<'_>) -> std::result::Result<(), LaunchFailure> {
        if launch.definition.interactive {
            self.interactive.launch(launch)
        } else {
            self.headless.launch(launch)
        }
    }

    fn dispatch_is_fenced(&self) -> bool {
        self.interactive.dispatch_is_fenced() && self.headless.dispatch_is_fenced()
    }

    fn focus(&mut self, store: &Store, row: &Execution) -> Result<()> {
        self.interactive.focus(store, row)
    }

    fn recover(&mut self, store: &mut Store, row: &Execution) -> Result<Recovery> {
        match crate::definition::parse(row.definition.body.as_bytes()) {
            Ok(definition) if definition.interactive => self.interactive.recover(store, row),
            Ok(_) => self.headless.recover(store, row),
            Err(_) => Ok(Recovery::Unknown),
        }
    }

    fn repair_finalized(&mut self, store: &mut Store) -> Result<()> {
        self.interactive.repair_finalized(store)?;
        self.headless.repair_finalized(store)
    }

    fn liveness(&mut self, store: &Store, row: &Execution) -> Liveness {
        match crate::definition::parse(row.definition.body.as_bytes()) {
            Ok(definition) if definition.interactive => self.interactive.liveness(store, row),
            Ok(_) => self.headless.liveness(store, row),
            Err(_) => Liveness::Unknown,
        }
    }
}

impl HeadlessLauncher {
    /// `scope` must attest the installed mount plan for this exact canonical
    /// cwd. In particular, it must cover the session mount and no-handoffs mode.
    /// Open against the existing private scheduler database.
    pub fn new(
        mut config: Config,
        scope: impl Fn(&Path) -> Result<GuestScope> + Send + Sync + 'static,
    ) -> Result<Self> {
        config.database = private_database(&config.database)?;
        config.pivm = config.pivm.canonicalize()?;
        ensure!(
            config.pivm.is_file() && config.pivm.file_name().is_some_and(|name| name == "pivm"),
            "expected a pinned PiVM executable"
        );
        Store::open(&config.database)?;
        Ok(Self {
            config: Arc::new(config),
            scope: Arc::new(scope),
            stopped: Arc::new(AtomicBool::new(false)),
        })
    }
}

impl Drop for HeadlessLauncher {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
    }
}

impl Launcher for HeadlessLauncher {
    fn launch(&mut self, launch: Launch<'_>) -> std::result::Result<(), LaunchFailure> {
        if launch.definition.interactive {
            return Err(LaunchFailure::Rejected(
                "headless adapter requires interactive = false",
            ));
        }
        validate_prompt(&launch.prompt.prompt).map_err(LaunchFailure::Rejected)?;
        // Unlike Desktop allocation, this adapter controls the child's environment.
        let (cwd, selectors) = checked_inputs(launch.definition, Some(&self.config.home), None)
            .map_err(|_| LaunchFailure::NotStarted)?;
        let config = self.config.clone();
        let store = Store::open(&config.database).map_err(|_| LaunchFailure::NotStarted)?;
        let stopped = self.stopped.clone();
        let scope = self.scope.clone();
        let job = Job {
            id: launch.execution,
            cwd,
            selectors,
            digest: prompt_digest(launch.prompt),
            prompt: launch.prompt.prompt.clone(),
        };
        thread::Builder::new()
            .name(format!("headless-{}", job.id))
            .spawn(move || job.run(&config, &*scope, store, &stopped))
            .map_err(|_| LaunchFailure::NotStarted)?;
        Ok(())
    }

    fn dispatch_is_fenced(&self) -> bool {
        true
    }

    fn repair_finalized(&mut self, store: &mut Store) -> Result<()> {
        recovery::repair_finalized(store)
    }

    fn liveness(&mut self, store: &Store, row: &Execution) -> Liveness {
        let original = recovery::liveness(store, row);
        if original != Liveness::Unknown || GuestIdentity::load(store, row.id).is_ok() {
            return original;
        }
        let probe = || -> Result<Liveness> {
            let scope = LaunchScope::load(store, row.id)?;
            identify_ready_guest(store, row.id, &scope)?;
            Ok(Liveness::Live)
        };
        probe().unwrap_or(Liveness::Unknown)
    }

    fn recover(&mut self, store: &mut Store, row: &Execution) -> Result<Recovery> {
        if !store.dispatched(row.id)? {
            return Ok(Recovery::NotLaunched);
        }
        let Ok(scope) = LaunchScope::load(store, row.id) else {
            return Ok(Recovery::Unknown);
        };
        let id = row.id;
        let identity = GuestIdentity::load(store, id).or_else(|_| {
            // No RPC input was sent without a durable pin. An exact ready PID
            // plus matching live loader ancestry can still identify the guest.
            let identity = identify_ready_guest(store, id, &scope)?;
            store.pin_guest(id, &serde_json::to_string(&identity)?)?;
            Ok::<_, anyhow::Error>(identity)
        });
        let Ok(identity) = identity else {
            return Ok(Recovery::Unknown);
        };
        match identity.liveness(&scope.guest) {
            Liveness::Absent => {
                let _ = store
                    .reopen_outcomes(id, &scope.guest.workspace)
                    .and_then(|channel| channel.disarm());
                Ok(Recovery::Absent)
            }
            Liveness::Unknown => Ok(Recovery::Unknown),
            Liveness::Live => {
                let mut store = Store::open(&self.config.database)?;
                let stopped = self.stopped.clone();
                thread::Builder::new()
                    .name(format!("headless-recovered-{id}"))
                    .spawn(move || {
                        if watch_recovered(&mut store, id, &scope.guest, &identity, &stopped)
                            .is_err()
                        {
                            let _ = store.record_monitor_fault(
                                id,
                                now(),
                                "recovered headless observation failed",
                            );
                        }
                        if store
                            .execution(id)
                            .ok()
                            .flatten()
                            .is_some_and(|row| !row.status.active())
                        {
                            let _ = store.reopen_outcomes(id, &scope.guest.workspace);
                        }
                    })?;
                Ok(Recovery::Watching)
            }
        }
    }
}

fn identify_ready_guest(store: &Store, id: i64, scope: &LaunchScope) -> Result<GuestIdentity> {
    let channel = store.inspect_outcomes(id, &scope.guest.workspace)?;
    let ready = channel
        .headless_identity()?
        .context("missing startup identity")?;
    let loader = scope.guest.guest_loader(&channel.headless_extension()?)?;
    let cwd = scope.guest.guest_loader(&scope.cwd)?;
    GuestIdentity::bind(&scope.guest, ready.pid, &cwd, &loader)
}

fn watch_recovered(
    store: &mut Store,
    id: i64,
    scope: &GuestScope,
    identity: &GuestIdentity,
    stopped: &AtomicBool,
) -> Result<()> {
    // The old pipe and exit status cannot be recovered. Monitor the original
    // guest, but never manufacture clean exit from a sealed outcome or absence.
    let mut missed_probes = 0;
    while !stopped.load(Ordering::Acquire) {
        let row = store
            .execution(id)?
            .context("missing recovered assignment")?;
        if !row.status.active() {
            break;
        }
        let at = now();
        let timeout = if store
            .outcome_startup_deadline(id)?
            .is_some_and(|deadline| at >= deadline)
        {
            Some(Fault::Startup)
        } else if store
            .outcome_runtime_deadline(id)?
            .is_some_and(|deadline| at >= deadline)
        {
            Some(Fault::Runtime)
        } else {
            None
        };
        if row.status == Status::Stopping || timeout.is_some() {
            let confirmed = identity.stop_headless(scope);
            let detail = timeout.map_or(
                if confirmed {
                    "headless cancellation: original guest verified stopped"
                } else {
                    "headless cancellation: guest stop unconfirmed"
                },
                Fault::detail,
            );
            if confirmed {
                store.finish_stopped(id, now(), detail)?;
            } else {
                store.record_monitor_fault(id, now(), detail)?;
            }
            break;
        }
        match identity.liveness(scope) {
            Liveness::Live => missed_probes = 0,
            Liveness::Absent => {
                store.finish_stopped(
                    id,
                    now(),
                    "headless interrupted: original guest verified absent",
                )?;
                break;
            }
            Liveness::Unknown => {
                missed_probes += 1;
                if missed_probes < 3 {
                    thread::sleep(Duration::from_secs(1));
                    continue;
                }
                store.record_monitor_fault(
                    id,
                    now(),
                    "headless interrupted: original guest liveness unconfirmed",
                )?;
                break;
            }
        }
        thread::sleep(Duration::from_secs(1));
    }
    Ok(())
}

struct Job {
    id: i64,
    cwd: PathBuf,
    selectors: Selectors,
    digest: String,
    prompt: String,
}

impl Job {
    fn run(self, config: &Config, scope: &Scope, mut store: Store, stopped: &AtomicBool) {
        let Ok(Some(row)) = store.execution(self.id) else {
            reject_unarmed(&mut store, self.id, Fault::Storage);
            return;
        };
        let Some(intent) = row.intent_at else { return };
        if row.status != Status::Starting || row.prompt_digest.as_deref() != Some(&self.digest) {
            return;
        }
        let mut channel = None;
        let mut attempted = false;
        let result = (|| {
            check_startup(row.claimed_at.saturating_add(600), now(), stopped)?;
            let mut guest = scope(&self.cwd).map_err(|_| Fault::Preflight)?;
            guest
                .validate(&self.cwd, &config.database)
                .map_err(|_| Fault::Preflight)?;
            let armed = store
                .arm_outcomes(self.id, &guest.workspace)
                .map_err(|_| Fault::Storage)?;
            let loader = armed.headless_extension();
            let armed = channel.insert(armed);
            let loader = guest
                .guest_loader(&loader.map_err(|_| Fault::Preflight)?)
                .map_err(|_| Fault::Preflight)?;
            let guest_cwd = guest
                .guest_loader(&self.cwd)
                .map_err(|_| Fault::Preflight)?;
            let deadline = store
                .outcome_startup_deadline(self.id)
                .map_err(|_| Fault::Storage)?
                .ok_or(Fault::Storage)?;
            check_startup(deadline, now(), stopped)?;
            let launch_scope = LaunchScope {
                guest,
                cwd: self.cwd.clone(),
                original_repo: None,
            };
            let serialized = serde_json::to_string(&launch_scope).map_err(|_| Fault::Storage)?;
            if !store
                .reserve_dispatch(self.id, &serialized)
                .map_err(|_| Fault::Storage)?
            {
                return Ok(());
            }
            let mut command = command(config, &self.cwd, &loader, &self.selectors);
            let mut process =
                Process::spawn(&mut command, &mut attempted).map_err(|_| Fault::Transport)?;
            let mut collector = Collector::new(self.id, armed, deadline, intent);
            let mut run = GuestRun {
                scope: &launch_scope.guest,
                cwd: &guest_cwd,
                loader: &loader,
                identity: None,
                host_file: None,
                session_recorded: false,
            };
            let outcome = drive(
                &mut collector,
                &mut store,
                &mut process,
                self.prompt,
                &mut run,
                stopped,
            );
            if outcome.is_err() {
                process.cleanup();
            }
            // Corroborate exit independently. Never infer absence from the host
            // process, a transport error, or an unreachable Lima instance.
            let cancelled = outcome == Err(Fault::Cancelled)
                || store
                    .execution(self.id)
                    .ok()
                    .flatten()
                    .is_some_and(|row| row.status == Status::Stopping);
            let cleaned = if cancelled || matches!(outcome, Err(Fault::Startup | Fault::Runtime)) {
                run.identity
                    .as_ref()
                    .is_some_and(|identity| identity.stop_headless(run.scope))
            } else {
                run.identity
                    .as_ref()
                    .is_some_and(|identity| identity.confirm_absent(run.scope))
            };
            if cancelled && cleaned {
                store
                    .finish_stopped(
                        self.id,
                        now(),
                        "headless cancellation: original guest verified stopped",
                    )
                    .map_err(|_| Fault::Storage)?;
                return Ok(());
            }
            run.save_session(&collector, &mut store);
            let outcome = outcome.and_then(|status| {
                collector.check_deadline(now())?;
                if !cleaned {
                    return Err(Fault::Cleanup);
                }
                collector.record(
                    &mut store,
                    now(),
                    Signal::Exited {
                        clean: status.success(),
                    },
                )?;
                Ok(())
            });
            if let Err(fault) = outcome {
                finish_failure(
                    &mut store,
                    self.id,
                    collector.timestamp(now()),
                    fault,
                    !cleaned,
                );
            }
            Ok::<_, Fault>(())
        })();
        if let Err(fault) = result {
            if channel.is_some() {
                finish_failure(&mut store, self.id, now(), fault, attempted);
            } else {
                reject_unarmed(&mut store, self.id, fault);
            }
        }
        if let Some(channel) = channel {
            let _ = channel.disarm();
        }
    }
}

fn command(config: &Config, cwd: &Path, loader: &Path, selectors: &Selectors) -> Command {
    let mut command = Command::new(&config.pivm);
    command
        .current_dir(cwd)
        .args(["--no-handoffs", "--mode", "rpc", "--no-approve", "-e"])
        .arg(loader)
        .env_remove("PI_ENABLE");
    for (name, _) in env::vars_os() {
        let key = name.as_encoded_bytes();
        if key.starts_with(b"HERDR_") || key.starts_with(b"PIVM_HERDR_") {
            command.env_remove(name);
        }
    }
    if let Some(slot) = &selectors.slot {
        command.args(["--slot", slot]);
    }
    if let Some(enable) = selectors.enable_value() {
        command.args(["--enable", &enable]);
    }
    command
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    Preflight,
    Startup,
    Runtime,
    Stopped,
    Cancelled,
    Transport,
    Protocol,
    Scope,
    Outcome,
    Trust,
    Tty,
    Attention,
    Abort,
    Exit,
    Cleanup,
    Storage,
}

impl Fault {
    fn detail(self) -> &'static str {
        match self {
            Self::Preflight => "headless launch preflight rejected",
            Self::Startup => "headless startup timed out",
            Self::Runtime => "headless runtime timed out",
            Self::Stopped => "headless monitor shut down",
            Self::Cancelled => "headless cancellation: guest stop unconfirmed",
            Self::Transport => "headless RPC transport failed",
            Self::Protocol => "invalid headless RPC evidence",
            Self::Scope => "headless guest or session correlation failed",
            Self::Outcome => "headless completion evidence rejected",
            Self::Trust => "headless project trust prompt",
            Self::Tty => "headless launcher required a TTY",
            Self::Attention => "headless session requested input",
            Self::Abort => "headless agent aborted or errored",
            Self::Exit => "headless launcher exited without clean completion",
            Self::Cleanup => "headless guest cleanup unconfirmed",
            Self::Storage => "headless lifecycle evidence could not be persisted",
        }
    }
}

fn finish_failure(store: &mut Store, id: i64, at: i64, fault: Fault, uncertain: bool) {
    let result = (|| {
        let row = store.execution(id)?.context("missing assignment")?;
        if matches!(
            row.status,
            Status::Starting | Status::Working | Status::Waiting | Status::Stopping
        ) {
            if uncertain || row.status == Status::Stopping {
                store.record_monitor_fault(id, at, fault.detail())?;
            } else {
                store.record_next(
                    id,
                    at,
                    EventKind::Transition {
                        to: Status::Failed,
                        unresolved: false,
                    },
                    fault.detail(),
                )?;
            }
        }
        if !uncertain && store.execution(id)?.is_some_and(|row| row.unresolved) {
            store.record_next(
                id,
                at,
                EventKind::Resolution {
                    actor: "headless-monitor",
                },
                "original guest process verified stopped",
            )?;
        }
        Ok::<_, anyhow::Error>(())
    })();
    if result.is_err() {
        // If persistence fails, the durable active/unresolved claim still excludes launch.
        eprintln!("Headless assignment {id}: could not persist final classification");
    }
}

fn reject_unarmed(store: &mut Store, id: i64, fault: Fault) {
    if store.reject_unarmed(id, now(), fault.detail()).is_err() {
        eprintln!("Headless assignment {id}: could not persist pre-arm rejection");
    }
}

fn check_startup(deadline: i64, at: i64, stopped: &AtomicBool) -> Result<(), Fault> {
    if stopped.load(Ordering::Acquire) {
        Err(Fault::Stopped)
    } else if at >= deadline {
        Err(Fault::Startup)
    } else {
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StateResponse {
    session_id: String,
    session_file: PathBuf,
    is_streaming: bool,
    is_compacting: bool,
    message_count: u64,
    pending_message_count: u64,
}

struct Collector<'a> {
    id: i64,
    channel: &'a Channel,
    session: Option<String>,
    sequence: i64,
    last_at: i64,
    startup: i64,
    runtime: Option<i64>,
    turn: u32,
    phase: Phase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    State,
    Prompt,
    Working,
    Exit,
}

impl<'a> Collector<'a> {
    fn new(id: i64, channel: &'a Channel, startup: i64, intent: i64) -> Self {
        Self {
            id,
            channel,
            session: None,
            sequence: 1,
            last_at: intent,
            startup,
            runtime: None,
            turn: 0,
            phase: Phase::State,
        }
    }

    fn timestamp(&self, at: i64) -> i64 {
        at.max(self.last_at)
    }

    fn check(&self, at: i64, stopped: &AtomicBool) -> Result<(), Fault> {
        if stopped.load(Ordering::Acquire) {
            return Err(Fault::Stopped);
        }
        self.check_deadline(at)
    }

    fn check_deadline(&self, at: i64) -> Result<(), Fault> {
        let at = self.timestamp(at);
        match self.runtime {
            Some(deadline) if at >= deadline => Err(Fault::Runtime),
            None if at >= self.startup => Err(Fault::Startup),
            _ => Ok(()),
        }
    }

    fn record(&mut self, store: &mut Store, at: i64, signal: Signal) -> Result<(), Fault> {
        let at = self.timestamp(at);
        let applied = store
            .record_outcome(
                self.id,
                self.channel,
                Observation {
                    at,
                    signal,
                    session: self.session.as_deref(),
                    sequence: self.sequence,
                },
            )
            .map_err(|_| Fault::Outcome)?;
        if !matches!(applied, Applied::Recorded | Applied::Duplicate) {
            return Err(Fault::Outcome);
        }
        self.sequence += 1;
        self.last_at = at;
        let row = store
            .execution(self.id)
            .map_err(|_| Fault::Storage)?
            .ok_or(Fault::Storage)?;
        if row.status == Status::Failed {
            return Err(Fault::Outcome);
        }
        Ok(())
    }

    fn frame(&mut self, store: &mut Store, at: i64, frame: &Value) -> Result<(), Fault> {
        let kind = frame["type"].as_str().ok_or(Fault::Protocol)?;
        let signal = match kind {
            "extension_ui_request" => match frame["method"].as_str() {
                Some("select" | "confirm" | "input" | "editor") => return Err(Fault::Attention),
                Some("notify") if frame["notifyType"] == "error" => return Err(Fault::Abort),
                Some("notify" | "setStatus" | "setWidget" | "setTitle" | "set_editor_text") => {
                    return Ok(());
                }
                _ => return Err(Fault::Protocol),
            },
            "response" => {
                if self.phase != Phase::Prompt
                    || frame["id"] != "prompt"
                    || frame["command"] != "prompt"
                    || frame["success"] != true
                    || frame["data"]["disposition"] != "started"
                {
                    return Err(Fault::Protocol);
                }
                self.phase = Phase::Working;
                return Ok(());
            }
            "extension_error" => return Err(Fault::Abort),
            "turn_start" if self.phase == Phase::Working => {
                self.turn = self.turn.checked_add(1).ok_or(Fault::Protocol)?;
                Signal::Start(self.turn)
            }
            "turn_end" if self.phase == Phase::Working => {
                let message = &frame["message"];
                if message["role"] != "assistant" {
                    return Err(Fault::Protocol);
                }
                let clean = match message["stopReason"].as_str() {
                    Some("stop" | "toolUse") => true,
                    // Pi may retry within the original request. The shared
                    // receiver only lets a clean retry recover a pre-report error.
                    Some("error" | "length") => false,
                    Some("aborted") => return Err(Fault::Abort),
                    _ => return Err(Fault::Protocol),
                };
                Signal::End {
                    turn: self.turn,
                    clean,
                }
            }
            "tool_execution_end"
                if frame["toolName"] == "routine_result" && frame["parentToolCallId"].is_null() =>
            {
                if self.phase != Phase::Working || frame["isError"] != false {
                    return Err(Fault::Outcome);
                }
                Signal::ResultReady(self.turn)
            }
            "tool_execution_end"
                if frame["toolName"] == "move_to_worktree" && frame["isError"] == false =>
            {
                return Err(Fault::Scope);
            }
            "agent_settled" if self.phase == Phase::Working => Signal::Settled {
                clean: !frame["aborted"].as_bool().ok_or(Fault::Protocol)?,
            },
            "agent_start" | "agent_end" | "turn_start" | "turn_end" | "agent_settled"
                if self.phase != Phase::Working =>
            {
                return Err(Fault::Protocol);
            }
            _ => return Ok(()), // Payload-only telemetry does not establish lifecycle evidence.
        };
        self.record(store, at, signal)?;
        match signal {
            Signal::Start(_) if self.runtime.is_none() => {
                self.runtime = Some(
                    store
                        .outcome_runtime_deadline(self.id)
                        .map_err(|_| Fault::Storage)?
                        .ok_or(Fault::Storage)?,
                );
            }
            Signal::Settled { clean: true } => self.phase = Phase::Exit,
            _ => (),
        }
        Ok(())
    }
}

struct GuestRun<'a> {
    scope: &'a GuestScope,
    cwd: &'a Path,
    loader: &'a Path,
    identity: Option<GuestIdentity>,
    host_file: Option<PathBuf>,
    session_recorded: bool,
}

fn drive(
    collector: &mut Collector<'_>,
    store: &mut Store,
    process: &mut Process,
    prompt: String,
    run: &mut GuestRun<'_>,
    stopped: &AtomicBool,
) -> Result<ExitStatus, Fault> {
    process.send(json!({"id":"state", "type":"get_state"}), || {
        check_control(store, collector, stopped)
    })?;
    let mut prompt = Some(prompt);
    let mut closing = None;
    loop {
        check_control(store, collector, stopped)?;
        if closing.is_some_and(|until| Instant::now() >= until) {
            return Err(Fault::Cleanup);
        }
        match process.next()? {
            Input::Idle if collector.phase != Phase::Exit && process.output_closed() => {
                return Err(Fault::Exit);
            }
            Input::Progress => (),
            Input::Idle => thread::sleep(POLL),
            Input::Eof => {
                if let Some(status) = process.status()? {
                    return if status.success() && collector.phase == Phase::Exit {
                        run.verify_attachment(collector)?;
                        Ok(status)
                    } else {
                        Err(Fault::Exit)
                    };
                }
                if collector.phase != Phase::Exit {
                    return Err(Fault::Exit);
                }
                thread::sleep(POLL);
            }
            Input::Frame(frame) => {
                collector.check(now(), stopped)?;
                if collector.phase == Phase::State && frame["type"] == "response" {
                    let state = parse_state(frame)?;
                    run.attach(collector, store, state, stopped)?;
                    collector.phase = Phase::Prompt;
                    let message = prompt.take().ok_or(Fault::Protocol)?;
                    process.send(
                        json!({"id":"prompt", "type":"prompt", "message":message}),
                        || check_control(store, collector, stopped),
                    )?;
                } else {
                    collector.frame(store, now(), &frame)?;
                    if matches!(frame["type"].as_str(), Some("turn_end" | "entry_appended")) {
                        run.save_session(collector, store);
                    }
                    if collector.phase == Phase::Exit && closing.is_none() {
                        process.close_input();
                        closing = Some(Instant::now() + Duration::from_secs(10));
                    }
                }
            }
        }
    }
}

fn check_control(
    store: &Store,
    collector: &Collector<'_>,
    stopped: &AtomicBool,
) -> Result<(), Fault> {
    let row = store
        .execution(collector.id)
        .map_err(|_| Fault::Storage)?
        .ok_or(Fault::Storage)?;
    if row.status == Status::Stopping {
        return Err(Fault::Cancelled);
    }
    collector.check(now(), stopped)
}

impl GuestRun<'_> {
    fn attach(
        &mut self,
        collector: &mut Collector<'_>,
        store: &mut Store,
        state: StateResponse,
        stopped: &AtomicBool,
    ) -> Result<(), Fault> {
        let ready = collector
            .channel
            .headless_identity()
            .map_err(|_| Fault::Scope)?
            .ok_or(Fault::Scope)?;
        if ready.session != state.session_id {
            return Err(Fault::Scope);
        }
        let identity = GuestIdentity::bind(self.scope, ready.pid, self.cwd, self.loader)
            .map_err(|_| Fault::Scope)?;
        let reference = format!(
            "pivm:{}:{}:{}",
            self.scope.instance, ready.pid, identity.key
        );
        let serialized = serde_json::to_string(&identity).map_err(|_| Fault::Storage)?;
        store
            .pin_guest(collector.id, &serialized)
            .map_err(|_| Fault::Storage)?;
        self.identity = Some(identity);
        self.host_file = Some(
            self.scope
                .host_session(&state.session_file)
                .map_err(|_| Fault::Scope)?,
        );
        store
            .record_next(
                collector.id,
                collector.timestamp(now()),
                EventKind::Process(&reference),
                "verified headless guest process",
            )
            .map_err(|_| Fault::Storage)?;
        collector.session = Some(state.session_id);
        collector.check(now(), stopped)?;
        collector.record(store, now(), Signal::Attached)
    }

    fn save_session(&mut self, collector: &Collector<'_>, store: &mut Store) {
        if self.session_recorded {
            return;
        }
        if let Some(file) = self
            .host_file
            .as_deref()
            .and_then(|path| inspectable_session(path, self.scope))
        {
            self.session_recorded = store
                .record_next(
                    collector.id,
                    collector.timestamp(now()),
                    EventKind::Session(file),
                    "verified headless session file",
                )
                .is_ok();
        }
    }

    fn verify_attachment(&self, collector: &Collector<'_>) -> Result<(), Fault> {
        let ready = collector
            .channel
            .headless_identity()
            .map_err(|_| Fault::Scope)?
            .ok_or(Fault::Scope)?;
        if collector.session.as_deref() != Some(&ready.session)
            || self
                .identity
                .as_ref()
                .is_none_or(|identity| identity.pid != ready.pid)
        {
            return Err(Fault::Scope);
        }
        Ok(())
    }
}

fn parse_state(frame: Value) -> Result<StateResponse, Fault> {
    if frame["id"] != "state" || frame["command"] != "get_state" || frame["success"] != true {
        return Err(Fault::Protocol);
    }
    let state: StateResponse =
        serde_json::from_value(frame["data"].clone()).map_err(|_| Fault::Protocol)?;
    if state.is_streaming
        || state.is_compacting
        || state.message_count != 0
        || state.pending_message_count != 0
    {
        return Err(Fault::Scope);
    }
    Ok(state)
}

fn inspectable_session<'a>(file: &'a Path, guest: &GuestScope) -> Option<&'a str> {
    let root = guest.session_root.canonicalize().ok()?;
    let canonical = file.canonicalize().ok()?;
    if root != guest.session_root
        || canonical != file
        || !canonical.starts_with(root)
        || !file.is_file()
        || file.extension().is_none_or(|ext| ext != "jsonl")
    {
        return None;
    }
    file.to_str()
        .filter(|reference| !reference.chars().any(char::is_control))
}

#[cfg(test)]
mod tests;
