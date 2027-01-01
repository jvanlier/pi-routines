//! Host-only macOS wrapper. The opaque argv reference is not authentication.

use std::{
    env, fs,
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{DirBuilderExt, MetadataExt},
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{
    PendingLaunch,
    desktop::{Desktop, Terminal},
};
use crate::store::Store;

const MAX_FRAME: usize = 96 * 1024;
const WAIT: Duration = Duration::from_secs(30);
pub const MODE: &str = "__desktop-wrapper";

/// The approved interactive route is limited to disposable fixtures. Do not
/// generalize its invocation-only approval to arbitrary routine checkouts.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureRecipe {
    pub cwd: PathBuf,
    pub pivm: PathBuf,
    pub extensions: Vec<PathBuf>,
}

impl FixtureRecipe {
    fn validate(&self) -> Result<()> {
        let root = self.cwd.parent().context("missing fixture mount")?;
        let suffix = root
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("pi-routines-desktop."))
            .filter(|suffix| {
                !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
            })
            .context("expected a disposable Desktop fixture")?;
        ensure!(
            root.parent() == Some(Path::new("/private/tmp"))
                && self.cwd == root.join("main")
                && self.cwd.canonicalize().ok().as_ref() == Some(&self.cwd),
            "wrapper cwd is not the verified disposable fixture"
        );
        let marker = self.cwd.join("README.md");
        let entry = fs::symlink_metadata(&marker)?;
        ensure!(
            entry.is_file()
                && entry.len() <= 4096
                && fs::read_to_string(marker)?
                    .starts_with(&format!("Synthetic Desktop fixture {suffix}.")),
            "missing synthetic fixture marker"
        );
        ensure!(
            self.pivm.is_absolute()
                && self.pivm.file_name().is_some_and(|name| name == "pivm")
                && self.pivm.canonicalize().ok().as_ref() == Some(&self.pivm)
                && self.pivm.is_file(),
            "wrapper requires a pinned PiVM executable"
        );
        ensure!(
            self.extensions.iter().all(|path| path.is_absolute()),
            "wrapper extension paths must be absolute"
        );
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant<'a> {
    recipe: FixtureRecipe,
    prompt: std::borrow::Cow<'a, str>,
}

pub struct Rendezvous {
    dir: PathBuf,
    listener: UnixListener,
    binary: PathBuf,
    mount: PathBuf,
    deadline: Instant,
}

impl Rendezvous {
    /// `mount` must be the verified PiVM mount root (not necessarily cwd). All
    /// guest mounts must exclude the host state and rendezvous directory.
    pub fn bind(pending: &PendingLaunch, mount: &Path) -> Result<Self> {
        validate_prompt(&pending.prompt)?;
        let dir = directory(pending.reference())?;
        let mount = mount.canonicalize()?;
        ensure!(
            !dir.starts_with(&mount),
            "host rendezvous would be in a guest mount"
        );
        let binary = env::current_exe()?.canonicalize()?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .context("cannot create private rendezvous")?;
        let listener = match UnixListener::bind(dir.join("socket")) {
            Ok(value) => value,
            Err(error) => {
                let _ = fs::remove_dir(&dir);
                return Err(error).context("cannot bind private rendezvous");
            }
        };
        let rendezvous = Self {
            dir,
            listener,
            binary,
            mount,
            deadline: Instant::now() + WAIT,
        };
        rendezvous.listener.set_nonblocking(true)?;
        Ok(rendezvous)
    }

    pub fn argv(&self, pending: &PendingLaunch) -> Result<[String; 3]> {
        ensure!(
            self.dir == directory(pending.reference())?,
            "rendezvous reference mismatch"
        );
        Ok([
            self.binary
                .to_str()
                .context("unsupported wrapper path")?
                .into(),
            MODE.into(),
            pending.reference().into(),
        ])
    }

    /// After an exact allocation has been durably recorded and Core recovery
    /// disabled, authenticate the connected wrapper from kernel credentials.
    /// Consuming `self` prevents retries, even before a grant is committed.
    pub fn release(
        self,
        pending: &PendingLaunch,
        store: &mut Store,
        desktop: &Desktop,
        terminal: &Terminal,
        recipe: FixtureRecipe,
    ) -> Result<()> {
        self.release_with(pending, store, terminal, recipe, || {
            desktop.terminal(&terminal.address)
        })
    }

