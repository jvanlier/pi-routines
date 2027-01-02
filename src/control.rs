//! Owner-only host control. This socket is not part of the guest outcome protocol.

mod inspect;
mod operations;
pub use operations::{Offline, launch_agent, offline};
#[cfg(target_os = "macos")]
mod native;

pub(crate) use inspect::inspect;
#[cfg(target_os = "macos")]
pub use native::run_native;

use std::{
    env,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    sync::mpsc::{self, Sender},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    definition::validate_component,
    scheduler::{self, Event, Launcher, ManualOutcome},
    store::{Cancellation, Store},
};

const SOCKET: &str = "control.sock";
const DATABASE: &str = "routines.db";
const SIDECARS: [&str; 3] = ["-journal", "-wal", "-shm"];
const REQUEST_LIMIT: usize = 16 * 1024;
const REPLY_LIMIT: usize = 2 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(3);
const ACTION_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    List {},
    Status {},
    Pause {},
    History {
        routine: Option<String>,
    },
    Logs {
        execution: i64,
    },
    Deploy {
        alias: String,
        checkout: PathBuf,
    },
    Run {
        routine: String,
        at: Option<String>,
    },
    Open {
        execution: i64,
    },
    Cancel {
        execution: i64,
    },
    Resolve {
        execution: i64,
        confirm_absent: bool,
    },
}

pub enum Query {
    List,
    Status,
    History(Option<crate::definition::RoutineId>),
    Logs(i64),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reply {
    pub ok: bool,
    pub text: String,
}

pub fn state_dir() -> Result<PathBuf> {
    let path = if let Some(value) = env::var_os("PI_ROUTINES_STATE_DIR") {
        PathBuf::from(value)
    } else {
        PathBuf::from(env::var_os("HOME").context("HOME is not set")?)
            .join(".local/share/pi-routines")
    };
    ensure!(path.is_absolute(), "expected an absolute state directory");
    Ok(path)
}

fn owner_uid() -> libc::uid_t {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

#[cfg(not(target_os = "linux"))]
fn authenticate(stream: &UnixStream) -> Result<libc::uid_t> {
    let mut uid = 0;
    let mut gid = 0;
    // SAFETY: the connected Unix socket and both output pointers are valid.
    ensure!(
        unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } == 0
            && uid == owner_uid(),
        "control peer is not the daemon owner"
    );
    Ok(uid)
}

#[cfg(target_os = "linux")]
fn authenticate(stream: &UnixStream) -> Result<libc::uid_t> {
    let mut peer = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = std::mem::size_of_val(&peer) as libc::socklen_t;
    // SAFETY: stream owns a connected socket and both output buffers are valid.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut peer as *mut libc::ucred).cast(),
            &mut length,
        )
    };
    ensure!(
        result == 0 && length as usize == std::mem::size_of_val(&peer) && peer.uid == owner_uid(),
        "control peer is not the daemon owner"
    );
    Ok(peer.uid)
}

fn private_directory(path: &Path) -> Result<PathBuf> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir() && metadata.uid() == owner_uid() && metadata.mode() & 0o077 == 0,
        "state directory must be owned by this user, private, and not a symlink"
    );
    Ok(path.canonicalize()?)
}

fn private_file(path: &Path, metadata: &fs::Metadata) -> Result<()> {
    ensure!(
        metadata.is_file()
            && metadata.uid() == owner_uid()
            && metadata.mode() & 0o077 == 0
            && metadata.nlink() == 1,
        "expected a private owner-only regular file: {:?}",
        path.file_name()
    );
    Ok(())
}

fn read_frame<T: DeserializeOwned>(
    stream: &mut UnixStream,
    limit: usize,
    timeout: Duration,
) -> Result<T> {
    let deadline = Instant::now() + timeout;
    let mut frame = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), "control message timed out");
        stream.set_read_timeout(Some(remaining))?;
        let size = stream.read(&mut buffer)?;
        ensure!(
            size > 0,
            "control connection closed without a complete message"
        );
        let chunk = &buffer[..size];
        let end = chunk.iter().position(|&byte| byte == b'\n');
        let payload = &chunk[..end.unwrap_or(size)];
        ensure!(
            frame.len() + payload.len() <= limit,
            "control message too large"
        );
        frame.extend_from_slice(payload);
        if end.is_some() {
            return serde_json::from_slice(&frame).context("invalid control message");
        }
    }
}

fn write_frame(stream: &mut UnixStream, value: &impl Serialize, limit: usize) -> Result<()> {
    let mut frame = serde_json::to_vec(value)?;
    ensure!(frame.len() <= limit, "control message too large");
    frame.push(b'\n');
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    stream.write_all(&frame)?;
    Ok(())
}

