//! Daemon-owned SQLite state. Callers validate and canonicalize input before deploying,
//! and correlate and sanitize evidence before writing it. This module does no external work.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;
use std::time::Duration;

use rusqlite::{
    Connection, OptionalExtension, Row, Transaction, TransactionBehavior::Immediate, params,
};

use crate::render::RenderContext;

const MIGRATIONS: &[&str] = &[
    include_str!("store/001.sql"),
    include_str!("store/002.sql"),
    include_str!("store/003.sql"),
    include_str!("store/004.sql"),
    include_str!("store/005.sql"),
    include_str!("store/006.sql"),
];

pub(crate) mod maintenance;

#[path = "store/notices.rs"]
pub(crate) mod notices;

mod lifecycle;
pub use lifecycle::Cancellation;

#[path = "store/outcomes/mod.rs"]
pub mod outcomes;

#[cfg(test)]
#[path = "store/tests.rs"]
mod tests;

#[derive(Debug)]
pub enum Error {
    Sql(rusqlite::Error),
    SchemaVersion(i64),
    Invalid(&'static str),
    AliasConflict,
    RepositoryConflict,
    RemovalBlocked { name: String, execution: i64 },
    NotDeployed,
    SnapshotChanged,
    NoExecution,
    InvalidTransition,
    EvidenceSequence { expected: i64 },
}

impl From<rusqlite::Error> for Error {
    fn from(value: rusqlite::Error) -> Self {
        Self::Sql(value)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sql(error) => error.fmt(f),
            Self::SchemaVersion(version) => write!(f, "unsupported schema version {version}"),
            Self::Invalid(field) => write!(f, "invalid {field}"),
            Self::AliasConflict => f.write_str("alias is bound to another repository"),
            Self::RepositoryConflict => {
                f.write_str("repository already registered under another alias")
            }
            Self::RemovalBlocked { name, execution } => {
                write!(
                    f,
                    "cannot remove {name}: execution {execution} is active or unresolved"
                )
            }
            Self::NotDeployed => f.write_str("routine is not deployed"),
            Self::SnapshotChanged => f.write_str("snapshot changed; reread the deployment"),
            Self::NoExecution => f.write_str("execution not found"),
            Self::InvalidTransition => f.write_str("invalid execution transition"),
            Self::EvidenceSequence { expected } => {
                write!(f, "expected evidence sequence {expected}")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sql(error) => Some(error),
            _ => None,
        }
    }
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug)]
pub struct RoutineId<'a> {
    pub source: &'a str,
    pub name: &'a str,
}

/// Validated input; the complete definition is opaque to the store. Schedule and
/// timezone are normalized values used to detect changes that reset activation.
#[derive(Debug, PartialEq, Eq)]
pub struct Definition {
    pub name: String,
    pub schedule: String,
    pub timezone: String,
    pub body: String,
}

pub struct Snapshot<'a> {
    pub alias: &'a str,
    /// Already canonicalized Git common directory. Never opened by the store.
    pub repository: &'a Path,
    pub revision: &'a str,
    pub routines: &'a [Definition],
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct DeploymentChanges {
    pub added: Vec<String>,
    pub changed: Vec<String>,
    pub removed: Vec<String>,
}

/// Timestamps and ticks are UTC Unix seconds throughout the store.
#[derive(Debug, PartialEq, Eq)]
pub struct DeployedRoutine {
    pub source: String,
    pub revision: String,
    pub generation: i64,
    pub definition: Definition,
    pub activated_at: i64,
    pub checkpoint: Option<i64>,
}