    pub(super) fn release_with(
        self,
        pending: &PendingLaunch,
        store: &mut Store,
        terminal: &Terminal,
        recipe: FixtureRecipe,
        lookup: impl FnOnce() -> Result<Terminal>,
    ) -> Result<()> {
        recipe.validate()?;
        ensure!(
            recipe.cwd.parent() == Some(&self.mount),
            "fixture mount does not match the rendezvous"
        );
        let argv = self.argv(pending)?;
        ensure!(
            !terminal.keep && terminal.matches_wrapper(&recipe.cwd, &argv),
            "terminal is not the expected non-recovering wrapper"
        );
        let assignment = store
            .execution(pending.execution)?
            .context("wrapper assignment not found")?;
        ensure!(
            assignment.terminal_ref.as_deref() == Some(&terminal.address),
            "exact terminal is not recorded on the assignment"
        );
        let leader = process(terminal.pid)?;
        let mut candidate = loop {
            ensure!(
                Instant::now() < self.deadline,
                "wrapper did not authenticate before its deadline"
            );
            match self.listener.accept() {
                Ok((socket, _)) => {
                    if let Ok(pid) = local_peer(&socket)
                        && let Ok(peer) = process(pid)
                        && peer.binary == self.binary
                        && (pid == terminal.pid || peer.parent == terminal.pid)
                    {
                        break socket;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(20))
                }
                Err(error) => return Err(error).context("cannot accept the host wrapper"),
            }
        };
        let observed = lookup()?;
        ensure!(
            Instant::now() < self.deadline,
            "wrapper rendezvous expired during Core verification"
        );
        ensure!(
            observed.pid == terminal.pid
                && observed.created_ms == terminal.created_ms
                && !observed.keep
                && observed.matches_wrapper(&recipe.cwd, &argv)
                && process(terminal.pid)? == leader,
            "terminal changed before release"
        );
        candidate.set_write_timeout(Some(Duration::from_secs(2)))?;
        // Bound and serialize before consuming the grant. These bytes remain
        // only in host memory until the committed SQLite update succeeds.
        validate_prompt(&pending.prompt)?;
        let encoded = serde_json::to_vec(&Grant {
            recipe,
            prompt: (&pending.prompt[..]).into(),
        })?;
        ensure!(
            encoded.len() <= MAX_FRAME,
            "wrapper grant exceeds its size limit"
        );
        ensure!(
            pending.redeem(store, &argv[2])?.is_some(),
            "wrapper grant denied"
        );
        candidate
            .write_all(&(encoded.len() as u32).to_be_bytes())
            .context("wrapper reply failed")?;
        candidate
            .write_all(&encoded)
            .context("wrapper reply failed")?;
        Ok(())
    }
}

impl Drop for Rendezvous {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.dir.join("socket"));
        let _ = fs::remove_dir(&self.dir);
    }
}

