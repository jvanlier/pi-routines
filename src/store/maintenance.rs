use std::path::Path;

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, params};

use super::{Immediate, MIGRATIONS, Store};

const DAY: i64 = 24 * 60 * 60;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Running,
    Paused,
    Quarantined,
}

impl Mode {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Quarantined => "quarantined",
        }
    }
}

pub(crate) struct Cleanup {
    pub executions: usize,
    pub events: usize,
}

impl Store {
    // Maintenance must not implicitly migrate the original before backup.
    pub(crate) fn open_for_maintenance(
        path: &Path,
        allow_legacy_backup: bool,
    ) -> Result<(Self, bool)> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        // v5 is the pre-pause daemon and already has enough launch evidence
        // to check for unsettled headless assignments before the first upgrade.
        let legacy = allow_legacy_backup && version == 5;
        ensure!(
            version == MIGRATIONS.len() as i64 || legacy,
            "expected the current ledger schema"
        );
        Self::configure(&conn)?;
        Ok((Self(conn), legacy))
    }

    pub(crate) fn mode(&self) -> Result<Mode> {
        match self
            .0
            .query_row("SELECT mode FROM maintenance WHERE id = 1", [], |row| {
                row.get::<_, String>(0)
            })?
            .as_str()
        {
            "running" => Ok(Mode::Running),
            "paused" => Ok(Mode::Paused),
            "quarantined" => Ok(Mode::Quarantined),
            _ => anyhow::bail!("invalid maintenance mode"),
        }
    }

    pub(crate) fn set_mode(&self, from: Mode, to: Mode) -> Result<()> {
        ensure!(
            self.0.execute(
                "UPDATE maintenance SET mode = ?1 WHERE id = 1 AND mode = ?2",
                [to.label(), from.label()]
            )? == 1,
            "expected ledger mode {}",
            from.label()
        );
        Ok(())
    }

    pub(crate) fn require_no_headless(&self) -> Result<()> {
        for row in self.unsettled()? {
            let definition = crate::definition::parse(row.definition.body.as_bytes())
                .context("cannot verify the mode of an unsettled execution")?;
            ensure!(
                definition.interactive,
                "headless execution {} is active or unresolved",
                row.id
            );
        }
        Ok(())
    }

    pub(crate) fn backup_into(&self, output: &Path) -> Result<()> {
        vacuum_into(&self.0, output)
    }

    pub(crate) fn restore_into(snapshot: &Path, output: &Path) -> Result<()> {
        let input = Connection::open_with_flags(snapshot, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let version: i64 = input.pragma_query_value(None, "user_version", |row| row.get(0))?;
        ensure!(
            (1..=MIGRATIONS.len() as i64).contains(&version),
            "unsupported backup schema"
        );
        vacuum_into(&input, output)?;
        let restored = Self::open(output)?;
        let integrity: String = restored
            .0
            .pragma_query_value(None, "integrity_check", |row| row.get(0))?;
        ensure!(integrity == "ok", "restored ledger failed integrity check");
        let broken: bool = restored.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_foreign_key_check)",
            [],
            |row| row.get(0),
        )?;
        ensure!(!broken, "restored ledger failed foreign key check");
        restored.set_mode(restored.mode()?, Mode::Quarantined)?;
        Ok(())
    }

    pub(crate) fn cleanup(&mut self, now: i64, apply: bool) -> Result<Cleanup> {
        let tx = self.0.transaction_with_behavior(Immediate)?;
        tx.execute_batch(
            "CREATE TEMP TABLE eligible (id INTEGER PRIMARY KEY);
             INSERT INTO eligible SELECT id FROM executions
             WHERE status IN (4, 5, 6, 7, 8) AND unresolved = 0
               AND (dispatch_scope IS NULL OR outcome_repaired = 1);",
        )?;
        let history_cutoff = now - 90 * DAY;
        tx.execute_batch("CREATE TEMP TABLE expired_history (id INTEGER PRIMARY KEY)")?;
        tx.execute(
            "INSERT INTO expired_history SELECT id FROM executions AS x
             WHERE id IN (SELECT id FROM eligible) AND finalized_at < ?1
               AND NOT EXISTS (SELECT 1 FROM events WHERE execution = x.id AND at >= ?1)",
            [history_cutoff],
        )?;
        let executions = tx.execute(
            "DELETE FROM executions WHERE id IN (SELECT id FROM expired_history)
             AND id NOT IN (SELECT blocked_by FROM executions WHERE blocked_by IS NOT NULL
                            AND id NOT IN (SELECT id FROM expired_history))",
            [],
        )?;
        // Keep transition history for duration reporting, and keep resolution attestations.
        let events = tx.execute(
            "DELETE FROM events WHERE execution IN (SELECT id FROM eligible) AND at < ?1
             AND kind NOT IN ('starting', 'working', 'waiting', 'stopping', 'succeeded',
                              'failed', 'failed_unresolved', 'cancelled', 'resolved')",
            params![now - 30 * DAY],
        )?;
        tx.execute_batch("DROP TABLE eligible; DROP TABLE expired_history")?;
        if apply {
            tx.commit()?;
        } else {
            tx.rollback()?;
        }
        Ok(Cleanup { executions, events })
    }
}

fn vacuum_into(conn: &Connection, output: &Path) -> Result<()> {
    let output = output.to_str().context("expected a UTF-8 snapshot path")?;
    conn.execute("VACUUM INTO ?1", [output])?;
    Ok(())
}