#[derive(Clone, Copy, Debug)]
pub enum Trigger {
    Manual {
        reference_at: i64,
    },
    /// Eligibility other than activation/overlap/checkpoint is computed by the scheduler.
    Scheduled {
        tick: i64,
        stale: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum Claim {
    Claimed(i64),
    Blocked(i64),
    AlreadyHandled,
    BeforeActivation,
    SkippedOverlap { execution: i64, blocked_by: i64 },
    SkippedStale(i64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    Starting = 0,
    Working = 1,
    Waiting = 2,
    Stopping = 3,
    Succeeded = 4,
    Failed = 5,
    Cancelled = 6,
    SkippedOverlap = 7,
    SkippedStale = 8,
}

impl Status {
    fn read(row: &Row<'_>, column: &str) -> rusqlite::Result<Self> {
        match row.get::<_, u8>(column)? {
            0 => Ok(Self::Starting),
            1 => Ok(Self::Working),
            2 => Ok(Self::Waiting),
            3 => Ok(Self::Stopping),
            4 => Ok(Self::Succeeded),
            5 => Ok(Self::Failed),
            6 => Ok(Self::Cancelled),
            7 => Ok(Self::SkippedOverlap),
            8 => Ok(Self::SkippedStale),
            _ => Err(rusqlite::Error::InvalidQuery),
        }
    }

    pub(crate) fn active(self) -> bool {
        matches!(
            self,
            Self::Starting | Self::Working | Self::Waiting | Self::Stopping
        )
    }

    fn permits(self, next: Self) -> bool {
        use Status::*;
        matches!(
            (self, next),
            (Starting | Waiting, Working)
                | (Starting | Working, Waiting)
                | (Starting | Working | Waiting, Stopping)
                | (Starting | Working | Waiting | Stopping, Failed)
                | (Working, Succeeded)
                | (Stopping, Cancelled)
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Execution {
    pub id: i64,
    pub source: String,
    pub revision: String,
    pub definition: Definition,
    pub tick: Option<i64>,
    pub reference_at: i64,
    pub claimed_at: i64,
    pub status: Status,
    pub unresolved: bool,
    pub blocked_by: Option<i64>,
    pub intent_at: Option<i64>,
    pub prompt_digest: Option<String>,
    /// Exact template inputs at intent time. Absent for legacy or low-level
    /// digest-only intents; not inferred from the second-resolution reference.
    pub render_context: Option<RenderContext>,
    pub terminal_ref: Option<String>,
    pub process_ref: Option<String>,
    pub session_ref: Option<String>,
    pub finalized_at: Option<i64>,
}

pub enum EventKind<'a> {
    Observation(&'a str),
    Terminal(&'a str),
    Process(&'a str),
    Session(&'a str),
    Transition {
        to: Status,
        unresolved: bool,
    },
    /// Caller has verified absence or acquired audited owner confirmation.
    Resolution {
        actor: &'a str,
    },
}

pub struct Evidence<'a> {
    /// Next durable sequence for this execution (one-based). Transport deduplication
    /// and turn correlation are the caller's responsibility.
    pub sequence: i64,
    pub turn: Option<i64>,
    pub at: i64,
    pub kind: EventKind<'a>,
    pub detail: &'a str,
}

#[derive(Debug, PartialEq, Eq)]
pub struct StoredEvent {
    pub sequence: i64,
    pub turn: Option<i64>,
    pub at: i64,
    pub kind: String,
    /// Observed reference or, for a resolution, the resolving actor.
    pub value: Option<String>,
    pub detail: String,
}

#[derive(Clone, Copy)]
pub enum Notice {
    Wait(i64),
    Reminder(i64),
    Overlap,
    Failure,
}

impl Notice {
    fn key(self) -> (u8, i64) {
        match self {
            Self::Wait(episode) => (0, episode),
            Self::Reminder(episode) => (1, episode),
            Self::Overlap => (2, 0),
            Self::Failure => (3, 0),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Delivery {
    Attempted,
    Delivered,
    Failed,
}

pub struct Store(Connection);

impl Store {
    /// Open a database in a daemon-owned private directory. No source checkout is required.
    pub fn open(path: &Path) -> Result<Self> {
        let mut connection = Connection::open(path)?;
        Self::configure(&connection)?;
        let tx = connection.transaction_with_behavior(Immediate)?;
        let version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        let applied = usize::try_from(version)
            .ok()
            .filter(|&version| version <= MIGRATIONS.len())
            .ok_or(Error::SchemaVersion(version))?;
        // The Desktop draft used version 3 for wrapper redemption before main
        // assigned that version to render context. Keep any spent grants intact.
        let desktop_draft_v3 = applied == 3
            && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('executions') WHERE name = 'wrapper_redeemed')",
                [],
                |row| row.get::<_, bool>(0),
            )?;
        for (index, sql) in MIGRATIONS.iter().enumerate().skip(applied) {
            let sql = if desktop_draft_v3 && index == 3 {
                MIGRATIONS[2]
            } else {
                sql
            };
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", (index + 1) as i64)?;
        }
        // A new ledger has nothing to dispatch. An upgraded ledger may have a
        // due tick before it can accept control requests, so leave it paused.
        if applied == 0 {
            tx.execute("UPDATE maintenance SET mode = 'running' WHERE id = 1", [])?;
        }
        tx.commit()?;
        Ok(Self(connection))
    }

    fn configure(connection: &Connection) -> Result<()> {
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.pragma_update(None, "foreign_keys", true)?;
        connection.pragma_update(None, "synchronous", "FULL")?;
        Ok(())
    }

    /// Replace exactly one source snapshot. `at` is the activation instant, not a tick.
    /// Existing executions retain copied definitions and revisions.
    pub fn deploy(&mut self, snapshot: Snapshot<'_>, at: i64) -> Result<DeploymentChanges> {
        let tx = self.0.transaction_with_behavior(Immediate)?;
        let changes = Self::stage_deploy(&tx, snapshot, at)?;
        tx.commit()?;
        Ok(changes)
    }

    /// Prepare the replacement timers from the staged state. Neither the snapshot
    /// nor its timers become active if preparation or commit fails.
    pub(crate) fn deploy_prepared<T>(
        &mut self,
        snapshot: Snapshot<'_>,
        activation: impl FnOnce() -> i64,
        prepare: impl FnOnce(Vec<DeployedRoutine>) -> anyhow::Result<T>,
    ) -> anyhow::Result<(DeploymentChanges, T)> {
        let tx = self.0.transaction_with_behavior(Immediate)?;
        let alias = snapshot.alias;
        let changes = Self::stage_deploy(&tx, snapshot, activation())?;
        let prepared = prepare(Self::read_routines(&tx, Some(alias))?)?;
        tx.commit()?;
        Ok((changes, prepared))
    }

    fn stage_deploy(
        tx: &Transaction<'_>,
        snapshot: Snapshot<'_>,
        at: i64,
    ) -> Result<DeploymentChanges> {
        let Snapshot {
            alias,
            repository,
            revision,
            routines,
        } = snapshot;
        if !valid_id(alias) || !repository.is_absolute() || revision.is_empty() {
            return Err(Error::Invalid("source mapping"));
        }
        let mut names = BTreeSet::new();
        for def in routines {
            if !valid_id(&def.name)
                || !names.insert(def.name.as_str())
                || def.schedule.is_empty()
                || def.timezone.is_empty()
                || def.body.is_empty()
            {
                return Err(Error::Invalid("snapshot definition"));
            }
        }
        let repository = repository.as_os_str().as_encoded_bytes();
        let current: Option<(Vec<u8>, String)> = tx
            .query_row(
                "SELECT repository, revision FROM sources WHERE alias = ?1",
                [alias],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((bound, active_revision)) = current {
            if bound != repository {
                return Err(Error::AliasConflict);
            }
            if active_revision == revision {
                return Ok(DeploymentChanges::default());
            }
            tx.execute(
                "UPDATE sources SET revision = ?2, generation = generation + 1 WHERE alias = ?1",
                params![alias, revision],
            )?;
        } else {
            if tx
                .query_row(
                    "SELECT 1 FROM sources WHERE repository = ?1",
                    [repository],
                    |_| Ok(()),
                )
                .optional()?
                .is_some()
            {
                return Err(Error::RepositoryConflict);
            }
            tx.execute(
                "INSERT INTO sources VALUES (?1, ?2, ?3, 1)",
                params![alias, repository, revision],
            )?;
        }

        let mut previous = {
            let mut query = tx.prepare(
                "SELECT name, schedule, timezone, definition FROM routines WHERE source = ?1",
            )?;
            query
                .query_map([alias], read_definition)?
                .map(|row| row.map(|def| (def.name.clone(), def)))
                .collect::<rusqlite::Result<BTreeMap<_, _>>>()?
        };
        let mut changes = DeploymentChanges::default();
        for def in routines {
            match previous.remove(&def.name) {
                None => changes.added.push(def.name.clone()),
                Some(old) if &old != def => changes.changed.push(def.name.clone()),
                _ => continue,
            }
            tx.execute(
                "INSERT INTO routines VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(source, name) DO UPDATE SET
                    activated_at = CASE WHEN schedule != excluded.schedule OR timezone != excluded.timezone
                                        THEN excluded.activated_at ELSE activated_at END,
                    schedule = excluded.schedule, timezone = excluded.timezone, definition = excluded.definition",
                params![alias, def.name, def.schedule, def.timezone, def.body, at],
            )?;
        }
        for name in previous.into_keys() {
            if let Some(execution) = blocker(
                tx,
                RoutineId {
                    source: alias,
                    name: &name,
                },
            )? {
                return Err(Error::RemovalBlocked { name, execution });
            }
            tx.execute(
                "DELETE FROM routines WHERE source = ?1 AND name = ?2",
                params![alias, name],
            )?;
            changes.removed.push(name);
        }
        Ok(changes)
    }

    pub fn routines(&self) -> Result<Vec<DeployedRoutine>> {
        Self::read_routines(&self.0, None)
    }

    fn read_routines(conn: &Connection, alias: Option<&str>) -> Result<Vec<DeployedRoutine>> {
        let mut query = conn.prepare(
            "SELECT r.*, s.revision, s.generation, c.tick FROM routines r
             JOIN sources s ON s.alias = r.source
             LEFT JOIN checkpoints c USING (source, name)
             WHERE ?1 IS NULL OR r.source = ?1 ORDER BY r.source, r.name",
        )?;
        Ok(query
            .query_map([alias], |row| {
                Ok(DeployedRoutine {
                    source: row.get("source")?,
                    revision: row.get("revision")?,
                    generation: row.get("generation")?,
                    definition: read_definition(row)?,
                    activated_at: row.get("activated_at")?,
                    checkpoint: row.get("tick")?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Claim against the snapshot read by the caller. A deployment between tick
    /// calculation and dispatch requires recalculation, not consuming an old tick.
    pub fn claim(
        &mut self,
        id: RoutineId<'_>,
        generation: i64,
        trigger: Trigger,
        now: i64,
    ) -> Result<Claim> {
        let tx = self.0.transaction_with_behavior(Immediate)?;
        let claim = Self::stage_claim(&tx, id, generation, trigger, now)?;
        tx.commit()?;
        Ok(claim)
    }

    /// Check time after taking the writer lock. For a fresh, renderable claim,
    /// the checkpoint, execution and launch intent are committed together.
    pub(crate) fn claim_prepared(
        &mut self,
        id: RoutineId<'_>,
        generation: i64,
        rendered: Option<(&str, &RenderContext)>,
        decision: impl FnOnce() -> Option<(Trigger, i64)>,
    ) -> Result<Option<Claim>> {
        let tx = self.0.transaction_with_behavior(Immediate)?;
        let Some((trigger, now)) = decision() else {
            return Ok(None);
        };
        let claim = Self::stage_claim(&tx, id, generation, trigger, now)?;
        if let (Claim::Claimed(execution), Some((digest, context))) = (&claim, rendered)
            && !write_intent(&tx, *execution, digest, Some(context), now)?
        {
            return Err(Error::InvalidTransition);
        }
        tx.commit()?;
        Ok(Some(claim))
    }

    fn stage_claim(
        tx: &Transaction<'_>,
        id: RoutineId<'_>,
        generation: i64,
        trigger: Trigger,
        now: i64,
    ) -> Result<Claim> {
        let (current, activated_at): (i64, i64) = tx.query_row(
            "SELECT s.generation, r.activated_at FROM routines r JOIN sources s ON s.alias = r.source
             WHERE r.source = ?1 AND r.name = ?2",
            params![id.source, id.name],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?.ok_or(Error::NotDeployed)?;
        if current != generation {
            return Err(Error::SnapshotChanged);
        }
        let blocked_by = blocker(tx, id)?;
        let (tick, reference_at, status) = match trigger {
            Trigger::Manual { reference_at } => {
                if let Some(execution) = blocked_by {
                    return Ok(Claim::Blocked(execution));
                }
                (None, reference_at, Status::Starting)
            }
            Trigger::Scheduled { tick, stale } => {
                if tick > now {
                    return Err(Error::Invalid("future tick"));
                }
                if tx
                    .query_row(
                        "SELECT 1 FROM checkpoints WHERE source = ?1 AND name = ?2 AND tick >= ?3",
                        params![id.source, id.name, tick],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some()
                {
                    return Ok(Claim::AlreadyHandled);
                }
                if tick <= activated_at {
                    return Ok(Claim::BeforeActivation);
                }
                let status = if stale {
                    Status::SkippedStale
                } else if blocked_by.is_some() {
                    Status::SkippedOverlap
                } else {
                    Status::Starting
                };
                tx.execute(
                    "INSERT INTO checkpoints VALUES (?1, ?2, ?3) ON CONFLICT(source, name) DO UPDATE SET tick = excluded.tick",
                    params![id.source, id.name, tick],
                )?;
                (Some(tick), tick, status)
            }
        };
        let overlap = blocked_by.filter(|_| status == Status::SkippedOverlap);
        tx.execute(
            "INSERT INTO executions (source, name, revision, definition, schedule, timezone,
                tick, reference_at, claimed_at, status, blocked_by, finalized_at)
             SELECT r.source, r.name, s.revision, r.definition, r.schedule, r.timezone,
                ?3, ?4, ?5, ?6, ?7, ?8 FROM routines r JOIN sources s ON s.alias = r.source
             WHERE r.source = ?1 AND r.name = ?2",
            params![
                id.source,
                id.name,
                tick,
                reference_at,
                now,
                status as u8,
                overlap,
                (!status.active()).then_some(now)
            ],
        )?;
        let execution = tx.last_insert_rowid();
        Ok(match status {
            Status::SkippedStale => Claim::SkippedStale(execution),
            _ => match overlap {
                Some(blocked_by) => Claim::SkippedOverlap {
                    execution,
                    blocked_by,
                },
                None => Claim::Claimed(execution),
            },
        })
    }

    pub fn execution(&self, id: i64) -> Result<Option<Execution>> {
        Ok(self
            .0
            .query_row(
                "SELECT * FROM executions WHERE id = ?1",
                [id],
                read_execution,
            )
            .optional()?)
    }

    pub fn unsettled(&self) -> Result<Vec<Execution>> {
        let mut query = self.0.prepare(
            "SELECT * FROM executions WHERE status IN (0, 1, 2, 3) OR unresolved = 1 ORDER BY id",
        )?;
        Ok(query
            .query_map([], read_execution)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn history(
        &self,
        id: Option<RoutineId<'_>>,
        recent_failures: bool,
        limit: i64,
    ) -> Result<Vec<Execution>> {
        let mut query = self.0.prepare(
            "SELECT * FROM executions
             WHERE (?1 IS NULL OR (source = ?1 AND name = ?2))
             AND (NOT ?3 OR (status = 5 AND unresolved = 0))
             ORDER BY id DESC LIMIT ?4",
        )?;
        let (source, name) = id.map(|id| (id.source, id.name)).unzip();
        Ok(query
            .query_map(
                params![source, name, recent_failures, limit],
                read_execution,
            )?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// The caller may invoke the launcher only after this returns `true`. A
    /// persisted intent, including one found after a restart, never authorizes replay.
    pub fn authorize_launch(&mut self, id: i64, digest: &str, at: i64) -> Result<bool> {
        self.authorize_intent(id, digest, None, at)
    }

    /// Authorize a separately claimed launch with its exact template inputs.
    pub fn authorize_rendered_launch(
        &mut self,
        id: i64,
        digest: &str,
        context: &RenderContext,
        at: i64,
    ) -> Result<bool> {
        self.authorize_intent(id, digest, Some(context), at)
    }

    fn authorize_intent(
        &mut self,
        id: i64,
        digest: &str,
        context: Option<&RenderContext>,
        at: i64,
    ) -> Result<bool> {
        let tx = self.0.transaction_with_behavior(Immediate)?;
        let updated = write_intent(&tx, id, digest, context, at)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Consume the wrapper's only grant before releasing any prompt data. A
    /// successful commit is not evidence that the reply, exec or Pi intake ran.
    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn redeem_wrapper(&mut self, id: i64, digest: &str, terminal: &str) -> Result<bool> {
        let tx = self.0.transaction_with_behavior(Immediate)?;
        let updated = tx.execute(
            "UPDATE executions SET wrapper_redeemed = 1
             WHERE id = ?1 AND status = ?2 AND intent_at IS NOT NULL
             AND prompt_digest = ?3 AND terminal_ref = ?4 AND wrapper_redeemed = 0",
            params![id, Status::Starting as u8, digest, terminal],
        )?;
        tx.commit()?;
        Ok(updated == 1)
    }

    /// Persist the event and its effects together. The lifecycle monitor decides
    /// whether independent evidence suffices for a transition (e.g. success).
    /// After finalization, only trusted recovery may add observations or references
    /// to an unresolved execution; it cannot change the finished outcome.
    pub fn record(&mut self, id: i64, evidence: Evidence<'_>) -> Result<()> {
        let tx = self.0.transaction_with_behavior(Immediate)?;
        Self::stage_record(&tx, id, evidence, false)?;
        tx.commit()?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn bound_monitor_contention(&self) -> Result<()> {
        Ok(self.0.busy_timeout(Duration::from_millis(250))?)
    }

    /// Host evidence has no external sequence to verify. Allocate it under the
    /// same writer lock as the transition; externally sequenced evidence still uses `record`.
    pub(crate) fn record_next(
        &mut self,
        id: i64,
        at: i64,
        kind: EventKind<'_>,
        detail: &str,
    ) -> Result<()> {
        let tx = self.0.transaction_with_behavior(Immediate)?;
        Self::stage_next(&tx, id, None, at, kind, detail, false)?;
        tx.commit()?;
        Ok(())
    }

    /// Keep exclusion even if the outcome channel, cursor, or evidence is invalid.
    /// A fault never rewrites an outcome that was already committed.
    pub(crate) fn record_monitor_fault(&mut self, id: i64, at: i64, detail: &str) -> Result<()> {
        let tx = self.0.transaction_with_behavior(Immediate)?;
        let status = tx.query_row("SELECT status FROM executions WHERE id = ?1", [id], |row| {
            Status::read(row, "status")
        })?;
        if status.active() {
            Self::stage_next(
                &tx,
                id,
                None,
                at,
                EventKind::Transition {
                    to: Status::Failed,
                    unresolved: true,
                },
                detail,
                false,
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    fn stage_next(
        tx: &Transaction<'_>,
        id: i64,
        turn: Option<i64>,
        at: i64,
        kind: EventKind<'_>,
        detail: &str,
        startup_trust_resumed: bool,
    ) -> Result<()> {
        Self::stage_record(
            tx,
            id,
            Evidence {
                sequence: Self::next_sequence(tx, id)?,
                turn,
                at,
                kind,
                detail,
            },
            startup_trust_resumed,
        )
    }

    fn next_sequence(tx: &Transaction<'_>, id: i64) -> Result<i64> {
        Ok(tx.query_row(
            "SELECT COALESCE(MAX(sequence), 0) + 1 FROM events WHERE execution = ?1",
            [id],
            |row| row.get(0),
        )?)
    }

    fn stage_record(
        tx: &Transaction<'_>,
        id: i64,
        evidence: Evidence<'_>,
        startup_trust_resumed: bool,
    ) -> Result<()> {
        let Evidence {
            sequence,
            turn,
            at,
            kind,
            detail,
        } = evidence;
        if detail.len() > 1024 || detail.chars().any(char::is_control) {
            return Err(Error::Invalid("evidence detail"));
        }
        let (status, unresolved, intent): (Status, bool, bool) = tx
            .query_row(
                "SELECT status, unresolved, intent_at IS NOT NULL FROM executions WHERE id = ?1",
                [id],
                |row| Ok((Status::read(row, "status")?, row.get(1)?, row.get(2)?)),
            )
            .optional()?
            .ok_or(Error::NoExecution)?;
        let expected = Self::next_sequence(tx, id)?;
        if sequence != expected {
            return Err(Error::EvidenceSequence { expected });
        }
        let (label, value) = match kind {
            EventKind::Resolution { actor } if unresolved => {
                if !bounded(actor, 256) || detail.trim().is_empty() {
                    return Err(Error::Invalid("resolution evidence"));
                }
                tx.execute("UPDATE executions SET unresolved = 0 WHERE id = ?1", [id])?;
                ("resolved", Some(actor))
            }
            _ if !status.active() && !unresolved => return Err(Error::InvalidTransition),
            EventKind::Transition { to, unresolved } => {
                let resumed_startup = startup_trust_resumed
                    && status == Status::Waiting
                    && to == Status::Starting
                    && intent;
                if !(status.permits(to) || resumed_startup)
                    || (unresolved && (to != Status::Failed || !intent))
                    || (status == Status::Stopping && to == Status::Failed && !unresolved)
                    || (!intent && matches!(to, Status::Working | Status::Waiting))
                {
                    return Err(Error::InvalidTransition);
                }
                tx.execute(
                    "UPDATE executions SET status = ?2, unresolved = ?3, finalized_at = ?4 WHERE id = ?1",
                    params![id, to as u8, unresolved, (!to.active()).then_some(at)],
                )?;
                let label = match (to, unresolved) {
                    (Status::Starting, _) => "starting",
                    (Status::Working, _) => "working",
                    (Status::Waiting, _) => "waiting",
                    (Status::Stopping, _) => "stopping",
                    (Status::Succeeded, _) => "succeeded",
                    (Status::Failed, false) => "failed",
                    (Status::Failed, true) => "failed_unresolved",
                    (Status::Cancelled, _) => "cancelled",
                    _ => return Err(Error::InvalidTransition),
                };
                (label, None)
            }
            EventKind::Observation(label) if bounded(label, 64) => ("observation", Some(label)),
            EventKind::Terminal(reference)
            | EventKind::Process(reference)
            | EventKind::Session(reference)
                if intent && bounded(reference, 512) =>
            {
                let (label, sql) = match kind {
                    EventKind::Terminal(_) => (
                        "terminal",
                        "UPDATE executions SET terminal_ref = ?2 WHERE id = ?1 AND (terminal_ref IS NULL OR terminal_ref = ?2)",
                    ),
                    EventKind::Process(_) => (
                        "process",
                        "UPDATE executions SET process_ref = ?2 WHERE id = ?1",
                    ),
                    _ => (
                        "session",
                        "UPDATE executions SET session_ref = ?2 WHERE id = ?1",
                    ),
                };
                if tx.execute(sql, params![id, reference])? != 1 {
                    return Err(Error::InvalidTransition);
                }
                (label, Some(reference))
            }
            EventKind::Resolution { .. } => return Err(Error::InvalidTransition),
            _ => return Err(Error::Invalid("evidence kind or reference")),
        };
        tx.execute(
            "INSERT INTO events VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![id, sequence, turn, at, label, value, detail],
        )?;
        Ok(())
    }

    pub(crate) fn lifecycle_times(&self, id: i64) -> Result<Vec<(String, i64)>> {
        let mut query = self.0.prepare(
            "SELECT kind, at FROM events WHERE execution = ?1
             AND kind IN ('starting', 'working', 'waiting', 'stopping', 'succeeded',
                          'failed', 'failed_unresolved', 'cancelled') ORDER BY sequence",
        )?;
        Ok(query
            .query_map([id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn events(&self, id: i64) -> Result<Vec<StoredEvent>> {
        self.recent_events(id, -1)
    }

    pub(crate) fn recent_events(&self, id: i64, limit: i64) -> Result<Vec<StoredEvent>> {
        let mut query = self.0.prepare(
            "SELECT * FROM (
                 SELECT sequence, turn, at, kind, value, detail FROM events
                 WHERE execution = ?1 ORDER BY sequence DESC LIMIT ?2
             ) ORDER BY sequence",
        )?;
        Ok(query
            .query_map(params![id, limit], |row| {
                Ok(StoredEvent {
                    sequence: row.get(0)?,
                    turn: row.get(1)?,
                    at: row.get(2)?,
                    kind: row.get(3)?,
                    value: row.get(4)?,
                    detail: row.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Reserve exactly one delivery attempt per key, before calling the external sink.
    /// A crash before recording its result leaves Attempted and does not retry delivery.
    pub fn begin_notice(&mut self, id: i64, notice: Notice, at: i64) -> Result<bool> {
        let (kind, episode) = notice.key();
        let tx = self.0.transaction_with_behavior(Immediate)?;
        if matches!(notice, Notice::Wait(_) | Notice::Reminder(_))
            && !notices::is_current_wait(&tx, id, episode)?
        {
            return Ok(false);
        }
        let inserted = tx.execute(
            "INSERT INTO notifications (execution, kind, episode, attempted_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(execution, kind, episode) DO NOTHING",
            params![id, kind, episode, at],
        )?;
        tx.commit()?;
        Ok(inserted == 1)
    }

    pub fn finish_notice(&mut self, id: i64, notice: Notice, delivered: bool) -> Result<bool> {
        let (kind, episode) = notice.key();
        Ok(self.0.execute(
            "UPDATE notifications SET state = ?4 WHERE execution = ?1 AND kind = ?2 AND episode = ?3 AND state = 0",
            params![id, kind, episode, if delivered { 1 } else { 2 }],
        )? == 1)
    }

    pub fn delivery(&self, id: i64, notice: Notice) -> Result<Option<Delivery>> {
        let (kind, episode) = notice.key();
        Ok(self.0.query_row(
            "SELECT state FROM notifications WHERE execution = ?1 AND kind = ?2 AND episode = ?3",
            params![id, kind, episode],
            |row| match row.get::<_, u8>(0)? {
                0 => Ok(Delivery::Attempted),
                1 => Ok(Delivery::Delivered),
                2 => Ok(Delivery::Failed),
                _ => Err(rusqlite::Error::InvalidQuery),
            },
        ).optional()?)
    }
}

fn write_intent(
    tx: &Transaction<'_>,
    id: i64,
    digest: &str,
    context: Option<&RenderContext>,
    at: i64,
) -> Result<bool> {
    if !bounded(digest, 256) {
        return Err(Error::Invalid("prompt digest"));
    }
    let context = context
        .map(serde_json::to_string)
        .transpose()
        .map_err(|_| Error::Invalid("render context"))?;
    Ok(tx.execute(
        "UPDATE executions SET intent_at = ?2, prompt_digest = ?3, render_context = ?4
         WHERE id = ?1 AND status = 0 AND intent_at IS NULL",
        params![id, at, digest, context],
    )? == 1)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

fn bounded(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

fn blocker(conn: &Connection, id: RoutineId<'_>) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT id FROM executions WHERE source = ?1 AND name = ?2 AND (status IN (0, 1, 2, 3) OR unresolved = 1)",
        params![id.source, id.name], |row| row.get(0),
    ).optional()
}

fn read_definition(row: &Row<'_>) -> rusqlite::Result<Definition> {
    Ok(Definition {
        name: row.get("name")?,
        schedule: row.get("schedule")?,
        timezone: row.get("timezone")?,
        body: row.get("definition")?,
    })
}

fn read_execution(row: &Row<'_>) -> rusqlite::Result<Execution> {
    let index = row.as_ref().column_index("render_context")?;
    let render_context = row
        .get::<_, Option<String>>(index)?
        .map(|json| serde_json::from_str(&json))
        .transpose()
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                index,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
    Ok(Execution {
        id: row.get("id")?,
        source: row.get("source")?,
        revision: row.get("revision")?,
        definition: read_definition(row)?,
        tick: row.get("tick")?,
        reference_at: row.get("reference_at")?,
        claimed_at: row.get("claimed_at")?,
        status: Status::read(row, "status")?,
        unresolved: row.get("unresolved")?,
        blocked_by: row.get("blocked_by")?,
        intent_at: row.get("intent_at")?,
        prompt_digest: row.get("prompt_digest")?,
        render_context,
        terminal_ref: row.get("terminal_ref")?,
        process_ref: row.get("process_ref")?,
        session_ref: row.get("session_ref")?,
        finalized_at: row.get("finalized_at")?,
    })
}
