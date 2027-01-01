//! Direct Desktop allocation and exact Core lookups. No pane input or fallback.

use std::{
    io::{ErrorKind, Read},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    ObservationLoss,
    wrapper::{MODE, process_started, valid_reference, verify_process},
};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(8);
pub(super) const OBSERVATION_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_REPLY: usize = 2 * 1024 * 1024;

#[derive(Clone)]
pub struct Desktop {
    app: PathBuf,
    core: PathBuf,
    generation: CoreGeneration,
    guard_gui: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct CoreGeneration {
    id: String,
    pid: i32,
    started: (u64, u64),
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
    pub fn is_project_trust(&self) -> bool {
        self.state == "blocked"
            && self.app.as_deref() == Some("pi")
            && self.kind.as_deref() == Some("permission")
            && self.msg.as_deref() == Some("Trust project folder?")
    }
}

impl Desktop {
    /// Both executables are host-side tools supplied by the owner, not a routine.
    pub fn new(app: &Path, core: &Path) -> Result<Self> {
        ensure!(
            app.is_absolute() && core.is_absolute(),
            "expected absolute Desktop and Core executables"
        );
        let core = core.canonicalize()?;
        let generation = CoreGeneration::observe(&core, COMMAND_TIMEOUT)?;
        Ok(Self {
            app: app.canonicalize()?,
            core,
            generation,
            guard_gui: false,
        })
    }

    fn verify_generation(&self, timeout: Duration) -> Result<()> {
        verify_process(self.generation.pid, self.generation.started)?;
        if CoreGeneration::observe(&self.core, timeout)? != self.generation {
            return Err(ObservationLoss::Identity.into());
        }
        Ok(())
    }

    /// Wait for command readiness. Launch the verified app bundle at most once,
    /// only when no Herdr process is observed, using a non-activating open.
    pub(super) fn ready(app: &Path, core: &Path, bundle: &Path) -> Result<Self> {
        Self::ready_mode(app, core, bundle, true)
    }

    #[cfg(feature = "desktop-fixtures")]
    pub(super) fn ready_existing(app: &Path, core: &Path, bundle: &Path) -> Result<Self> {
        Self::ready_mode(app, core, bundle, false)
    }

    fn ready_mode(app: &Path, core: &Path, bundle: &Path, allow_start: bool) -> Result<Self> {
        let bundle = bundle.canonicalize()?;
        let app = app.canonicalize()?;
        let core = core.canonicalize()?;
        ensure!(
            bundle.extension().is_some_and(|ext| ext == "app")
                && app == bundle.join("Contents/MacOS/Herdr"),
            "not the configured Herdr Desktop bundle"
        );
        await_ready(
            || {
                json_command(&app, &["ls"]).is_ok()
                    && CoreGeneration::observe(&core, COMMAND_TIMEOUT).is_ok()
            },
            herdr_running,
            || {
                ensure!(allow_start, "fixture requires an already-running Desktop");
                if herdr_running()? {
                    return Ok(());
                }
                ensure!(
                    bounded_command(
                        Path::new("/usr/bin/open"),
                        &[
                            "-g",
                            "-j",
                            "-a",
                            bundle.to_str().context("unsupported bundle path")?
                        ]
                    )?
                    .0
                    .success(),
                    "cannot start Desktop in background"
                );
                Ok(())
            },
            Duration::from_secs(30),
        )?;
        let mut desktop = Self::new(&app, &core)?;
        desktop.guard_gui = true;
        Ok(desktop)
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
        self.allocate_tracked(space, name, cwd, argv, || {})
    }

    pub(super) fn allocate_tracked(
        &mut self,
        space: &str,
        name: &str,
        cwd: &Path,
        argv: &[String; 3],
        creating: impl FnOnce(),
    ) -> Result<Allocation> {
        ensure!(
            Path::new(&argv[0]).is_absolute() && argv[1] == MODE && valid_reference(&argv[2]),
            "Desktop accepts only prompt-free wrapper argv"
        );
        ensure!(
            cwd.canonicalize().ok().as_deref() == Some(cwd) && cwd.is_dir(),
            "Desktop cwd is no longer the validated directory"
        );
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
        self.verify_generation(COMMAND_TIMEOUT)?;
        if self.guard_gui {
            ensure!(herdr_running()?, "Desktop is no longer running");
        }
        creating();
        let response = json_command(&self.app, &["do", command, &request.to_string()])?;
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
        self.core_terminal(id, &["get", id, "--json"], COMMAND_TIMEOUT)
    }

