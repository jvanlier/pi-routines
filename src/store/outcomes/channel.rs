use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub(super) const TURNS: u32 = 64;
const LIMIT: u64 = 512;
const OPEN: i32 = libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
const ENTRY: &str = "extension.ts";

/// The mount root must already have been verified by the launcher and its path
/// ancestors must be host-controlled. Pin both directories; all record I/O is
/// relative to the pinned channel, never a path taken from a guest message.
pub struct Channel {
    pub(super) token: String,
    pub(super) loader: String,
    dir: File,
    root: File,
    pub(super) mount: PathBuf,
}

#[derive(Serialize)]
struct Arm<'a> {
    v: u8,
    execution: &'a str,
    session: Option<&'a str>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ready {
    v: u8,
    execution: String,
    session: String,
}

#[cfg(target_os = "macos")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HeadlessIdentity {
    pub session: String,
    pub pid: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Report {
    NoResult,
    Success,
    Failure,
    NeedsAttention,
    Invalid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Seal {
    v: u8,
    execution: String,
    turn: u32,
    result: Report,
}

impl Channel {
    pub(super) fn create(mount: &Path) -> Result<Self> {
        let loader = new_token()?;
        let root = create_dir(&mount_dir(mount)?, &format!("outcome-{loader}"))?;
        write(
            &root,
            ENTRY,
            include_bytes!("../../../extensions/outcomes/extension.ts"),
        )?;
        write(
            &root,
            "journal.mjs",
            include_bytes!("../../../extensions/outcomes/journal.mjs"),
        )?;
        let channel = Self::prepare(mount, loader, root, None)?;
        channel.publish()?;
        Ok(channel)
    }

    pub(super) fn replacement(&self, session: &str) -> Result<Self> {
        Self::prepare(
            &self.mount,
            self.loader.clone(),
            self.root.try_clone()?,
            Some(session),
        )
    }

    fn prepare(mount: &Path, loader: String, root: File, session: Option<&str>) -> Result<Self> {
        let token = new_token()?;
        let dir = create_dir(&root, &format!("binding-{token}"))?;
        write(
            &dir,
            "arm.json",
            &serde_json::to_vec(&Arm {
                v: 1,
                execution: &token,
                session,
            })?,
        )?;
        dir.sync_all()?;
        root.sync_all()?;
        Ok(Self {
            token,
            loader,
            dir,
            root,
            mount: mount.to_owned(),
        })
    }

    pub(super) fn reopen(mount: &Path, loader: String, token: String) -> Result<Self> {
        ensure!(
            valid_token(&loader) && valid_token(&token),
            "invalid outcome channel identifier"
        );
        let root = open_at(
            &mount_dir(mount)?,
            &format!("outcome-{loader}"),
            libc::O_RDONLY | libc::O_DIRECTORY,
        )?;
        let dir = open_at(
            &root,
            &format!("binding-{token}"),
            libc::O_RDONLY | libc::O_DIRECTORY,
        )?;
        Ok(Self {
            token,
            loader,
            root,
            dir,
            mount: mount.to_owned(),
        })
    }

    // Republish only the binding selected by private SQLite, never follow a
    // selector provided by the guest. The Pi runtime reads it only on startup.
    pub(super) fn publish(&self) -> Result<()> {
        let staging = CString::new(format!("select-{}", new_token()?))?;
        write(&self.root, staging.to_str()?, self.token.as_bytes())?;
        let fd = self.root.as_raw_fd();
        if unsafe { libc::renameat(fd, staging.as_ptr(), fd, c"current".as_ptr()) } != 0 {
            let error = io::Error::last_os_error();
            unsafe { libc::unlinkat(fd, staging.as_ptr(), 0) };
            return Err(error.into());
        }
        self.root.sync_all()?;
        Ok(())
    }

    /// Stable across handoffs; pass only as an explicit Pi extension path.
    pub fn extension(&self) -> PathBuf {
        self.mount
            .join(format!("outcome-{}", self.loader))
            .join(ENTRY)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn headless_extension(&self) -> Result<PathBuf> {
        write(
            &self.root,
            "headless.ts",
            include_bytes!("../../../extensions/outcomes/headless.ts"),
        )?;
        Ok(self.extension().with_file_name("headless.ts"))
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn headless_identity(&self) -> Result<Option<HeadlessIdentity>> {
        match open_at(&self.root, "headless-fault", libc::O_RDONLY) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            _ => anyhow::bail!("headless runtime changed"),
        }
        Self::read_from(&self.root, "headless-ready.json")
    }

    pub(super) fn ready(&self, session: &str) -> Result<()> {
        let ready: Ready = self
            .read("ready.json")?
            .ok_or_else(|| anyhow::anyhow!("outcome writer is not ready"))?;
        ensure!(
            ready.v == 1 && ready.execution == self.token && ready.session == session,
            "outcome writer identity mismatch"
        );
        Ok(())
    }

    pub(super) fn report(&self, turn: u32) -> Result<Option<Report>> {
        self.turn_record("report", turn)
    }

    // A user response can race the writer. Existence establishes that the
    // report started; only a subsequent tool/turn boundary may read its payload.
    pub(super) fn report_started(&self, turn: u32) -> Result<bool> {
        match open_at(&self.dir, &format!("report-{turn}.json"), libc::O_RDONLY) {
            Ok(file) => {
                ensure!(file.metadata()?.is_file(), "not a regular outcome report");
                Ok(true)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    pub(super) fn seal(&self, turn: u32) -> Result<Option<Report>> {
        self.turn_record("turn", turn)
    }

    fn turn_record(&self, prefix: &str, turn: u32) -> Result<Option<Report>> {
        let Some(seal) = self.read::<Seal>(&format!("{prefix}-{turn}.json"))? else {
            return Ok(None);
        };
        ensure!(
            seal.v == 1 && seal.execution == self.token && seal.turn == turn,
            "outcome turn identity mismatch"
        );
        Ok(Some(seal.result))
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn observer_directory(&self) -> io::Result<File> {
        open_at(&self.root, "observe", libc::O_RDONLY | libc::O_DIRECTORY)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn acknowledge_replacement(&self, observer: &File, sequence: u32) -> io::Result<()> {
        // Publish the exact binding with the one-use acknowledgement. A guest
        // that saw the old `current` inode can miss its rename across the mount.
        write(
            observer,
            &format!("replacement-{sequence}"),
            self.token.as_bytes(),
        )
    }

    pub(crate) fn disarm(&self) -> Result<()> {
        match write(&self.dir, "disarmed", &[]) {
            // Any entry with this name (including a symlink) means closed to the writer.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            result => result?,
        }
        self.dir.sync_all()?;
        Ok(())
    }

    fn read<T: DeserializeOwned>(&self, name: &str) -> Result<Option<T>> {
        Self::read_from(&self.dir, name)
    }

    fn read_from<T: DeserializeOwned>(dir: &File, name: &str) -> Result<Option<T>> {
        let file = match open_at(dir, name, libc::O_RDONLY) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        ensure!(file.metadata()?.is_file(), "not a regular outcome record");
        let mut bytes = Vec::new();
        file.take(LIMIT + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= LIMIT && bytes.last() == Some(&b'\n'),
            "invalid outcome record length"
        );
        // Don't expose parser errors: unknown keys can contain arbitrary guest text.
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| anyhow::anyhow!("invalid outcome record"))
    }
}

fn write(dir: &File, name: &str, data: &[u8]) -> io::Result<()> {
    let mut file = open_at(dir, name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)?;
    file.write_all(data)?;
    file.sync_all()
}

fn new_token() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| anyhow::anyhow!("channel entropy unavailable"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn valid_token(token: &str) -> bool {
    token.len() == 32
        && token
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn create_dir(parent: &File, name: &str) -> Result<File> {
    let c_name = CString::new(name)?;
    if unsafe { libc::mkdirat(parent.as_raw_fd(), c_name.as_ptr(), 0o700) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let dir = open_at(parent, name, libc::O_RDONLY | libc::O_DIRECTORY)?;
    parent.sync_all()?;
    Ok(dir)
}

fn mount_dir(path: &Path) -> Result<File> {
    ensure!(
        path.is_absolute(),
        "expected a verified absolute mount root"
    );
    Ok(OpenOptions::new()
        .read(true)
        .custom_flags(OPEN | libc::O_DIRECTORY)
        .open(path)?)
}

fn open_at(dir: &File, name: &str, flags: i32) -> io::Result<File> {
    let name = CString::new(name)?;
    // These are fixed basenames or names made from a validated channel ID/turn.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags | OPEN,
            0o600 as libc::c_int,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}
