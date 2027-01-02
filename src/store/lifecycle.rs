use rusqlite::{OptionalExtension, params};

use super::{Error, EventKind, Immediate, Result, Status, Store};

#[derive(Debug, PartialEq, Eq)]
pub enum Cancellation {
    Confirmed,
    Stopping,
    Unresolved,
    AlreadyFinished(Status),
}

impl Store {
    pub(crate) fn lock_scheduler(&self) -> anyhow::Result<std::fs::File> {
        use anyhow::Context;
        let path = self
            .0
            .path()
            .filter(|path| !path.is_empty())
            .context("scheduler needs a file-backed ledger")?;
        Self::lock_scheduler_at(&std::path::Path::new(path).canonicalize()?)
    }

    pub(crate) fn lock_scheduler_at(path: &std::path::Path) -> anyhow::Result<std::fs::File> {
        use anyhow::{Context, ensure};
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let parent = path
            .parent()
            .context("missing ledger directory")?
            .canonicalize()?;
        let mut name = path
            .file_name()
            .context("missing ledger filename")?
            .to_os_string();
        name.push(".scheduler-lock");
        // A separate inode avoids interference with SQLite's own file locks.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(parent.join(name))?;
        let metadata = file.metadata()?;
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        ensure!(
            metadata.is_file()
                && metadata.uid() == uid
                && metadata.mode() & 0o077 == 0
                && metadata.nlink() == 1,
            "expected a private owner-only ledger lock"
        );
        file.try_lock()
            .context("scheduler already owns this ledger or it could not be locked")?;
        Ok(file)
    }

    pub(crate) fn cancel(&mut self, id: i64, at: i64, fenced: bool) -> Result<Cancellation> {
        let tx = self.0.transaction_with_behavior(Immediate)?;
        let (status, dispatched, unresolved, intent): (Status, bool, bool, bool) = tx.query_row(
            "SELECT status, dispatch_started, unresolved, intent_at IS NOT NULL FROM executions WHERE id = ?1",
            [id],
            |row| Ok((Status::read(row, "status")?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).optional()?.ok_or(Error::NoExecution)?;
        let result = if unresolved {
            Cancellation::Unresolved
        } else if !status.active() {
            Cancellation::AlreadyFinished(status)
        } else {
            if status != Status::Stopping {
                Self::stage_next(
                    &tx,
                    id,
                    None,
                    at,
                    EventKind::Transition {
                        to: Status::Stopping,
                        unresolved: false,
                    },
                    "cancellation requested",
                    false,
                )?;
            }
            if intent && !fenced {
                Self::stage_next(
                    &tx,
                    id,
                    None,
                    at,
                    EventKind::Transition {
                        to: Status::Failed,
                        unresolved: true,
                    },
                    "launcher cannot confirm cancellation",
                    false,
                )?;
                Cancellation::Unresolved
            } else if dispatched {
                Cancellation::Stopping
            } else {
                Self::stage_next(
                    &tx,
                    id,
                    None,
                    at,
                    EventKind::Transition {
                        to: Status::Cancelled,
                        unresolved: false,
                    },
                    "cancelled before external launch",
                    false,
                )?;
                Cancellation::Confirmed
            }
        };
        tx.commit()?;
        Ok(result)
    }

    pub(crate) fn dispatched(&self, id: i64) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT dispatch_started FROM executions WHERE id = ?1",
            [id],
            |r| r.get(0),
        )?)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn reserve_dispatch(&mut self, id: i64, scope: &str) -> Result<bool> {
        Ok(self.0.execute(
            "UPDATE executions SET dispatch_started = 1, dispatch_scope = ?2
             WHERE id = ?1 AND status = 0 AND dispatch_started = 0 AND intent_at IS NOT NULL",
            params![id, scope],
        )? == 1)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn launch_state(&self, id: i64) -> Result<LaunchState> {
        Ok(self.0.query_row(
            "SELECT dispatch_scope, guest_identity, desktop_identity, monitor_cursor, wrapper_redeemed FROM executions WHERE id = ?1",
            [id], |r| Ok(LaunchState { scope: r.get(0)?, guest: r.get(1)?, desktop: r.get(2)?, cursor: r.get(3)?, redeemed: r.get(4)? }),
        )?)
    }

    pub(crate) fn evidence_version(&self, id: i64) -> Result<i64> {
        Ok(self.0.query_row(
            "SELECT COALESCE(MAX(sequence), 0) FROM events WHERE execution = ?1",
            [id],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn resolve_checked(
        &mut self,
        id: i64,
        version: i64,
        at: i64,
        actor: &str,
        detail: &str,
    ) -> Result<()> {
        let tx = self.0.transaction_with_behavior(Immediate)?;
        if Self::next_sequence(&tx, id)? != version + 1 {
            return Err(Error::InvalidTransition);
        }
        Self::stage_next(
            &tx,
            id,
            None,
            at,
            EventKind::Resolution { actor },
            detail,
            false,
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn finish_stopped(&mut self, id: i64, at: i64, detail: &str) -> Result<()> {
        let tx = self.0.transaction_with_behavior(Immediate)?;
        let status = tx.query_row("SELECT status FROM executions WHERE id = ?1", [id], |row| {
            Status::read(row, "status")
        })?;
        if status.active() {
            let to = if status == Status::Stopping {
                Status::Cancelled
            } else {
                Status::Failed
            };
            Self::stage_next(
                &tx,
                id,
                None,
                at,
                EventKind::Transition {
                    to,
                    unresolved: false,
                },
                detail,
                false,
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(target_os = "macos")]
pub(crate) struct LaunchState {
    pub scope: Option<String>,
    pub guest: Option<String>,
    pub desktop: Option<String>,
    pub cursor: Option<String>,
    pub redeemed: bool,
}

#[cfg(target_os = "macos")]
impl Store {
    pub(crate) fn unfinished_disarms(&self) -> Result<Vec<i64>> {
        let mut query = self.0.prepare("SELECT id FROM executions WHERE status IN (4, 5, 6) AND dispatch_scope IS NOT NULL AND outcome_repaired = 0")?;
        Ok(query
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn disarm_repaired(&self, id: i64) -> Result<()> {
        self.0.execute(
            "UPDATE executions SET outcome_repaired = 1 WHERE id = ?1",
            [id],
        )?;
        Ok(())
    }

    pub(crate) fn pin_guest(&self, id: i64, identity: &str) -> Result<()> {
        if self.0.execute("UPDATE executions SET guest_identity = ?2 WHERE id = ?1 AND dispatch_started = 1 AND (guest_identity IS NULL OR guest_identity = ?2)", params![id, identity])? != 1 {
            return Err(Error::InvalidTransition);
        }
        Ok(())
    }

    pub(crate) fn pin_desktop(&self, id: i64, identity: &str) -> Result<()> {
        if self.0.execute("UPDATE executions SET desktop_identity = ?2 WHERE id = ?1 AND desktop_identity IS NULL", params![id, identity])? != 1 {
            return Err(Error::InvalidTransition);
        }
        Ok(())
    }

    pub(crate) fn checkpoint_monitor(&self, id: i64, cursor: &str) -> Result<()> {
        self.0.execute(
            "UPDATE executions SET monitor_cursor = ?2 WHERE id = ?1 AND status IN (0, 1, 2)",
            params![id, cursor],
        )?;
        Ok(())
    }
}