    pub(super) fn observe_terminal(&self, id: &str) -> Result<Terminal> {
        self.core_terminal(id, &["get", id, "--json"], OBSERVATION_TIMEOUT)
    }

    /// Disable native resume before prompt release. Verify the returned fact,
    /// not just command exit. Never change keep on an unverified terminal.
    pub fn disable_recovery(&self, id: &str) -> Result<Terminal> {
        let result = self.core_terminal(id, &["keep", id, "--off", "--json"], COMMAND_TIMEOUT)?;
        ensure!(!result.keep, "Core keep is still enabled");
        Ok(result)
    }

    fn core_terminal(&self, id: &str, args: &[&str], timeout: Duration) -> Result<Terminal> {
        ensure!(valid_id(id), "invalid Core terminal ID");
        self.verify_generation(timeout)?;
        let reply = json_command_for(&self.core, args, timeout)?;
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
        if self.guard_gui {
            ensure!(herdr_running()?, "Desktop is no longer running");
        }
        json_command(&self.app, args)
    }
}

impl CoreGeneration {
    fn observe(core: &Path, timeout: Duration) -> Result<Self> {
        let status = json_command_for(core, &["server", "status", "--json"], timeout)?;
        let id = status
            .pointer("/core/id")
            .and_then(Value::as_str)
            .filter(|id| valid_id(id))
            .context("Core status did not identify this Core")?;
        let pid = status
            .get("pid")
            .and_then(Value::as_i64)
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|&pid| pid > 1)
            .context("Core status did not identify a live process")?;
        Ok(Self {
            id: id.into(),
            pid,
            started: process_started(pid)?,
        })
    }
}

fn await_ready(
    mut probe: impl FnMut() -> bool,
    mut running: impl FnMut() -> Result<bool>,
    open: impl FnOnce() -> Result<()>,
    limit: Duration,
) -> Result<()> {
    // Executing the GUI binary without an active app is itself a launch path.
    if running()? {
        if probe() {
            return Ok(());
        }
    } else {
        open()?;
    }
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if running()? && probe() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(150));
    }
    anyhow::bail!("Desktop did not become ready")
}

fn herdr_running() -> Result<bool> {
    // SAFETY: geteuid has no preconditions. Only the current user's process counts.
    let uid = unsafe { libc::geteuid() }.to_string();
    match bounded_command(Path::new("/usr/bin/pgrep"), &["-u", &uid, "-x", "Herdr"])?
        .0
        .code()
    {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => anyhow::bail!("cannot determine whether Desktop is running"),
    }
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
mod tests {
    use std::{cell::Cell, fs, os::unix::fs::PermissionsExt};

    use super::*;

    #[test]
    fn cold_start_opens_once_and_never_opens_when_already_running() {
        let probes = Cell::new(0);
        let opens = Cell::new(0);
        await_ready(
            || {
                assert_eq!(
                    opens.get(),
                    1,
                    "GUI command was invoked before a confirmed start"
                );
                probes.set(probes.get() + 1);
                probes.get() == 3
            },
            || Ok(opens.get() > 0),
            || {
                opens.set(opens.get() + 1);
                Ok(())
            },
            Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(opens.get(), 1);
        assert!(
            await_ready(
                || false,
                || Ok(true),
                || panic!("must not reopen Desktop"),
                Duration::ZERO
            )
            .is_err()
        );
        assert!(
            await_ready(
                || panic!("must not invoke GUI binary on an inconclusive presence check"),
                || anyhow::bail!("unknown process state"),
                || panic!("must not open on uncertainty"),
                Duration::ZERO
            )
            .is_err()
        );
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
    fn creates_one_local_first_tab_then_requires_its_exact_local_space() {
        let fixture = tempfile::tempdir().unwrap();
        let cwd = fixture.path().canonicalize().unwrap();
        let app = cwd.join("fake-desktop");
        fs::write(
            &app,
            r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
case "$1" in
    server) printf '{"core":{"id":"%s"},"pid":%s}\n' "$(/bin/cat generation)" "$PPID" ;;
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
        fs::write(cwd.join("generation"), "first").unwrap();
        let mut desktop = Desktop::new(&app, &app).unwrap();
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
        fs::write(cwd.join("lose-reply"), "").unwrap();
        let attempted = Cell::new(0);
        let error = desktop.allocate_tracked("Fixture", "test:lost #3", &cwd, &argv, || {
            attempted.set(attempted.get() + 1)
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
        Desktop::new(&app, &app)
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
    }
}
