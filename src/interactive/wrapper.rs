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
    PendingLaunch, Selectors,
    desktop::{Desktop, Terminal},
    runner::RepositoryApproval,
};
use crate::store::Store;

const MAX_FRAME: usize = 96 * 1024;
const WAIT: Duration = Duration::from_secs(30);
pub const MODE: &str = "__desktop-wrapper";

/// Restricted disposable recipe, separate from the owner-approved repo policy.
#[cfg(any(feature = "desktop-fixtures", test))]
pub struct FixtureRecipe {
    pub cwd: PathBuf,
    pub pivm: PathBuf,
    pub extensions: Vec<PathBuf>,
    pub selectors: Selectors,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Recipe {
    pub(super) cwd: PathBuf,
    pub(super) pivm: PathBuf,
    pub(super) extensions: Vec<PathBuf>,
    pub(super) selectors: Selectors,
    pub(super) repo_approval: Option<RepositoryApproval>,
    pub(super) fixture: bool,
    pub(super) fixture_home: Option<PathBuf>,
    pub(super) expected_home: Option<PathBuf>,
}

impl Recipe {
    fn validate(&self) -> Result<()> {
        self.selectors.validate()?;
        ensure!(
            self.cwd.canonicalize().ok().as_ref() == Some(&self.cwd) && self.cwd.is_dir(),
            "wrapper cwd is no longer canonical"
        );
        if self.repo_approval.is_some() {
            let home = self
                .expected_home
                .as_ref()
                .context("missing verified approval home")?;
            ensure!(
                !self.fixture && home.is_dir() && home.canonicalize()?.as_path() == home,
                "repository approval needs a verified home and no fixture overrides"
            );
        }
        if self.fixture {
            ensure!(
                cfg!(any(feature = "desktop-fixtures", test)),
                "fixture approval is not available in this build"
            );
            self.validate_fixture()?;
            let home = self
                .fixture_home
                .as_ref()
                .context("missing verified fixture home")?;
            ensure!(
                home.is_dir() && home.canonicalize().ok().as_ref() == Some(home),
                "fixture home is not canonical"
            );
        } else {
            ensure!(
                self.fixture_home.is_none(),
                "unexpected production home override"
            );
        }
        if self.expected_home.is_some() && self.repo_approval.is_none() {
            ensure!(
                cfg!(feature = "desktop-fixtures")
                    && !self.fixture
                    && self.expected_home.as_deref()
                        == Some(Path::new("/Users/pi-routines-fixture")),
                "invalid isolated native-trust home"
            );
            self.validate_fixture()?;
        }
        ensure!(
            self.pivm.file_name().is_some_and(|name| name == "pivm")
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

    fn validate_fixture(&self) -> Result<()> {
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
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant<'a> {
    recipe: Recipe,
    prompt: std::borrow::Cow<'a, str>,
}

pub struct Rendezvous {
    dir: PathBuf,
    listener: UnixListener,
    binary: PathBuf,
    cwd: PathBuf,
    encoded: Vec<u8>,
    deadline: Instant,
}

impl Rendezvous {
    /// The fixture operator supplies verified covers for every guest mount.
    #[cfg(any(feature = "desktop-fixtures", test))]
    pub fn fixture(
        pending: &PendingLaunch,
        mounts: &[PathBuf],
        fixture: FixtureRecipe,
    ) -> Result<Self> {
        Self::bind(
            pending,
            mounts,
            Recipe {
                cwd: fixture.cwd,
                pivm: fixture.pivm,
                extensions: fixture.extensions,
                selectors: fixture.selectors,
                repo_approval: None,
                fixture: true,
                expected_home: None,
                fixture_home: Some(
                    PathBuf::from(env::var_os("HOME").context("missing fixture home")?)
                        .canonicalize()?,
                ),
            },
        )
    }

    pub(super) fn bind(
        pending: &PendingLaunch,
        mounts: &[PathBuf],
        recipe: Recipe,
    ) -> Result<Self> {
        recipe.validate()?;
        validate_prompt(&pending.prompt).map_err(anyhow::Error::msg)?;
        let dir = directory(pending.reference())?;
        ensure!(
            !mounts.is_empty(),
            "verified guest mount coverage is missing"
        );
        for mount in mounts {
            super::runner::check_planned_path(mount)?;
            ensure!(
                !dir.starts_with(mount) && !mount.starts_with(&dir),
                "host rendezvous would be in a guest mount"
            );
        }
        let cwd = recipe.cwd.clone();
        // Bound the encoded payload before creating a terminal, not after open.
        let encoded = serde_json::to_vec(&Grant {
            recipe,
            prompt: (&pending.prompt[..]).into(),
        })?;
        ensure!(
            encoded.len() <= MAX_FRAME,
            "wrapper grant exceeds its size limit"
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
            cwd,
            encoded,
            deadline: Instant::now() + WAIT,
        };
        rendezvous.listener.set_nonblocking(true)?;
        Ok(rendezvous)
    }

    pub fn argv(&self, pending: &PendingLaunch) -> Result<[String; 3]> {
        ensure!(Instant::now() < self.deadline, "wrapper rendezvous expired");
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
    ) -> Result<WrapperProcess> {
        self.release_with(pending, store, terminal, || {
            desktop.terminal(&terminal.address)
        })
    }

    pub(super) fn release_with(
        self,
        pending: &PendingLaunch,
        store: &mut Store,
        terminal: &Terminal,
        lookup: impl FnOnce() -> Result<Terminal>,
    ) -> Result<WrapperProcess> {
        let argv = self.argv(pending)?;
        ensure!(
            !terminal.keep && terminal.matches_wrapper(&self.cwd, &argv),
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
        let (mut candidate, pid, peer_at_connect) = loop {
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
                        break (socket, pid, peer);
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
                && observed.matches_wrapper(&self.cwd, &argv)
                && process(terminal.pid)? == leader,
            "terminal changed before release"
        );
        ensure!(
            process(pid)? == peer_at_connect && process_cwd(pid)? == self.cwd,
            "wrapper peer changed or started in the wrong directory"
        );
        prepare_reply(&candidate)?;
        store.record_next(
            pending.execution,
            super::runner::now(),
            crate::store::EventKind::Process(&format!(
                "wrapper:{pid}:{}:{}",
                peer_at_connect.started.0, peer_at_connect.started.1
            )),
            "original host PiVM launcher",
        )?;
        ensure!(
            pending
                .redeem(store, &argv[2], &terminal.address)?
                .is_some(),
            "wrapper grant denied"
        );
        write_reply(&mut candidate, &self.encoded)?;
        Ok(WrapperProcess {
            pid,
            started: peer_at_connect.started,
        })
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
    validate_prompt(&grant.prompt).map_err(anyhow::Error::msg)?;
    ensure!(
        env::current_dir()?.canonicalize()? == grant.recipe.cwd,
        "Core started wrapper in the wrong directory"
    );
    ensure!(
        env::var_os("PI_ENABLE").is_none(),
        "inherited PI_ENABLE is not permitted"
    );

    let recipe = &grant.recipe;
    if let Some(home) = &recipe.expected_home {
        ensure!(
            env::var_os("HOME").is_some_and(|actual| Path::new(&actual) == home),
            "Core wrapper HOME differs from the verified PiVM setup"
        );
    }
    if let Some(approval) = &recipe.repo_approval {
        approval.verify(&recipe.cwd)?;
    }
    let mut command = Command::new(&recipe.pivm);
    command.current_dir(&recipe.cwd).args(recipe.options());
    if recipe.fixture_home.is_some() || recipe.expected_home.is_some() {
        // Match the verified Git mount root, not overrides injected by Core.
        for (key, _) in env::vars_os() {
            if key.as_encoded_bytes().starts_with(b"GIT_") {
                command.env_remove(key);
            }
        }
        command
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
    }
    if let Some(home) = &recipe.fixture_home {
        command.env("HOME", home);
    }
    // Keep host/guest integration scoped to the observer and disallow native
    // resume metadata even though keep was disabled before releasing the prompt.
    command
        .env_remove("HERDR_ENV")
        .env_remove("HERDR_PANE_ID")
        .env_remove("HERDR_SOCKET_PATH");
    for path in &recipe.extensions {
        command.arg("-e").arg(path);
    }
    command.arg("--").arg(grant.prompt.as_ref());
    let _ = command.exec();
    anyhow::bail!("PiVM exec failed after wrapper redemption")
}

impl Recipe {
    pub(super) fn options(&self) -> Vec<String> {
        let mut args = vec!["--no-handoffs".into()];
        if self.fixture || self.repo_approval.is_some() {
            args.push("--approve".into());
        }
        if self.fixture {
            args.extend(
                [
                    "--no-extensions",
                    "--no-mcp",
                    "--no-skills",
                    "--no-prompt-templates",
                    "--no-context-files",
                    "--tools",
                    "move_to_worktree,routine_result",
                ]
                .map(str::to_owned),
            );
        }
        if let Some(slot) = &self.selectors.slot {
            args.extend(["--slot".into(), slot.clone()]);
        }
        if let Some(enable) = self.selectors.enable_value() {
            args.extend(["--enable".into(), enable]);
        }
        args
    }
}

fn prepare_reply(socket: &UnixStream) -> Result<()> {
    // macOS may inherit O_NONBLOCK from the listener on accept. A timeout
    // alone does not make a nonblocking socket wait for a delayed reader.
    socket.set_nonblocking(false)?;
    socket.set_write_timeout(Some(Duration::from_secs(2)))?;
    Ok(())
}

fn write_reply(socket: &mut UnixStream, encoded: &[u8]) -> Result<()> {
    socket
        .write_all(&(encoded.len() as u32).to_be_bytes())
        .context("wrapper reply failed")?;
    socket.write_all(encoded).context("wrapper reply failed")
}

pub struct WrapperProcess {
    pub(crate) pid: i32,
    pub(crate) started: (u64, u64),
}

impl WrapperProcess {
    pub(crate) fn verify_original(&self) -> Result<()> {
        verify_process(self.pid, self.started)
    }
}

fn process_cwd(pid: i32) -> Result<PathBuf> {
    use std::{ffi::CStr, os::unix::ffi::OsStrExt};
    let mut info = std::mem::MaybeUninit::<libc::proc_vnodepathinfo>::uninit();
    let len = size_of::<libc::proc_vnodepathinfo>() as i32;
    // SAFETY: proc_pidinfo receives a writable buffer of the requested size.
    let actual = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            info.as_mut_ptr().cast(),
            len,
        )
    };
    ensure!(actual == len, "cannot verify wrapper cwd");
    // SAFETY: the kernel filled the entire struct.
    let info = unsafe { info.assume_init() };
    let bytes: Vec<u8> = info
        .pvi_cdir
        .vip_path
        .into_iter()
        .flatten()
        .map(|byte| byte as u8)
        .collect();
    let cwd = CStr::from_bytes_until_nul(&bytes).context("invalid wrapper cwd")?;
    let cwd = Path::new(std::ffi::OsStr::from_bytes(cwd.to_bytes()));
    ensure!(cwd.is_absolute(), "wrapper cwd is not absolute");
    Ok(cwd.canonicalize()?)
}

pub(super) fn validate_prompt(prompt: &str) -> std::result::Result<(), &'static str> {
    // Pi interprets a positional argument starting with '@' as a file, even after '--'.
    if prompt.starts_with('@') {
        return Err(
            "Pi treats a prompt starting with @ as a file; edit the routine so its rendered prompt does not begin with @",
        );
    }
    if prompt.is_empty() || prompt.contains('\0') || prompt.len() > 32 * 1024 {
        return Err("rendered prompt must be nonempty, NUL-free and at most 32 KiB");
    }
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

pub(super) fn local_peer(socket: &UnixStream) -> Result<i32> {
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
        "cannot authenticate local Unix peer"
    );
    Ok(pid)
}

#[derive(PartialEq, Eq)]
struct Process {
    uid: libc::uid_t,
    parent: i32,
    started: (u64, u64),
    binary: PathBuf,
}

pub(super) fn process_started(pid: i32) -> Result<(u64, u64)> {
    match process(pid) {
        Ok(process) => Ok(process.started),
        Err(error) => {
            // SAFETY: signal 0 does not signal or otherwise mutate the exact PID.
            if unsafe { libc::kill(pid, 0) } < 0
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                return Err(super::ObservationLoss::Identity.into());
            }
            Err(error)
        }
    }
}

pub(super) fn owned_process_started(pid: i32, binary: &Path) -> Result<(u64, u64)> {
    let process = process(pid)?;
    // SAFETY: geteuid has no preconditions.
    ensure!(
        process.uid == unsafe { libc::geteuid() } && process.binary == binary,
        "Desktop GUI registration does not match the current user's executable"
    );
    Ok(process.started)
}

pub(super) fn verify_process(pid: i32, started: (u64, u64)) -> Result<()> {
    if process_started(pid)? != started {
        return Err(super::ObservationLoss::Identity.into());
    }
    Ok(())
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
        uid: info.pbi_uid,
        parent: info.pbi_ppid as i32,
        started: (info.pbi_start_tvsec, info.pbi_start_tvusec),
        binary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_reader_receives_a_large_frame_from_an_inherited_nonblocking_socket() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("listener");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut reader = UnixStream::connect(&path).unwrap();
        reader
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let (mut accepted, _) = listener.accept().unwrap();
        accepted.set_nonblocking(true).unwrap(); // Model Apple accept inheritance even on other kernels.
        let small: libc::c_int = 4096;
        // SAFETY: accepted owns the fd and small is a live integer option value.
        let code = unsafe {
            libc::setsockopt(
                accepted.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&small as *const libc::c_int).cast(),
                size_of_val(&small) as libc::socklen_t,
            )
        };
        assert_eq!(code, 0);
        let payload = vec![b'x'; MAX_FRAME - 1];
        prepare_reply(&accepted).unwrap();
        thread::scope(|scope| {
            let receiver = scope.spawn(|| {
                thread::sleep(Duration::from_millis(100));
                let mut header = [0; 4];
                reader.read_exact(&mut header).unwrap();
                let mut data = vec![0; u32::from_be_bytes(header) as usize];
                reader.read_exact(&mut data).unwrap();
                data
            });
            write_reply(&mut accepted, &payload).unwrap();
            assert_eq!(receiver.join().unwrap(), payload);
        });
    }

