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

use super::wrapper::{MODE, process_started, valid_reference};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_REPLY: usize = 2 * 1024 * 1024;

pub struct Desktop {
    app: PathBuf,
    core: PathBuf,
    generation: CoreGeneration,
}

#[derive(PartialEq, Eq)]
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
}

impl Desktop {
    /// Both executables are host-side tools supplied by the owner, not a routine.
    pub fn new(app: &Path, core: &Path) -> Result<Self> {
        ensure!(
            app.is_absolute() && core.is_absolute(),
            "expected absolute Desktop and Core executables"
        );
        let core = core.canonicalize()?;
        let generation = CoreGeneration::observe(&core)?;
        Ok(Self {
            app: app.canonicalize()?,
            core,
            generation,
        })
    }

    fn verify_generation(&self) -> Result<()> {
        ensure!(
            CoreGeneration::observe(&self.core)? == self.generation,
            "Core generation changed"
        );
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
        ensure!(
            Path::new(&argv[0]).is_absolute() && argv[1] == MODE && valid_reference(&argv[2]),
            "Desktop accepts only prompt-free wrapper argv"
        );
        ensure!(
            cwd.canonicalize().ok().as_deref() == Some(cwd) && cwd.is_dir(),
            "Desktop cwd is no longer the validated directory"
        );
        self.verify_generation()?;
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
        self.verify_generation()?;
        let response = self.app_json(&["do", command, &request.to_string()])?;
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
        self.core_terminal(id, &["get", id, "--json"])
    }

    /// Disable native resume before prompt release. Verify the returned fact,
    /// not just command exit. Never change keep on an unverified terminal.
    pub fn disable_recovery(&self, id: &str) -> Result<Terminal> {
        let result = self.core_terminal(id, &["keep", id, "--off", "--json"])?;
        ensure!(!result.keep, "Core keep is still enabled");
        Ok(result)
    }

    fn core_terminal(&self, id: &str, args: &[&str]) -> Result<Terminal> {
        ensure!(valid_id(id), "invalid Core terminal ID");
        self.verify_generation()?;
        let terminal: Terminal = serde_json::from_value(json_command(&self.core, args)?)
            .map_err(|_| anyhow::anyhow!("unsupported Core terminal reply"))?;
        ensure!(terminal.address == id, "Core returned a different terminal");
        self.verify_generation()?;
        Ok(terminal)
    }

    fn app_json(&self, args: &[&str]) -> Result<Value> {
        json_command(&self.app, args)
    }
}

impl CoreGeneration {
    fn observe(core: &Path) -> Result<Self> {
        let status = json_command(core, &["server", "status", "--json"])?;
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

fn json_command(binary: &Path, args: &[&str]) -> Result<Value> {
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
        let deadline = Instant::now() + COMMAND_TIMEOUT;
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
            if let Some(status) = child.try_wait()? {
                ensure!(status.success(), "local Herdr command failed");
                if eof {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid local Herdr response"))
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
    use std::{fs, os::unix::fs::PermissionsExt};

    use super::*;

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
        fs::write(cwd.join("generation"), "replacement").unwrap();
        assert_eq!(
            desktop.verify_generation().unwrap_err().to_string(),
            "Core generation changed"
        );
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
