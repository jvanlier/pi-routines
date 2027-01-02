use std::{
    env,
    fs::{self, File, OpenOptions},
    io::ErrorKind,
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
        net::SocketAddr,
    },
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};

use super::{
    DATABASE, Query, SOCKET, check_sidecars, inspect, owner_uid, private_directory, private_file,
};
use crate::store::{Store, maintenance::Mode};

const DAEMON_LOG: &str = "launchd.stderr.log";
const LOCK: &str = "routines.db.scheduler-lock";

pub enum Offline<'a> {
    Inspect,
    Pause,
    Resume,
    Cleanup { apply: bool },
    Backup(&'a Path),
    Restore(&'a Path),
}

pub fn offline(state: &Path, action: Offline<'_>, now: DateTime<Utc>) -> Result<String> {
    let state = private_directory(state)?;
    let database = state.join(DATABASE);
    let _lock = Store::lock_scheduler_at(&database)?;
    if let Offline::Restore(snapshot) = action {
        for entry in fs::read_dir(&state)? {
            ensure!(
                entry?.file_name() == LOCK,
                "restore needs a fresh private state directory"
            );
        }
        let snapshot = private_parent(snapshot)?
            .join(snapshot.file_name().context("missing backup filename")?);
        private_file(&snapshot, &fs::symlink_metadata(&snapshot)?)?;
        check_sidecars(&snapshot, false)?;
        let staged = SnapshotFile::new(&state)?;
        Store::restore_into(&snapshot, &staged.0)?;
        staged.publish(&database)?;
        return Ok("Restored and checked SQLite in quarantine; scheduling is disabled".into());
    }

    private_file(&database, &fs::symlink_metadata(&database)?)?;
    check_sidecars(&database, true)?;
    let (mut store, legacy_backup) =
        Store::open_for_maintenance(&database, matches!(action, Offline::Backup(_)))?;
    if let Offline::Inspect = action {
        let status = inspect(&store, Query::Status, now)?;
        let deployments = inspect(&store, Query::List, now)?;
        return Ok(format!("{status}{deployments}"));
    }
    if let Offline::Pause = action {
        if store.mode()? != Mode::Paused {
            store.set_mode(Mode::Running, Mode::Paused)?;
        }
        return Ok("Launches paused durably while the daemon is stopped".into());
    }
    ensure!(
        legacy_backup || store.mode()? == Mode::Paused,
        "operation requires the original ledger paused and the daemon stopped"
    );
    match action {
        Offline::Resume => {
            store.require_no_headless()?;
            store.set_mode(Mode::Paused, Mode::Running)?;
            Ok("Launches unpaused; next daemon startup reconciles the original ledger before scheduling".into())
        }
        Offline::Cleanup { apply } => {
            let log = state.join(DAEMON_LOG);
            let expired_log = match fs::symlink_metadata(&log) {
                Ok(metadata) => {
                    private_file(&log, &metadata)?;
                    let cutoff = SystemTime::from(now) - Duration::from_secs(30 * 24 * 60 * 60);
                    metadata.modified()? < cutoff
                }
                Err(error) if error.kind() == ErrorKind::NotFound => false,
                Err(error) => return Err(error.into()),
            };
            let cleanup = store.cleanup(now.timestamp(), apply)?;
            if apply && expired_log {
                fs::remove_file(&log)
                    .context("ledger cleanup committed; could not remove expired launchd stderr")?;
            }
            let action = if apply { "Removed" } else { "Would remove" };
            Ok(format!(
                "{action}: {} history rows (with dependent records), {} additional operational events, {} launchd stderr files",
                cleanup.executions,
                cleanup.events,
                usize::from(expired_log)
            ))
        }
        Offline::Backup(output) => {
            store.require_no_headless()?;
            let parent = private_parent(output)?;
            ensure!(
                !parent.starts_with(&state) && !state.starts_with(&parent),
                "backup directory must be separate from daemon state"
            );
            let output = parent.join(output.file_name().context("missing backup filename")?);
            let staged = SnapshotFile::new(&parent)?;
            store.backup_into(&staged.0)?;
            staged.publish(&output)?;
            Ok("Created a private standalone SQLite backup".into())
        }
        Offline::Inspect | Offline::Pause | Offline::Restore(_) => unreachable!(),
    }
}

fn private_parent(path: &Path) -> Result<PathBuf> {
    ensure!(path.is_absolute(), "expected an absolute snapshot path");
    private_directory(path.parent().context("missing snapshot directory")?)
}

struct SnapshotFile(PathBuf);

impl SnapshotFile {
    fn new(parent: &Path) -> Result<Self> {
        let nonce = getrandom::u64()
            .map_err(|_| anyhow::anyhow!("snapshot staging entropy unavailable"))?;
        let path = parent.join(format!(".snapshot-{nonce:016x}"));
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        Ok(Self(path))
    }

    fn publish(self, target: &Path) -> Result<()> {
        check_sidecars(&self.0, false)?;
        File::open(&self.0)?.sync_all()?;
        // Unlike rename, link fails if anything already exists at the target.
        fs::hard_link(&self.0, target)
            .context("publish snapshot without overwriting an existing file")?;
        let parent = target.parent().context("missing snapshot directory")?;
        drop(self);
        File::open(parent)?.sync_all()?;
        Ok(())
    }
}

impl Drop for SnapshotFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Prepare private stderr and render a per-user job without invoking launchctl.
pub fn launch_agent(state: &Path, label: &str) -> Result<String> {
    ensure!(
        label.len() <= 128
            && label.split('.').count() >= 2
            && label.split('.').all(|segment| !segment.is_empty()
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')),
        "expected a reverse-DNS LaunchAgent label"
    );
    let state = private_directory(state)?;
    SocketAddr::from_pathname(state.join(SOCKET))
        .context("state path is too long for the control socket")?;
    let executable = env::current_exe()?.canonicalize()?;
    let metadata = fs::metadata(&executable)?;
    ensure!(
        !executable.starts_with(&state)
            && metadata.is_file()
            && metadata.uid() == owner_uid()
            && metadata.mode() & 0o100 != 0
            && metadata.mode() & 0o022 == 0,
        "LaunchAgent needs a stable owner-controlled executable outside the state directory"
    );
    let home = PathBuf::from(env::var_os("HOME").context("HOME is not set")?);
    ensure!(
        home.is_absolute() && home.is_dir(),
        "expected an absolute HOME directory"
    );
    let log_path = state.join(DAEMON_LOG);
    let state = xml_path(&state)?;
    let executable = xml_path(&executable)?;
    let home = xml_path(&home)?;
    let log = xml_path(&log_path)?;
    prepare_stderr(&log_path).context("prepare private LaunchAgent stderr before bootstrap")?;
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>{label}</string>
    <key>LimitLoadToSessionType</key><string>Aqua</string>
    <key>ProgramArguments</key><array><string>{executable}</string><string>daemon</string></array>
    <key>WorkingDirectory</key><string>{state}</string>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PI_ROUTINES_STATE_DIR</key><string>{state}</string>
        <key>HOME</key><string>{home}</string>
        <key>PATH</key><string>/usr/bin:/bin:/usr/sbin:/sbin</string>
    </dict>
    <key>Umask</key><integer>63</integer>
    <key>StandardErrorPath</key><string>{log}</string>
    <key>RunAtLoad</key><true/>
</dict>
</plist>
"#
    ))
}

fn prepare_stderr(path: &Path) -> Result<()> {
    // launchd may create StandardErrorPath before applying the job's umask.
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(file) => file.set_permissions(fs::Permissions::from_mode(0o600))?,
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            let metadata = fs::symlink_metadata(path)?;
            private_file(path, &metadata)?;
            ensure!(
                metadata.mode() & 0o777 == 0o600,
                "existing LaunchAgent stderr must have mode 0600"
            );
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn xml_path(path: &Path) -> Result<String> {
    let value = path.to_str().context("expected a UTF-8 LaunchAgent path")?;
    ensure!(
        value
            .chars()
            .all(|ch| !ch.is_control() && ch != '\u{fffe}' && ch != '\u{ffff}'),
        "invalid character in LaunchAgent path"
    );
    Ok(value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;"))
}
