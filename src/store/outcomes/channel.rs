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
    dir: File,
    path: PathBuf,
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
    pub(super) fn create(mount: &Path, session: Option<&str>) -> Result<Self> {
        let root = mount_dir(mount)?;
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(|_| anyhow::anyhow!("channel entropy unavailable"))?;
        let token = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let name = format!("outcome-{token}");
        let c_name = CString::new(name.as_str())?;
        // Exclusive, private child of the verified mount. Never reuse a directory.
        if unsafe { libc::mkdirat(root.as_raw_fd(), c_name.as_ptr(), 0o700) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        let channel = Self::at(mount, &root, token)?;
        channel.write(
            ENTRY,
            include_bytes!("../../../extensions/outcomes/extension.ts"),
        )?;
        channel.write(
            "journal.mjs",
            include_bytes!("../../../extensions/outcomes/journal.mjs"),
        )?;
        channel.write(
            "arm.json",
            &serde_json::to_vec(&Arm {
                v: 1,
                execution: &channel.token,
                session,
            })?,
        )?;
        channel.dir.sync_all()?;
        Ok(channel)
    }

    pub(super) fn reopen(mount: &Path, token: String) -> Result<Self> {
        Self::at(mount, &mount_dir(mount)?, token)
    }

    fn at(mount: &Path, root: &File, token: String) -> Result<Self> {
        ensure!(
            token.len() == 32
                && token
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "invalid outcome channel identifier"
        );
        let name = format!("outcome-{token}");
        Ok(Self {
            dir: open_at(root, &name, libc::O_RDONLY | libc::O_DIRECTORY)?,
            token,
            path: mount.join(name),
        })
    }

    /// Pass only as an explicit Pi extension path; never install in discovery directories.
    pub fn extension(&self) -> PathBuf {
        self.path.join(ENTRY)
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

    pub(super) fn disarm(&self) -> Result<()> {
        match self.write("disarmed", &[]) {
            // Any entry with this name (including a symlink) means closed to the writer.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            result => result?,
        }
        self.dir.sync_all()?;
        Ok(())
    }

    fn read<T: DeserializeOwned>(&self, name: &str) -> Result<Option<T>> {
        let file = match open_at(&self.dir, name, libc::O_RDONLY) {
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

    fn write(&self, name: &str, data: &[u8]) -> io::Result<()> {
        let mut file = open_at(
            &self.dir,
            name,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        )?;
        file.write_all(data)?;
        file.sync_all()
    }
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
