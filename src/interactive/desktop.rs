//! Direct Desktop allocation and exact Core lookups. No pane input or fallback.

use std::{
    io::{ErrorKind, Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    ObservationLoss,
    wrapper::{
        MODE, local_peer, owned_process_started, process_started, valid_reference, verify_process,
    },
};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(8);
pub(super) const OBSERVATION_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_REPLY: usize = 2 * 1024 * 1024;

#[derive(Clone)]
pub struct Desktop {
    app: PathBuf,
    core_socket: PathBuf,
    generation: CoreGeneration,
    gui: Option<ProcessIdentity>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CoreGeneration {
    id: String,
    pid: i32,
    started: (u64, u64),
}

type ProcessIdentity = (i32, (u64, u64));

#[derive(Serialize, Deserialize)]
pub(super) struct TerminalIdentity {
    socket: PathBuf,
    generation: CoreGeneration,
    address: String,
    pid: i32,
    created_ms: i64,
}

#[derive(Deserialize)]
pub struct Allocation {
    pub space: String,
    pub tab: String,
    pub terminal: String,
}

#[derive(Deserialize)]
pub struct Terminal {
    pub address: String,
    pub pid: i32,
    pub created_ms: i64,
    pub keep: bool,
    pub state: String,
    pub cwd: PathBuf,
    pub argv: Vec<String>,
    pub first_message: Option<String>,
    pub status: Option<ProgramStatus>,
}

#[derive(Deserialize)]
pub struct ProgramStatus {
    pub state: String,
    pub app: Option<String>,
    pub kind: Option<String>,
    pub msg: Option<String>,
}

impl ProgramStatus {
    pub(super) fn is_pi_settled(&self) -> bool {
        self.app.as_deref() == Some("pi") && matches!(self.state.as_str(), "idle" | "done")
    }

    pub fn is_project_trust(&self) -> bool {
        self.state == "blocked"
            && self.app.as_deref() == Some("pi")
            && self.kind.as_deref() == Some("permission")
            && self.msg.as_deref() == Some("Trust project folder?")
    }
}

impl Desktop {
    pub(super) fn pin(&self, terminal: &Terminal) -> TerminalIdentity {
        TerminalIdentity {
            socket: self.core_socket.clone(),
            generation: self.generation.clone(),
            address: terminal.address.clone(),
            pid: terminal.pid,
            created_ms: terminal.created_ms,
        }
    }

    pub(super) fn reattach(pin: TerminalIdentity) -> Result<(Self, Terminal)> {
        // Observe only the saved Core generation. No Desktop CLI, GUI check,
        // allocation or restoration is needed to monitor an existing tab.
        let desktop = Self {
            app: PathBuf::new(),
            core_socket: pin.socket.clone(),
            generation: pin.generation.clone(),
            gui: None,
        };
        let terminal = desktop.observe_terminal(&pin.address)?;
        pin.check(&terminal)?;
        Ok((desktop, terminal))
    }
    pub(super) fn connect(
        app: PathBuf,
        core_socket: &Path,
        gui: Option<ProcessIdentity>,
    ) -> Result<Self> {
        ensure!(
            core_socket.is_absolute(),
            "expected an absolute Core socket path"
        );
        let generation = CoreGeneration::observe(core_socket, COMMAND_TIMEOUT, None)?;
        Ok(Self {
            app,
            core_socket: core_socket.into(),
            generation,
            gui,
        })
    }

    fn verify_generation(&self, timeout: Duration) -> Result<()> {
        verify_process(self.generation.pid, self.generation.started)?;
        if CoreGeneration::observe(&self.core_socket, timeout, Some(&self.generation))?
            != self.generation
        {
            return Err(ObservationLoss::Identity.into());
        }
        Ok(())
    }

    /// Only use an already-registered Desktop and its already-listening Core.
    pub fn ready(app: &Path, core_socket: &Path, bundle: &Path) -> Result<Self> {
        Self::ready_with_lookup(app, core_socket, bundle, registered_gui)
    }

    pub(super) fn ready_with_lookup(
        app: &Path,
        core_socket: &Path,
        bundle: &Path,
        lookup: impl FnOnce(&Path, &Path) -> Result<Option<ProcessIdentity>>,
    ) -> Result<Self> {
        let desktop = Self::registered(app, core_socket, bundle, lookup)?;
        desktop.app_json(&["ls"])?;
        desktop.verify_generation(COMMAND_TIMEOUT)?;
        desktop.check_gui()?;
        Ok(desktop)
    }

    fn registered(
        app: &Path,
        core_socket: &Path,
        bundle: &Path,
        lookup: impl FnOnce(&Path, &Path) -> Result<Option<ProcessIdentity>>,
    ) -> Result<Self> {
        ensure!(
            app.is_absolute() && bundle.is_absolute(),
            "expected absolute Desktop paths"
        );
        let bundle = bundle.canonicalize()?;
        let app = app.canonicalize()?;
        ensure!(
            bundle.extension().is_some_and(|ext| ext == "app")
                && app == bundle.join("Contents/MacOS/Herdr"),
            "not the configured Herdr Desktop bundle"
        );
        let gui = lookup(&bundle, &app)?.ok_or(ObservationLoss::DesktopNotRunning)?;
        Self::connect(app, core_socket, Some(gui))
    }

    pub(super) fn focus_saved(
        app: &Path,
        core_socket: &Path,
        bundle: &Path,
        reference: &str,
        saved: &str,
    ) -> Result<()> {
        let pin: TerminalIdentity = serde_json::from_str(saved)?;
        ensure!(
            pin.socket == core_socket && pin.address == reference,
            ObservationLoss::Identity
        );
        let desktop = Self::registered(app, core_socket, bundle, registered_gui)?;
        desktop.focus_pinned(&pin, |args| {
            desktop.app_json(args)?;
            desktop.check_gui()
        })
    }

    fn focus_pinned(
        &self,
        pin: &TerminalIdentity,
        send: impl FnOnce(&[&str]) -> Result<()>,
    ) -> Result<()> {
        ensure!(
            self.gui.is_some()
                && self.core_socket == pin.socket
                && self.generation == pin.generation,
            ObservationLoss::Identity
        );
        pin.check(&self.observe_terminal(&pin.address)?)?;
        send(&[
            "do",
            "pane.focus",
            &json!({"terminal": pin.address}).to_string(),
        ])?;
        pin.check(&self.observe_terminal(&pin.address)?)?;
        Ok(())
    }

    /// Use one coordinator for all creates. A failed create has ambiguous side
    /// effects; the caller must never retry it or release its pending grant.
    pub fn allocate(
        &mut self,
        space: &str,
        name: &str,
        cwd: &Path,
        argv: &[String; 3],
    ) -> Result<Allocation> {
        self.allocate_tracked(space, name, cwd, argv, || Ok(()))
    }

    pub(super) fn allocate_tracked(
        &mut self,
        space: &str,
        name: &str,
        cwd: &Path,
        argv: &[String; 3],
        creating: impl FnOnce() -> Result<()>,
    ) -> Result<Allocation> {
        ensure!(
            Path::new(&argv[0]).is_absolute() && argv[1] == MODE && valid_reference(&argv[2]),
            "Desktop accepts only prompt-free wrapper argv"
        );
        ensure!(
            cwd.canonicalize().ok().as_deref() == Some(cwd) && cwd.is_dir(),
            "Desktop cwd is no longer the validated directory"
        );
        self.check_gui()?;
        self.verify_generation(COMMAND_TIMEOUT)?;
        let listing = self.app_json(&["ls"])?;
        let spaces = listing
            .get("spaces")
            .unwrap_or(&listing)
            .as_array()
            .context("unsupported Desktop listing")?;
        let mut matches = spaces
            .iter()
            .filter(|item| item.get("name").and_then(Value::as_str) == Some(space));
        let existing = matches.next();
        ensure!(matches.next().is_none(), "ambiguous Desktop space name");
        let (command, request, expected) = match existing {
            Some(item) => {
                ensure!(
                    item.get("machine").is_some_and(Value::is_null),
                    "Desktop space is not explicitly local"
                );
                let id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| valid_id(id))
                    .context("invalid Desktop space ID")?;
                (
                    "tab.new",
                    json!({"space":id,"folder":cwd,"name":name,"argv":argv,"focus":false}),
                    Some(id),
                )
            }
            None => (
                "space.new",
                json!({"name":space,"folder":cwd,"tab":name,"machine":"","argv":argv,"focus":false}),
                None,
            ),
        };
        let request = request.to_string();
        self.check_gui()?;
        self.verify_generation(COMMAND_TIMEOUT)?;
        self.check_gui()?;
        creating()?;
        let response = json_command(&self.app, &["do", command, &request])?;
        let result: Allocation =
            serde_json::from_value(response).context("unsupported Desktop create reply")?;
        ensure!(
            valid_id(&result.space) && valid_id(&result.tab) && valid_id(&result.terminal),
            "invalid Desktop create IDs"
        );
        ensure!(
            expected.is_none_or(|id| result.space == id),
            "Desktop allocated in a different space"
        );
        Ok(result)
    }

    pub fn terminal(&self, id: &str) -> Result<Terminal> {
        self.core_terminal(id, "terminal.get", json!({"terminal": id}), COMMAND_TIMEOUT)
    }

    pub(super) fn observe_terminal(&self, id: &str) -> Result<Terminal> {
        self.core_terminal(
            id,
            "terminal.get",
            json!({"terminal": id}),
            OBSERVATION_TIMEOUT,
        )
    }

    /// Disable native resume before prompt release. Verify the returned fact,
    /// not just command exit. Never change keep on an unverified terminal.
    pub fn disable_recovery(&self, id: &str) -> Result<Terminal> {
        let result = self.core_terminal(
            id,
            "terminal.keep",
            json!({"terminal": id, "keep": false}),
            COMMAND_TIMEOUT,
        )?;
        ensure!(!result.keep, "Core keep is still enabled");
        Ok(result)
    }

    fn core_terminal(
        &self,
        id: &str,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Terminal> {
        ensure!(valid_id(id), "invalid Core terminal ID");
        self.verify_generation(timeout)?;
        let (_, reply) = core_rpc(
            &self.core_socket,
            method,
            params,
            timeout,
            Some(&self.generation),
        )?;
        self.verify_generation(timeout)?;
        if reply.get("address").and_then(Value::as_str) == Some(id)
            && reply.get("state").and_then(Value::as_str) == Some("finished")
        {
            return Err(ObservationLoss::Identity.into());
        }
        let terminal: Terminal = serde_json::from_value(reply)
            .map_err(|_| anyhow::anyhow!("unsupported Core terminal reply"))?;
        if terminal.address != id {
            return Err(ObservationLoss::Identity.into());
        }
        Ok(terminal)
    }

    fn app_json(&self, args: &[&str]) -> Result<Value> {
        self.check_gui()?;
        json_command(&self.app, args)
    }

    fn check_gui(&self) -> Result<()> {
        if let Some((pid, started)) = self.gui {
            ensure!(
                matches!(owned_process_started(pid, &self.app), Ok(current) if current == started),
                ObservationLoss::DesktopNotRunning
            );
        }
        Ok(())
    }
}

impl TerminalIdentity {
    fn check(&self, terminal: &Terminal) -> Result<()> {
        ensure!(
            terminal.address == self.address
                && terminal.pid == self.pid
                && terminal.created_ms == self.created_ms
                && !terminal.keep
                && terminal.state == "live",
            ObservationLoss::Identity
        );
        Ok(())
    }
}

impl CoreGeneration {
    fn observe(socket: &Path, timeout: Duration, expected: Option<&Self>) -> Result<Self> {
        let ((pid, started), status) =
            core_rpc(socket, "server.status", json!({}), timeout, expected)?;
        let id = status
            .pointer("/core/id")
            .and_then(Value::as_str)
            .filter(|id| valid_id(id))
            .context("Core status did not identify this Core")?;
        ensure!(
            status["pid"].as_i64() == Some(i64::from(pid)),
            "Core status did not match its socket peer"
        );
        Ok(Self {
            id: id.into(),
            pid,
            started,
        })
    }
}

// Query AppKit, not the process table or an Apple event addressed to Herdr.
// A CLI invocation of the same executable does not register as this GUI app.
fn registered_gui(bundle: &Path, app: &Path) -> Result<Option<ProcessIdentity>> {
    let script = r#"
ObjC.import('AppKit');
const apps = $.NSRunningApplication.runningApplicationsWithBundleIdentifier('dev.herdr.app');
const matches = [];
for (let i = 0; i < Number(apps.count); i++) {
    const app = apps.objectAtIndex(i);
    // Normal and accessory apps can show windows; prohibited (2) cannot.
    if (app.isTerminated || !app.isFinishedLaunching || Number(app.activationPolicy) === 2) continue;
    const bundle = app.bundleURL;
    const executable = app.executableURL;
    if (bundle && executable) {
        matches.push([app.processIdentifier, ObjC.unwrap(bundle.path), ObjC.unwrap(executable.path)]);
    }
}
JSON.stringify(matches);
"#;
    let (status, reply) = bounded_command(
        Path::new("/usr/bin/osascript"),
        &["-l", "JavaScript", "-e", script],
    )?;
    ensure!(status.success(), "cannot query Desktop GUI registration");
    let registrations: Vec<(i32, PathBuf, PathBuf)> =
        serde_json::from_slice(&reply).context("invalid Desktop GUI registration reply")?;
    let mut matched = None;
    for (pid, registered_bundle, executable) in registrations {
        if pid > 1
            && registered_bundle.canonicalize().ok().as_deref() == Some(bundle)
            && executable.canonicalize().ok().as_deref() == Some(app)
        {
            ensure!(matched.is_none(), "ambiguous Desktop GUI registration");
            matched = Some((pid, owned_process_started(pid, app)?));
        }
    }
    Ok(matched)
}

// The Core 0.1.23 CLI can bootstrap when its endpoint disappears. Its documented
// plain-mode socket API never does. Authenticate the connected peer before any RPC.
fn core_rpc(
    socket: &Path,
    method: &str,
    params: Value,
    timeout: Duration,
    expected: Option<&CoreGeneration>,
) -> Result<(ProcessIdentity, Value)> {
    let deadline = Instant::now() + timeout;
    let mut stream = UnixStream::connect(socket).map_err(|error| match error.kind() {
        ErrorKind::NotFound | ErrorKind::ConnectionRefused if expected.is_some() => {
            ObservationLoss::Identity
        }
        ErrorKind::NotFound | ErrorKind::ConnectionRefused => {
            ObservationLoss::Evidence("Herdr Core is not listening; open Herdr before a future run")
        }
        _ => ObservationLoss::Unavailable("cannot connect to the existing Core socket"),
    })?;
    let pid = local_peer(&stream)?;
    let started = process_started(pid)?;
    if let Some(expected) = expected {
        ensure!(
            (pid, started) == (expected.pid, expected.started),
            ObservationLoss::Identity
        );
    }
    // Configure timeouts before sending. Core can reply and close as soon as
    // it has the request; configuring the socket after that can fail on macOS.
    stream.set_write_timeout(Some(timeout))?;
    stream.set_read_timeout(Some(timeout))?;
    writeln!(
        stream,
        "{}",
        json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
    )?;
    let mut bytes = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        ensure!(Instant::now() < deadline, "Core reply timed out");
        let size = stream.read(&mut buffer)?;
        ensure!(size > 0, "Core closed without a reply");
        let end = buffer[..size].iter().position(|&byte| byte == b'\n');
        let payload = &buffer[..end.unwrap_or(size)];
        ensure!(
            bytes.len() + payload.len() <= MAX_REPLY,
            "Core reply exceeds its size limit"
        );
        bytes.extend_from_slice(payload);
        if end.is_some() {
            break;
        }
    }
    let mut reply: Value =
        serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid Core reply"))?;
    ensure!(
        reply["jsonrpc"] == "2.0" && reply["id"] == 1 && reply.get("error").is_none(),
        "Core RPC failed"
    );
    let result = reply
        .as_object_mut()
        .and_then(|reply| reply.remove("result"))
        .context("missing Core result")?;
    Ok(((pid, started), result))
}

fn json_command(binary: &Path, args: &[&str]) -> Result<Value> {
    json_command_for(binary, args, COMMAND_TIMEOUT)
}

fn json_command_for(binary: &Path, args: &[&str], timeout: Duration) -> Result<Value> {
    let (status, bytes) = bounded_command_for(binary, args, timeout)?;
    ensure!(status.success(), "local Herdr command failed");
    serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid local Herdr response"))
}

pub(super) fn bounded_command(
    binary: &Path,
    args: &[&str],
) -> Result<(std::process::ExitStatus, Vec<u8>)> {
    bounded_command_for(binary, args, COMMAND_TIMEOUT)
}

pub(super) fn bounded_command_for(
    binary: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<(std::process::ExitStatus, Vec<u8>)> {
    let mut child = Command::new(binary)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .context("cannot run local Herdr command")?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let result = (|| {
        // SAFETY: stdout owns a live pipe; F_SETFL takes an integer.
        ensure!(
            unsafe { libc::fcntl(stdout.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == 0,
            "cannot bound local Herdr response"
        );
        let deadline = Instant::now() + timeout;
        let mut bytes = Vec::new();
        let mut buffer = [0; 8192];
        let mut eof = false;
        loop {
            ensure!(Instant::now() < deadline, "local Herdr command timed out");
            if !eof {
                match stdout.read(&mut buffer) {
                    Ok(0) => eof = true,
                    Ok(size) => {
                        ensure!(
                            bytes.len() + size <= MAX_REPLY,
                            "local Herdr reply exceeds its size limit"
                        );
                        bytes.extend_from_slice(&buffer[..size]);
                        continue;
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            ErrorKind::WouldBlock | ErrorKind::Interrupted
                        ) => {}
                    Err(error) => return Err(error).context("cannot read local Herdr result"),
                }
            }
            if let Some(status) = child.try_wait()?
                && eof
            {
                return Ok((status, bytes));
            }
            thread::sleep(Duration::from_millis(10));
        }
    })();
    if result.is_err() {
        // This is the CLI command we spawned, never the Desktop/Core service or
        // terminal it may already have allocated. An ambiguous create stays so.
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|value| value.is_ascii_alphanumeric() || value == b'-')
}

impl Terminal {
    pub fn matches_wrapper(&self, cwd: &Path, argv: &[String; 3]) -> bool {
        // Desktop 0.1.21 / Core 0.1.23 wrap structured argv in this literal
        // trampoline. No other shell source or partial argv match is accepted.
        let shell = ["/bin/zsh", "-lic", "\"$@\"; exec \"$0\" -li", "/bin/zsh"];
        let matches = self.argv == argv
            || (self.argv.starts_with(&shell.map(String::from)) && self.argv[4..] == argv[..]);
        self.pid > 1
            && self.created_ms > 0
            && self.cwd == cwd
            && self.state == "live"
            && self.first_message.is_none()
            && matches
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::{
        cell::Cell,
        fs,
        io::{BufRead, BufReader},
        os::unix::{fs::PermissionsExt, net::UnixListener},
    };

    use super::*;

    pub(in crate::interactive) fn fake_core(cwd: &Path) -> PathBuf {
        let path = cwd.join("core.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let generation = cwd.join("generation");
        let terminal = cwd.join("terminal.json");
        fs::write(&generation, "first").unwrap();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut line = String::new();
                if BufReader::new(&stream).read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let request: Value = serde_json::from_str(&line).unwrap();
                let result = if request["method"] == "terminal.get" {
                    assert_eq!(request["params"]["terminal"], "t1");
                    serde_json::from_slice::<Value>(&fs::read(&terminal).unwrap()).unwrap()
                } else {
                    assert_eq!(
                        request,
                        json!({"jsonrpc":"2.0","id":1,"method":"server.status","params":{}})
                    );
                    let id = fs::read_to_string(&generation).unwrap();
                    json!({"core":{"id":id},"pid":std::process::id()})
                };
                let reply = json!({"jsonrpc":"2.0","id":1,"result":result});
                writeln!(stream, "{reply}").unwrap();
            }
        });
        path
    }

    #[test]
    fn cli_only_or_absent_core_never_launches_desktop_or_core() {
        let fixture = tempfile::tempdir_in("/private/tmp").unwrap();
        let bundle = fixture.path().join("Herdr.app");
        let app = bundle.join("Contents/MacOS/Herdr");
        let commands = app.with_file_name("commands");
        fs::create_dir_all(app.parent().unwrap()).unwrap();
        fs::write(
            &app,
            r#"#!/bin/sh
if [ "$1" = cli ]; then read -r line; exit 0; fi
printf '%s\n' "$1" >> "$(dirname "$0")/commands"
"#,
        )
        .unwrap();
        fs::set_permissions(&app, fs::Permissions::from_mode(0o700)).unwrap();
        let mut cli = Command::new(&app)
            .arg("cli")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        // The socket stands in for a live Core which must not be contacted
        // while the only Herdr invocation is a CLI with no GUI registration.
        let socket = fixture.path().join("core.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let absent = Desktop::ready_with_lookup(&app, &socket, &bundle, |_, _| Ok(None));
        assert!(cli.try_wait().unwrap().is_none());
        drop(cli.stdin.take());
        assert!(cli.wait().unwrap().success());
        assert!(matches!(
            absent.err().unwrap().downcast_ref::<ObservationLoss>(),
            Some(ObservationLoss::DesktopNotRunning)
        ));
        listener.set_nonblocking(true).unwrap();
        assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        drop(listener); // Leave a stale socket file: it is not proof of a live Core.

        for _ in 0..2 {
            let missing_core = Desktop::ready_with_lookup(&app, &socket, &bundle, |_, _| {
                let pid = std::process::id() as i32;
                Ok(Some((pid, process_started(pid)?)))
            });
            assert!(matches!(
                missing_core
                    .err()
                    .unwrap()
                    .downcast_ref::<ObservationLoss>(),
                Some(ObservationLoss::Evidence(
                    "Herdr Core is not listening; open Herdr before a future run"
                ))
            ));
            assert!(!commands.exists());
            if socket.exists() {
                fs::remove_file(&socket).unwrap();
            }
        }
    }

    #[test]
    fn only_a_visible_typed_trust_record_counts_as_trust() {
        for (msg, kind, expected) in [
            ("Trust project folder?", "permission", true),
            ("Approve action?", "permission", false),
            ("Trust project folder?", "question", false),
        ] {
            let status = ProgramStatus {
                state: "blocked".into(),
                app: Some("pi".into()),
                kind: Some(kind.into()),
                msg: Some(msg.into()),
            };
            assert_eq!(status.is_project_trust(), expected);
        }
    }

    #[test]
    fn reattach_requires_the_original_core_and_terminal_generation() {
        let fixture = tempfile::tempdir_in("/private/tmp").unwrap();
        let cwd = fixture.path();
        let socket = fake_core(cwd);
        let terminal = cwd.join("terminal.json");
        let snapshot = |created_ms| {
            json!({"address":"t1", "pid":std::process::id(), "created_ms":created_ms,
            "keep":false, "state":"live", "cwd":cwd, "argv":[], "status":{"app":"pi", "state":"done"}})
        };
        fs::write(&terminal, snapshot(10).to_string()).unwrap();
        let desktop = Desktop::connect(PathBuf::new(), &socket, None).unwrap();
        let current = desktop.observe_terminal("t1").unwrap();
        let (_, same) = Desktop::reattach(desktop.pin(&current)).unwrap();
        assert!(same.status.unwrap().is_pi_settled());
        fs::write(&terminal, snapshot(11).to_string()).unwrap();
        assert!(Desktop::reattach(desktop.pin(&current)).is_err());
        fs::write(&terminal, snapshot(10).to_string()).unwrap();
        fs::write(cwd.join("generation"), "not-original").unwrap();
        assert!(Desktop::reattach(desktop.pin(&current)).is_err());
    }

    #[test]
    fn focus_sends_only_one_pane_focus_to_the_pinned_existing_terminal() {
        let fixture = tempfile::tempdir_in("/private/tmp").unwrap();
        let cwd = fixture.path();
        let socket = fake_core(cwd);
        let terminal = cwd.join("terminal.json");
        let pid = std::process::id();
        let snapshot = |created_ms, state| {
            json!({"address":"t1", "pid":pid, "created_ms":created_ms,
                "keep":false, "state":state, "cwd":cwd, "argv":[]})
            .to_string()
        };
        fs::write(&terminal, snapshot(10, "live")).unwrap();
        let mut desktop = Desktop::connect(PathBuf::new(), &socket, None).unwrap();
        let pin = desktop.pin(&desktop.observe_terminal("t1").unwrap());
        assert!(
            desktop
                .focus_pinned(&pin, |_| panic!("GUI not ready"))
                .is_err()
        );
        desktop.gui = Some((pid as i32, process_started(pid as i32).unwrap()));
        let calls = Cell::new(0);
        desktop
            .focus_pinned(&pin, |args| {
                assert_eq!(args, ["do", "pane.focus", r#"{"terminal":"t1"}"#]);
                calls.set(calls.get() + 1);
                Ok(())
            })
            .unwrap();
        assert_eq!(calls.get(), 1);
        for (created_ms, state) in [(10, "finished"), (20, "live")] {
            fs::write(&terminal, snapshot(created_ms, state)).unwrap();
            assert!(
                desktop
                    .focus_pinned(&pin, |_| panic!("terminal was lost or replaced"))
                    .is_err()
            );
        }
        fs::write(&terminal, snapshot(10, "live")).unwrap();
        fs::write(cwd.join("generation"), "replacement").unwrap();
        assert!(
            desktop
                .focus_pinned(&pin, |_| panic!("original Core is gone"))
                .is_err()
        );
        drop(UnixStream::connect(&socket).unwrap());
    }

    #[test]
    fn creates_one_local_first_tab_then_requires_its_exact_local_space() {
        let fixture = tempfile::tempdir_in("/private/tmp").unwrap();
        let cwd = fixture.path().canonicalize().unwrap();
        let app = cwd.join("fake-desktop");
        fs::write(
            &app,
            r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
case "$1" in
    ls) /bin/cat spaces.json ;;
    do) printf '%s\n' "$2" > verb; printf '%s\n' "$3" > request.json
        test ! -f lose-reply || exit 1
        printf '%s\n' '{"space":"space-a","tab":"tab-b","terminal":"t1"}' ;;
    *) exit 2 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&app, fs::Permissions::from_mode(0o700)).unwrap();
        let socket = fake_core(&cwd);
        let mut desktop = Desktop::connect(app.clone(), &socket, None).unwrap();
        let argv = ["/example/pi-routines".into(), MODE.into(), "a".repeat(32)];
        let listing = cwd.join("spaces.json");
        fs::write(&listing, "[]").unwrap();
        desktop
            .allocate("Fixture", "test:one #1", &cwd, &argv)
            .unwrap();
        assert_eq!(fs::read_to_string(cwd.join("verb")).unwrap(), "space.new\n");
        let request: Value =
            serde_json::from_slice(&fs::read(cwd.join("request.json")).unwrap()).unwrap();
        assert_eq!(
            request,
            json!({"name":"Fixture","folder":cwd,"tab":"test:one #1","machine":"","argv":argv,"focus":false})
        );

        fs::write(
            &listing,
            r#"[{"name":"Fixture","id":"space-a","machine":null}]"#,
        )
        .unwrap();
        desktop
            .allocate("Fixture", "test:two #2", &cwd, &argv)
            .unwrap();
        assert_eq!(fs::read_to_string(cwd.join("verb")).unwrap(), "tab.new\n");
        let request: Value =
            serde_json::from_slice(&fs::read(cwd.join("request.json")).unwrap()).unwrap();
        assert_eq!(
            request,
            json!({"space":"space-a","folder":cwd,"name":"test:two #2","argv":argv,"focus":false})
        );

        fs::remove_file(cwd.join("verb")).unwrap();
        for spaces in [
            r#"[{"name":"Fixture","id":"space-a","machine":"remote"}]"#,
            r#"[{"name":"Fixture","id":"space-a","machine":null},{"name":"Fixture","id":"space-b","machine":null}]"#,
        ] {
            fs::write(&listing, spaces).unwrap();
            assert!(
                desktop
                    .allocate("Fixture", "test:three #3", &cwd, &argv)
                    .is_err()
            );
            assert!(!cwd.join("verb").exists());
        }
        fs::write(&listing, "[]").unwrap();
        assert!(
            desktop
                .allocate_tracked("Fixture", "test:cancelled", &cwd, &argv, || anyhow::bail!(
                    "cancelled before external launch"
                ))
                .is_err()
        );
        assert!(!cwd.join("verb").exists());
        fs::write(cwd.join("lose-reply"), "").unwrap();
        let attempted = Cell::new(0);
        let error = desktop.allocate_tracked("Fixture", "test:lost #3", &cwd, &argv, || {
            attempted.set(attempted.get() + 1);
            Ok(())
        });
        assert!(error.is_err());
        assert_eq!(attempted.get(), 1);
        assert_eq!(fs::read_to_string(cwd.join("verb")).unwrap(), "space.new\n");
        fs::remove_file(cwd.join("verb")).unwrap();
        fs::write(cwd.join("generation"), "replacement").unwrap();
        assert_eq!(
            desktop
                .verify_generation(COMMAND_TIMEOUT)
                .unwrap_err()
                .to_string(),
            "original terminal or process identity lost"
        );
        // A separate fresh launch can pin the replacement; the stale handle cannot.
        Desktop::connect(app, &socket, None)
            .unwrap()
            .verify_generation(COMMAND_TIMEOUT)
            .unwrap();
        let unsafe_argv = [
            "/example/pi-routines".into(),
            MODE.into(),
            "synthetic payload".into(),
        ];
        assert!(
            desktop
                .allocate("Fixture", "test:three #3", &cwd, &unsafe_argv)
                .is_err()
        );
        assert!(!cwd.join("verb").exists());
        drop(UnixStream::connect(&socket).unwrap());
    }
}