    #[test]
    fn mount_overlap_and_escaped_frame_bound_fail_before_binding() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().canonicalize().unwrap();
        let pivm = cwd.join("pivm");
        fs::write(&pivm, "not an executable").unwrap();
        let recipe = || Recipe {
            cwd: cwd.clone(),
            pivm: pivm.clone(),
            extensions: vec![],
            selectors: Selectors::default(),
            repo_approval: None,
            fixture: false,
            fixture_home: None,
            expected_home: None,
        };
        let mut pending = PendingLaunch {
            execution: 1,
            reference: "31".repeat(16),
            digest: "synthetic".into(),
            prompt: "synthetic".into(),
        };
        assert_eq!(
            Rendezvous::bind(&pending, &[PathBuf::from("/private/tmp")], recipe())
                .err()
                .unwrap()
                .to_string(),
            "host rendezvous would be in a guest mount"
        );
        pending.prompt = "\x01".repeat(32 * 1024);
        assert_eq!(
            Rendezvous::bind(&pending, std::slice::from_ref(&cwd), recipe())
                .err()
                .unwrap()
                .to_string(),
            "wrapper grant exceeds its size limit"
        );
        assert!(!directory(pending.reference()).unwrap().exists());
    }

    #[test]
    fn production_options_forward_selectors_once_without_deciding_trust() {
        let mut recipe = Recipe {
            cwd: PathBuf::new(),
            pivm: PathBuf::new(),
            extensions: vec![],
            selectors: Selectors::default(),
            repo_approval: None,
            fixture: false,
            fixture_home: None,
            expected_home: None,
        };
        assert_eq!(recipe.options(), ["--no-handoffs"]);
        recipe.selectors.enable = Some(vec!["none".into()]);
        assert_eq!(recipe.options(), ["--no-handoffs", "--enable", "none"]);
        recipe.selectors.slot = Some("strong".into());
        recipe.selectors.enable = Some(vec!["subagents".into(), "web".into(), "browser".into()]);
        assert_eq!(
            recipe.options(),
            [
                "--no-handoffs",
                "--slot",
                "strong",
                "--enable",
                "web,browser,subagents"
            ]
        );
        // A decoded grant cannot bypass the same selector validation as preflight.
        recipe.selectors.slot = Some("--approve".into());
        assert!(
            recipe
                .validate()
                .unwrap_err()
                .to_string()
                .starts_with("slot:")
        );
        assert_eq!(
            process_cwd(std::process::id() as i32).unwrap(),
            env::current_dir().unwrap().canonicalize().unwrap()
        );
    }
}