pub fn request(state: &Path, request: &Request) -> Result<Reply> {
    let directory = private_directory(state)
        .context("daemon unavailable: cannot use the private state directory")?;
    let mut stream = UnixStream::connect(directory.join(SOCKET))
        .context("daemon unavailable: start pi-routines daemon for this state directory")?;
    authenticate(&stream)?;
    write_frame(&mut stream, request, REQUEST_LIMIT)
        .context("could not send the control request; check status before retrying")?;
    read_frame(&mut stream, REPLY_LIMIT, ACTION_TIMEOUT)
        .context("no usable daemon reply; action may have taken effect, check status or history before retrying")
}

pub struct Daemon {
    directory: PathBuf,
    database: PathBuf,
    _owner: File,
}

impl Daemon {
    pub fn open(path: &Path) -> Result<Self> {
        ensure!(path.is_absolute(), "expected an absolute state directory");
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == ErrorKind::NotFound => {
                fs::create_dir_all(path.parent().context("missing state directory parent")?)?;
                match DirBuilder::new().mode(0o700).create(path) {
                    Ok(()) => (),
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => (),
                    Err(error) => return Err(error.into()),
                }
            }
            Err(error) => return Err(error.into()),
            Ok(_) => (),
        }
        let directory = private_directory(path)?;
        let database = directory.join(DATABASE);
        let owner = Store::lock_scheduler_at(&database)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&database)?;
        private_file(&database, &file.metadata()?)?;
        check_sidecars(&database, true)?;
        Ok(Self {
            directory,
            database,
            _owner: owner,
        })
    }

    pub fn database(&self) -> &Path {
        &self.database
    }

    pub fn run(self, launcher: impl Launcher) -> Result<()> {
        let store = Store::open(&self.database)?;
        let (sender, events) = mpsc::channel();
        let socket = self.directory.join(SOCKET);
        match fs::symlink_metadata(&socket) {
            Ok(metadata) => {
                ensure!(
                    metadata.file_type().is_socket() && metadata.uid() == owner_uid(),
                    "refusing to replace an unexpected control socket entry"
                );
                match UnixStream::connect(&socket) {
                    Err(error) if error.kind() == ErrorKind::ConnectionRefused => {
                        fs::remove_file(&socket)?
                    }
                    _ => bail!("control socket already in use or not safe to replace"),
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        let listener = UnixListener::bind(&socket).context("bind private daemon control socket")?;
        let _cleanup = RemoveSocket(socket.clone());
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let (stop, watch_stop) = UnixStream::pair()?;
        let server = thread::Builder::new()
            .name("local-control".into())
            .spawn(move || serve_until_stopped(listener, watch_stop, sender))?;
        let result = scheduler::run_locked(store, launcher, events);
        drop(stop); // Wake the listener even if the socket pathname no longer exists.
        let server_result = server
            .join()
            .map_err(|_| anyhow::anyhow!("control server panicked"))?;
        result.and(server_result)
    }
}

fn check_sidecars(database: &Path, allow_private: bool) -> Result<()> {
    for suffix in SIDECARS {
        let mut path = database.as_os_str().to_os_string();
        path.push(suffix);
        let path = PathBuf::from(path);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if allow_private => private_file(&path, &metadata)?,
            Ok(_) => bail!("expected a standalone SQLite snapshot without sidecars"),
            Err(error) if error.kind() == ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

struct RemoveSocket(PathBuf);

impl Drop for RemoveSocket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn serve_until_stopped(
    listener: UnixListener,
    stop: UnixStream,
    sender: Sender<Event>,
) -> Result<()> {
    let mut readiness = [
        libc::pollfd {
            fd: stop.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        // SAFETY: both descriptors and the array remain live for the call.
        if unsafe { libc::poll(readiness.as_mut_ptr(), readiness.len() as libc::nfds_t, -1) } < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(error).context("wait for daemon control connection");
        }
        if readiness[0].revents != 0 {
            return Ok(());
        }
        ensure!(
            readiness[1].revents == libc::POLLIN,
            "daemon control listener unavailable"
        );
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_nonblocking(false)?;
                serve(&mut stream, &sender);
            }
            Err(error)
                if matches!(error.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {}
            Err(error) => return Err(error).context("accept daemon control connection"),
        }
    }
}

fn serve(stream: &mut UnixStream, sender: &Sender<Event>) {
    let Ok(uid) = authenticate(stream) else {
        return;
    };
    let result = read_frame(stream, REQUEST_LIMIT, IO_TIMEOUT)
        .and_then(|request| dispatch(request, uid, sender));
    let mut reply = match result {
        Ok(reply) => reply,
        Err(error) => Reply {
            ok: false,
            text: format!("{error:#}"),
        },
    };
    if reply.text.len() > REPLY_LIMIT / 6 {
        reply = Reply {
            ok: false,
            text:
                "control result exceeds the display limit; check state before repeating an action"
                    .into(),
        };
    }
    // A disconnect never cancels or retries a request already handed to the scheduler.
    let _ = write_frame(stream, &reply, REPLY_LIMIT);
}

fn ask<T>(sender: &Sender<Event>, event: impl FnOnce(Sender<Result<T>>) -> Event) -> Result<T> {
    let (reply, result) = mpsc::channel();
    sender.send(event(reply)).context("scheduler unavailable")?;
    result
        .recv()
        .context("scheduler stopped before reporting a result; check history before retrying")?
}

fn dispatch(request: Request, uid: libc::uid_t, sender: &Sender<Event>) -> Result<Reply> {
    let inspect = |query| ask(sender, |reply| Event::Inspect { query, reply });
    let mut ok = true;
    let text = match request {
        Request::List {} => inspect(Query::List)?,
        Request::Status {} => inspect(Query::Status)?,
        Request::Pause {} => {
            ask(sender, |reply| Event::Pause { reply })?;
            "Launches paused durably; existing assignments may still be running".into()
        }
        Request::History { routine } => {
            inspect(Query::History(routine.map(|id| id.parse()).transpose()?))?
        }
        Request::Logs { execution } => inspect(Query::Logs(positive(execution)?))?,
        Request::Deploy { alias, checkout } => {
            validate_component("source alias", &alias)?;
            ensure!(
                checkout.is_absolute(),
                "deploy expects an absolute checkout path"
            );
            let event_alias = alias.clone();
            let deployment = ask(sender, |reply| Event::Deploy {
                alias: event_alias,
                checkout,
                reply,
            })?;
            let mut output = format!("{alias} revision {}", deployment.revision);
            for (label, names) in [
                ("added", deployment.changes.added),
                ("changed", deployment.changes.changed),
                ("removed", deployment.changes.removed),
            ] {
                output.push_str(&format!("\n{label}:"));
                if names.is_empty() {
                    output.push_str(" none");
                }
                for name in names {
                    output.push_str(&format!(" {alias}:{name}"));
                }
            }
            output
        }
        Request::Run { routine, at } => {
            let id = routine.parse()?;
            match ask(sender, |reply| Event::Manual { id, at, reply })? {
                ManualOutcome::HandedOff(id) => {
                    format!("Execution {id}: accepted for launch, intake not confirmed")
                }
                ManualOutcome::Blocked(id) => {
                    ok = false;
                    format!("Blocked by execution {id}: active or unresolved")
                }
                ManualOutcome::Failed(id) => {
                    ok = false;
                    format!("Execution {id}: did not start; see logs {id}")
                }
                ManualOutcome::Unresolved(id) => {
                    ok = false;
                    format!("Execution {id}: launch unresolved; see logs {id}")
                }
            }
        }
        Request::Open { execution } => {
            positive(execution)?;
            ask(sender, |reply| Event::Open { execution, reply })?;
            format!("Execution {execution}: focused existing Desktop terminal")
        }
        Request::Cancel { execution } => {
            positive(execution)?;
            let state = match ask(sender, |reply| Event::Cancel { execution, reply })? {
                Cancellation::Confirmed => "cancellation confirmed".into(),
                Cancellation::Stopping => {
                    "stop requested, not yet confirmed; check status or history".into()
                }
                Cancellation::Unresolved => {
                    ok = false;
                    "stop unconfirmed; remains unresolved".into()
                }
                Cancellation::AlreadyFinished(status) => {
                    format!("already finished ({status:?}); no stop sent")
                }
            };
            format!("Execution {execution}: {state}")
        }
        Request::Resolve {
            execution,
            confirm_absent,
        } => {
            positive(execution)?;
            ask(sender, |reply| Event::Resolve {
                execution,
                actor: format!("uid:{uid}"),
                independent_verification: confirm_absent
                    .then(|| "original assignment independently verified inactive".into()),
                reply,
            })?;
            format!("Execution {execution}: resolution recorded; nothing rerun")
        }
    };
    Ok(Reply { ok, text })
}

fn positive(execution: i64) -> Result<i64> {
    ensure!(execution > 0, "expected a positive execution ID");
    Ok(execution)
}