/// Entry point for the same binary under Desktop. No argv contains a prompt.
pub fn run(reference: &str) -> Result<()> {
    ensure!(
        env::var_os("PI_ENABLE").is_none(),
        "inherited PI_ENABLE is not permitted"
    );
    let dir = directory(reference)?;
    let metadata = fs::symlink_metadata(&dir).context("no pending wrapper")?;
    // SAFETY: geteuid has no pointer or lifetime preconditions.
    let uid = unsafe { libc::geteuid() };
    ensure!(
        metadata.is_dir() && metadata.uid() == uid && metadata.mode() & 0o777 == 0o700,
        "untrusted wrapper rendezvous"
    );
    let mut socket =
        UnixStream::connect(dir.join("socket")).context("cannot reach wrapper coordinator")?;
    ensure!(
        process(local_peer(&socket)?)?.binary == env::current_exe()?.canonicalize()?,
        "untrusted wrapper coordinator"
    );
    socket.set_read_timeout(Some(WAIT))?;
    let mut size = [0; 4];
    socket.read_exact(&mut size).context("no wrapper grant")?;
    let size = u32::from_be_bytes(size) as usize;
    ensure!(
        (1..=MAX_FRAME).contains(&size),
        "invalid wrapper grant length"
    );
    let mut bytes = vec![0; size];
    socket
        .read_exact(&mut bytes)
        .context("incomplete wrapper grant")?;
    drop(socket);
    let grant: Grant<'_> =
        serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("malformed wrapper grant"))?;
    grant.recipe.validate()?;
    validate_prompt(&grant.prompt)?;
    ensure!(
        env::current_dir()?.canonicalize()? == grant.recipe.cwd,
        "Core started wrapper in the wrong directory"
    );
    ensure!(
        env::var_os("PI_ENABLE").is_none(),
        "inherited PI_ENABLE is not permitted"
    );

    let recipe = &grant.recipe;
    let mut command = Command::new(&recipe.pivm);
    command
        .current_dir(&recipe.cwd)
        .args(["--no-handoffs", "--approve"]);
    // Keep host/guest integration scoped to the observer and disallow native
    // resume metadata even though keep was disabled before releasing the prompt.
    command
        .env_remove("HERDR_ENV")
        .env_remove("HERDR_PANE_ID")
        .env_remove("HERDR_SOCKET_PATH");
    command.args([
        "--no-extensions",
        "--no-mcp",
        "--no-skills",
        "--no-prompt-templates",
        "--no-context-files",
        "--tools",
        "move_to_worktree,routine_result",
    ]);
    for path in &recipe.extensions {
        command.arg("-e").arg(path);
    }
    command.arg("--").arg(grant.prompt.as_ref());
    let _ = command.exec();
    anyhow::bail!("PiVM exec failed after wrapper redemption")
}

fn validate_prompt(prompt: &str) -> Result<()> {
    ensure!(
        !prompt.is_empty() && !prompt.contains('\0') && prompt.len() <= 32 * 1024,
        "unsupported wrapper prompt size or NUL"
    );
    Ok(())
}

pub(super) fn valid_reference(reference: &str) -> bool {
    reference.len() == 32
        && reference
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn directory(reference: &str) -> Result<PathBuf> {
    ensure!(valid_reference(reference), "invalid wrapper reference");
    Ok(Path::new("/private/tmp").join(format!("pr-{reference}")))
}

fn local_peer(socket: &UnixStream) -> Result<i32> {
    let fd = socket.as_raw_fd();
    let mut uid = 0;
    let mut gid = 0;
    let mut pid = 0i32;
    let mut len = size_of::<i32>() as libc::socklen_t;
    // SAFETY: all output pointers reference live storage of the documented
    // type and length; fd is held by the borrowed connected UnixStream.
    let valid = unsafe {
        libc::getpeereid(fd, &mut uid, &mut gid) == 0
            && uid == libc::geteuid()
            && libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut pid as *mut i32).cast(),
                &mut len,
            ) == 0
    };
    ensure!(
        valid && len as usize == size_of::<i32>() && pid > 1,
        "cannot authenticate local wrapper peer"
    );
    Ok(pid)
}

#[derive(PartialEq, Eq)]
struct Process {
    parent: i32,
    started: (u64, u64),
    binary: PathBuf,
}

pub(super) fn process_started(pid: i32) -> Result<(u64, u64)> {
    Ok(process(pid)?.started)
}

fn process(pid: i32) -> Result<Process> {
    use std::{ffi::CStr, os::unix::ffi::OsStrExt};
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = size_of::<libc::proc_bsdinfo>() as i32;
    let mut path = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: both calls receive live buffers with matching sizes and types;
    // info is read only after proc_pidinfo returns the full struct size.
    let (actual, path_len) = unsafe {
        (
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            ),
            libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32),
        )
    };
    ensure!(
        actual == size && path_len > 0,
        "host process identity no longer observable"
    );
    // SAFETY: proc_pidinfo wrote a full proc_bsdinfo.
    let info = unsafe { info.assume_init() };
    let path = CStr::from_bytes_until_nul(&path).context("invalid host executable path")?;
    let binary = Path::new(std::ffi::OsStr::from_bytes(path.to_bytes())).canonicalize()?;
    Ok(Process {
        parent: info.pbi_ppid as i32,
        started: (info.pbi_start_tvsec, info.pbi_start_tvusec),
        binary,
    })
}
