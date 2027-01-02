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
    runner::{GuestScope, now, private_database},
    wrapper::validate_prompt,
};
use crate::{
    scheduler::{Launch, LaunchFailure, Launcher, prompt_digest},
    store::{
        EventKind, Status, Store,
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
            let mut command = command(config, &self.cwd, &loader, &self.selectors);
            let mut process =
                Process::spawn(&mut command, &mut attempted).map_err(|_| Fault::Transport)?;
            let mut collector = Collector::new(self.id, armed, deadline, intent);
            let mut run = GuestRun {
                scope: &guest,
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
            let cleaned = run.confirm_stop();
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
    identity: Option<(u32, String)>,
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
        collector.check(now(), stopped)
    })?;
    let mut prompt = Some(prompt);
    let mut closing = None;
    loop {
        collector.check(now(), stopped)?;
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
                        || collector.check(now(), stopped),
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

impl GuestRun<'_> {
    fn confirm_stop(&self) -> bool {
        let Some((pid, key)) = &self.identity else {
            return false;
        };
        // Bounded retries give the in-guest RPC shutdown time to settle.
        for probe in 0..3 {
            if probe > 0 {
                thread::sleep(Duration::from_millis(250));
            }
            if matches!(self.scope.guest_stopped(*pid, key), Ok(true)) {
                return true;
            }
        }
        false
    }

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
        let key = self
            .scope
            .guest_process(ready.pid, self.cwd, self.loader)
            .map_err(|_| Fault::Scope)?;
        let reference = format!("pivm:{}:{}:{key}", self.scope.instance, ready.pid);
        self.identity = Some((ready.pid, key));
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
                .is_none_or(|(pid, _)| *pid != ready.pid)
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
