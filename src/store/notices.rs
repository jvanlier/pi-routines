use rusqlite::{Connection, named_params, params};

use super::{Notice, Result, Status, Store};

pub(crate) struct PendingNotice {
    pub execution: i64,
    pub source: String,
    pub name: String,
    pub notice: Notice,
    pub at: i64,
    pub failure: Option<(String, String)>,
}

impl Store {
    /// Read committed candidates only. Never load definitions or guest evidence
    /// into the notification worker. The attempt claim revalidates current waits.
    pub(crate) fn pending_notices(&self, recent_since: i64) -> Result<Vec<PendingNotice>> {
        // Notification kind numbers are the durable Notice::key values.
        let mut query = self.0.prepare_cached(
            "WITH waits AS (
                SELECT x.id, x.source, x.name, e.sequence, e.at
                FROM executions x JOIN events e ON e.execution = x.id AND e.sequence = (
                    SELECT MAX(sequence) FROM events WHERE execution = x.id AND kind = 'waiting'
                ) WHERE x.status = :waiting
             ), candidates AS (
                SELECT id, source, name, 0 AS kind, sequence AS episode, at, NULL AS label, NULL AS detail
                FROM waits
                UNION ALL
                SELECT w.id, w.source, w.name, 1, w.sequence, MAX(w.at, n.attempted_at), NULL, NULL
                FROM waits w JOIN notifications n
                ON n.execution = w.id AND n.kind = 0 AND n.episode = w.sequence
                UNION ALL
                SELECT DISTINCT x.id, x.source, x.name, 2, 0, 0, NULL, NULL
                FROM executions skip JOIN executions x ON x.id = skip.blocked_by
                WHERE skip.status = :overlap AND skip.claimed_at >= :recent
                    AND skip.source = x.source AND skip.name = x.name
                UNION ALL
                SELECT x.id, x.source, x.name, 3, 0, e.at, e.kind, e.detail
                FROM executions x JOIN events e ON e.execution = x.id AND e.at = x.finalized_at
                WHERE x.status = :failed AND x.finalized_at >= :recent
                    AND e.kind IN ('failed', 'failed_unresolved')
             )
             SELECT id, source, name, kind, episode, at, label, detail FROM candidates c
             WHERE NOT EXISTS (SELECT 1 FROM notifications n
                 WHERE n.execution = c.id AND n.kind = c.kind AND n.episode = c.episode)
             ORDER BY id, kind",
        )?;
        let rows = query.query_map(
            named_params! {
                ":waiting": Status::Waiting as u8,
                ":recent": recent_since,
                ":overlap": Status::SkippedOverlap as u8,
                ":failed": Status::Failed as u8,
            },
            |row| {
                let notice = match row.get::<_, u8>(3)? {
                    0 => Notice::Wait(row.get(4)?),
                    1 => Notice::Reminder(row.get(4)?),
                    2 => Notice::Overlap,
                    3 => Notice::Failure,
                    _ => return Err(rusqlite::Error::InvalidQuery),
                };
                Ok(PendingNotice {
                    execution: row.get(0)?,
                    source: row.get(1)?,
                    name: row.get(2)?,
                    notice,
                    at: row.get(5)?,
                    failure: if matches!(notice, Notice::Failure) {
                        Some((row.get(6)?, row.get(7)?))
                    } else {
                        None
                    },
                })
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn notice_data_version(&self) -> Result<i64> {
        Ok(self
            .0
            .pragma_query_value(None, "data_version", |row| row.get(0))?)
    }
}

pub(super) fn is_current_wait(conn: &Connection, id: i64, episode: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM executions WHERE id = ?1 AND status = ?2 AND ?3 = (
            SELECT MAX(sequence) FROM events WHERE execution = ?1 AND kind = 'waiting'
         ))",
        params![id, Status::Waiting as u8, episode],
        |row| row.get(0),
    )?)
}
