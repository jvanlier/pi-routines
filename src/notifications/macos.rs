use std::{
    io::{Write, stderr},
    path::Path,
    process::{Command, Stdio},
    sync::mpsc::{self, TryRecvError},
    thread,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};

use super::dispatch_pending;
use crate::store::Store;

const POLL: Duration = Duration::from_secs(1);
const SCRIPT: &str = r#"on run argv
    display notification (item 1 of argv) with title "pi-routines"
end run"#;

/// The private DB path has already been checked by the production adapter.
/// Delivery is isolated from scheduler and lifecycle threads, including when
/// Notification Center is unresponsive or this worker cannot open its store.
pub(crate) fn with_native<T>(database: &Path, run: impl FnOnce() -> T) -> T {
    let (owner, stop) = mpsc::channel::<()>();
    let database = database.to_path_buf();
    let worker = thread::Builder::new()
        .name("notifications".into())
        .spawn(move || {
            let Ok(mut store) = Store::open(&database) else {
                let _ = writeln!(stderr(), "Could not open notification ledger");
                return;
            };
            let mut reported = false;
            let mut seen_version = None;
            let mut next = None;
            loop {
                let now: DateTime<Utc> = SystemTime::now().into();
                let now = now.timestamp();
                // Notice writes on this connection do not change data_version.
                // Idle polls avoid scanning execution history; deadlines still
                // use wall time so wake does not defer a due reminder.
                let failed = (|| -> Result<()> {
                    let version = store.notice_data_version()?;
                    if seen_version != Some(version) || next.is_some_and(|at| now >= at) {
                        next = dispatch_pending(
                            &mut store,
                            now,
                            || stop.try_recv() == Err(TryRecvError::Empty),
                            send,
                        )?;
                        seen_version = Some(version);
                    }
                    Ok(())
                })()
                .is_err();
                if failed && !reported {
                    let _ = writeln!(stderr(), "Could not read notification candidates");
                }
                reported = failed;
                if stop.recv_timeout(POLL) != Err(mpsc::RecvTimeoutError::Timeout) {
                    break;
                }
            }
        });
    if worker.is_err() {
        let _ = writeln!(stderr(), "Could not start notification worker");
    }
    let result = run();
    drop(owner);
    if let Ok(worker) = worker
        && worker.join().is_err()
    {
        let _ = writeln!(stderr(), "Notification worker stopped unexpectedly");
    }
    result
}

fn command(text: &str) -> Command {
    let mut command = Command::new("/usr/bin/osascript");
    command
        .args(["-e", SCRIPT, "--", text])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn send(text: &str) -> Result<()> {
    ensure!(
        text.len() <= 256,
        "notification text exceeds its size limit"
    );
    let mut child = command(text).spawn()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let result = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                ensure!(status.success(), "notification sender failed");
                return Ok(());
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) => break Err(anyhow::anyhow!("notification sender timed out")),
            Err(error) => break Err(error.into()),
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_keeps_quotes_and_multiline_text_out_of_script_source() {
        let text = "-synthetic \"quote\"\nsecond line";
        let command = command(text);
        assert_eq!(command.get_program(), "/usr/bin/osascript");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["-e", SCRIPT, "--", text]
        );
        assert!(!SCRIPT.contains(text));
    }
}
