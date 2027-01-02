//! Single-owner scheduling loop. No service, guest runner or clock override is installed here.

use std::{
    collections::BTreeMap,
    io::{Write, stderr},
    path::{Path, PathBuf},
    sync::mpsc::{Receiver, RecvTimeoutError, Sender},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

use crate::{
    calendar::{latest_tick, next_tick, parse_at, parse_schedule},
    definition::{Definition, RoutineId, parse},
    render::{PreparedPrompt, failure_detail, prepare_manual, prepare_scheduled},
    source::read_committed,
    store::{
        self, Claim, DeployedRoutine, DeploymentChanges, EventKind, Status, Store, Trigger,
        maintenance::Mode,
    },
};

const WALL_GUARD: Duration = Duration::from_secs(60);

pub enum Event {
    Deploy {
        alias: String,
        checkout: PathBuf,
        reply: Sender<Result<Deployment>>,
    },
    Manual {
        id: RoutineId,
        at: Option<String>,
        reply: Sender<Result<ManualOutcome>>,
    },
    Cancel {
        execution: i64,
        reply: Sender<Result<store::Cancellation>>,
    },
    Resolve {
        execution: i64,
        // The embedding supplies the authenticated local actor, not guest input.
        actor: String,
        independent_verification: Option<String>,
        reply: Sender<Result<()>>,
    },
    Inspect {
        query: crate::control::Query,
        reply: Sender<Result<String>>,
    },
    Open {
        execution: i64,
        reply: Sender<Result<()>>,
    },
    Pause {
        reply: Sender<Result<()>>,
    },
    Wake,
    Shutdown,
}

#[derive(Debug)]
pub struct Deployment {
    pub revision: String,
    pub changes: DeploymentChanges,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ManualOutcome {
    HandedOff(i64),
    Blocked(i64),
    Failed(i64),
    Unresolved(i64),
}

pub struct Launch<'a> {
    pub execution: i64,
    pub id: &'a RoutineId,
    pub definition: &'a Definition,
    pub prompt: &'a PreparedPrompt,
}

pub enum LaunchFailure {
    /// The adapter can prove that no external work started.
    NotStarted,
    /// Proven non-start with a fixed, sanitized diagnostic (never input text).
    Rejected(&'static str),
    /// Work might have started; keep the routine excluded until reconciled.
    Uncertain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Liveness {
    Live,
    Absent,
    Unknown,
}

pub enum Recovery {
    Watching,
    NotLaunched,
    Absent,
    Unknown,
}

pub trait Launcher {
    /// Hand off one assignment without waiting for its work or reporting success.
    /// This is called only after a fresh durable intent; do not retry it.
    fn launch(&mut self, launch: Launch<'_>) -> std::result::Result<(), LaunchFailure>;

    /// Opt in only when all external dispatches use the store's cancellation fence.
    fn dispatch_is_fenced(&self) -> bool {
        false
    }

    /// Observe or resume monitoring an existing assignment; never launch it.
    fn recover(&mut self, _store: &mut Store, _row: &store::Execution) -> Result<Recovery> {
        Ok(Recovery::Unknown)
    }

    /// Retry the post-commit disarm for finalized assignments, without rearming.
    fn repair_finalized(&mut self, _store: &mut Store) -> Result<()> {
        Ok(())
    }

    /// Probe only the original guest, never start it. Errors are inconclusive.
    fn liveness(&mut self, _store: &Store, _row: &store::Execution) -> Liveness {
        Liveness::Unknown
    }

    /// Focus only the exact existing terminal associated with this assignment.
    fn focus(&mut self, _store: &Store, _row: &store::Execution) -> Result<()> {
        anyhow::bail!("no existing Desktop terminal for this execution")
    }

    /// Wall time is behind an already consumed tick; automatic runs cannot
    /// resume before the next tick above that checkpoint.
    fn schedule_deferred(
        &mut self,
        id: &RoutineId,
        checkpoint: DateTime<Utc>,
        resumes_at: DateTime<Utc>,
    ) {
        let _ = writeln!(
            stderr(),
            "{id}: wall clock is behind consumed tick {checkpoint}; automatic scheduling resumes no earlier than {resumes_at}"
        );
    }
}

struct Timer {
    row: DeployedRoutine,
    definition: Definition,
    due: DateTime<Utc>,
    reported_future_checkpoint: bool,
}

impl Timer {
    fn load(row: DeployedRoutine) -> Result<(RoutineId, Self)> {
        let id = RoutineId::new(&row.source, &row.definition.name)?;
        let definition = parse(row.definition.body.as_bytes())
            .with_context(|| format!("{id}: deployed definition"))?;
        ensure!(
            definition.schedule == parse_schedule(&row.definition.schedule)?
                && definition.timezone.name() == row.definition.timezone,
            "{id}: deployed schedule metadata does not match definition"
        );
        let floor = row
            .checkpoint
            .unwrap_or(row.activated_at)
            .max(row.activated_at);
        let floor = DateTime::from_timestamp(floor, 0).context("invalid schedule checkpoint")?;
        let due = next_tick(&definition, floor).with_context(|| format!("{id}: next tick"))?;
        Ok((
            id,
            Self {
                row,
                definition,
                due,
                reported_future_checkpoint: false,
            },
        ))
    }
}

/// The scheduler exclusively owns the store and applies control events serially.
/// Dropping all event senders or sending Shutdown exits the loop.
/// Startup or scheduled state errors stop the loop rather than dispatching from
/// untrusted state. Control request errors are returned to their caller.
pub fn run(store: Store, launcher: impl Launcher, events: Receiver<Event>) -> Result<()> {
    let _ledger_lock = store.lock_scheduler()?;
    run_locked(store, launcher, events)
}

pub(crate) fn run_locked(
    store: Store,
    mut launcher: impl Launcher,
    events: Receiver<Event>,
) -> Result<()> {
    let mut engine = Engine::load(store, || SystemTime::now().into())?;
    engine.reconcile(&mut launcher)?;
    let result = engine.drive(&mut launcher, |timeout| events.recv_timeout(timeout));
    drop(launcher);
    result
}

struct Engine<C> {
    store: Store,
    now: C,
    timers: BTreeMap<RoutineId, Timer>,
    paused: bool,
}

impl<C: Fn() -> DateTime<Utc>> Engine<C> {
    fn load(mut store: Store, now: C) -> Result<Self> {
        let mode = store.mode()?;
        ensure!(
            mode != Mode::Quarantined,
            "restored ledger is quarantined; daemon cannot open it"
        );
        let timers = store
            .routines()?
            .into_iter()
            .map(Timer::load)
            .collect::<Result<_>>()?;
        // Finalize only proven pre-intent loss. Preserve active work that may
        // have started for later evidence-based recovery; it still excludes
        // conflicting launches. No existing claim is replayed.
        for execution in store.unsettled()? {
            if execution.intent_at.is_some() {
                continue;
            }
            let to = if execution.status == Status::Stopping {
                Status::Cancelled
            } else {
                Status::Failed
            };
            store.record_next(
                execution.id,
                now().timestamp(),
                EventKind::Transition {
                    to,
                    unresolved: false,
                },
                "restart: no launch intent",
            )?;
        }
        Ok(Self {
            store,
            now,
            timers,
            paused: mode == Mode::Paused,
        })
    }

    fn reconcile(&mut self, launcher: &mut impl Launcher) -> Result<()> {
        for row in self.store.unsettled()? {
            let at = (self.now)().timestamp();
            if row.unresolved {
                // Failed history and exclusion survive restart until explicit resolution.
                continue;
            }
            match launcher.recover(&mut self.store, &row)? {
                Recovery::Watching => (),
                Recovery::NotLaunched => self.store.finish_stopped(
                    row.id,
                    at,
                    "restart: no assignment input released",
                )?,
                Recovery::Absent => self.store.finish_stopped(
                    row.id,
                    at,
                    "restart: original guest interrupted and verified absent",
                )?,
                Recovery::Unknown => {
                    let detail = if row.status == Status::Stopping {
                        "restart: stop remains unconfirmed"
                    } else if row.process_ref.is_none() {
                        "restart: launch remains unconfirmed"
                    } else {
                        "restart: original guest liveness remains unconfirmed"
                    };
                    self.store.record_monitor_fault(row.id, at, detail)?;
                }
            }
        }
        launcher.repair_finalized(&mut self.store)
    }

    fn resolve(
        &mut self,
        launcher: &mut impl Launcher,
        id: i64,
        actor: &str,
        confirmation: Option<&str>,
    ) -> Result<()> {
        let version = self.store.evidence_version(id)?;
        let row = self.store.execution(id)?.context("execution not found")?;
        ensure!(
            row.unresolved && !row.status.active(),
            "execution is not an inactive unresolved assignment"
        );
        let detail = match launcher.liveness(&self.store, &row) {
            Liveness::Live => anyhow::bail!("original guest is still live"),
            Liveness::Absent => "original guest independently verified absent".to_owned(),
            Liveness::Unknown => {
                let evidence = confirmation
                    .filter(|value| {
                        !value.trim().is_empty()
                            && value.len() <= 960
                            && !value.chars().any(char::is_control)
                    })
                    .context("guest state inconclusive; independent owner verification required")?;
                format!("owner confirmed independent verification: {evidence}")
            }
        };
        self.store
            .resolve_checked(id, version, (self.now)().timestamp(), actor, &detail)?;
        Ok(())
    }

    fn drive(
        &mut self,
        launcher: &mut impl Launcher,
        mut wait: impl FnMut(Duration) -> std::result::Result<Event, RecvTimeoutError>,
    ) -> Result<()> {
        loop {
            if !self.paused {
                self.dispatch_due(launcher)?;
            }
            match wait(self.timeout()) {
                Ok(Event::Deploy {
                    alias,
                    checkout,
                    reply,
                }) => {
                    let _ = reply.send((|| {
                        ensure!(!self.paused, "launches paused for maintenance");
                        self.deploy(&alias, &checkout)
                    })());
                }
                Ok(Event::Manual { id, at, reply }) => {
                    let _ = reply.send((|| {
                        ensure!(!self.paused, "launches paused for maintenance");
                        self.manual(launcher, &id, at.as_deref())
                    })());
                }
                Ok(Event::Cancel { execution, reply }) => {
                    let _ = reply.send(
                        self.store
                            .cancel(
                                execution,
                                (self.now)().timestamp(),
                                launcher.dispatch_is_fenced(),
                            )
                            .map_err(Into::into),
                    );
                }
                Ok(Event::Resolve {
                    execution,
                    actor,
                    independent_verification,
                    reply,
                }) => {
                    let _ = reply.send(self.resolve(
                        launcher,
                        execution,
                        &actor,
                        independent_verification.as_deref(),
                    ));
                }
                Ok(Event::Inspect { query, reply }) => {
                    let _ = reply.send(crate::control::inspect(&self.store, query, (self.now)()));
                }
                Ok(Event::Open { execution, reply }) => {
                    let _ = reply.send((|| {
                        let row = self
                            .store
                            .execution(execution)?
                            .context("execution not found")?;
                        ensure!(
                            row.terminal_ref.is_some(),
                            "no existing Desktop terminal for this execution"
                        );
                        launcher.focus(&self.store, &row)
                    })());
                }
                Ok(Event::Pause { reply }) => {
                    let result = if self.paused {
                        Ok(())
                    } else {
                        self.store.set_mode(Mode::Running, Mode::Paused)
                    };
                    let failed = result.is_err();
                    self.paused = true;
                    let _ = reply.send(result);
                    ensure!(
                        !failed,
                        "could not persist maintenance pause; scheduler stopped"
                    );
                }
                Ok(Event::Wake) | Err(RecvTimeoutError::Timeout) => {}
                Ok(Event::Shutdown) | Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
        }
    }

    fn timeout(&self) -> Duration {
        if self.paused {
            return WALL_GUARD;
        }
        let now = (self.now)();
        self.timers
            .values()
            .map(|timer| (timer.due - now).to_std().unwrap_or_default())
            .min()
            .unwrap_or(WALL_GUARD)
            .min(WALL_GUARD)
    }

    fn deploy(&mut self, alias: &str, checkout: &Path) -> Result<Deployment> {
        let candidate = read_committed(alias, checkout)?;
        let routines: Vec<_> = candidate
            .definitions
            .into_iter()
            .map(|(id, definition)| {
                let schedule = self
                    .timers
                    .get(&id)
                    .filter(|old| old.definition.schedule == definition.schedule)
                    .map_or_else(
                        || definition.schedule.to_string(),
                        |old| old.row.definition.schedule.clone(),
                    );
                store::Definition {
                    name: id.name().into(),
                    schedule,
                    timezone: definition.timezone.to_string(),
                    body: definition.markdown,
                }
            })
            .collect();
        let (changes, replacement) = self
            .store
            .deploy_prepared(
                store::Snapshot {
                    alias,
                    repository: &candidate.common_dir,
                    revision: &candidate.revision,
                    routines: &routines,
                },
                || (self.now)().timestamp(),
                |rows| {
                    rows.into_iter()
                        .map(Timer::load)
                        .collect::<Result<Vec<_>>>()
                },
            )
            .with_context(|| format!("source {alias} revision {}", candidate.revision))?;
        self.timers.retain(|id, _| id.source() != alias);
        self.timers.extend(replacement);
        Ok(Deployment {
            revision: candidate.revision,
            changes,
        })
    }

    fn dispatch_due(&mut self, launcher: &mut impl Launcher) -> Result<()> {
        for (id, timer) in &mut self.timers {
            let mut now = (self.now)();
            let future_checkpoint = timer
                .row
                .checkpoint
                .and_then(|tick| DateTime::from_timestamp(tick, 0))
                .filter(|&tick| tick > now);
            if let Some(checkpoint) = future_checkpoint {
                if !timer.reported_future_checkpoint {
                    launcher.schedule_deferred(id, checkpoint, timer.due);
                }
                timer.reported_future_checkpoint = true;
                continue;
            }
            timer.reported_future_checkpoint = false;
            while timer.due <= now {
                let tick = latest_tick(&timer.definition, now)?;
                let next = next_tick(&timer.definition, tick)?;
                let stale = |at: DateTime<Utc>| {
                    (at - tick)
                        .to_std()
                        .is_ok_and(|age| age > timer.definition.max_lateness)
                };
                let prepared = !stale(now);
                let prompt = prepared.then(|| prepare_scheduled(&timer.definition, tick));
                let rendered = prompt.as_ref().and_then(|attempt| attempt.as_ref().ok());
                let digest = rendered.map(prompt_digest);
                // Recheck after rendering and acquiring the writer lock. If
                // the chosen tick changed, discard it instead of consuming it.
                let claim = self.store.claim_prepared(
                    store_id(id),
                    timer.row.generation,
                    digest
                        .as_deref()
                        .zip(rendered.map(|prompt| &prompt.context)),
                    || {
                        now = (self.now)();
                        let stale = stale(now);
                        (tick <= now && now < next && (prepared || stale)).then_some((
                            Trigger::Scheduled {
                                tick: tick.timestamp(),
                                stale,
                            },
                            now.timestamp(),
                        ))
                    },
                )?;
                let Some(claim) = claim else { continue };
                timer.due = next;
                if matches!(
                    claim,
                    Claim::Claimed(_) | Claim::SkippedOverlap { .. } | Claim::SkippedStale(_)
                ) {
                    timer.row.checkpoint = Some(tick.timestamp());
                }
                if let Claim::Claimed(execution) = claim {
                    hand_off(
                        &mut self.store,
                        launcher,
                        id,
                        timer,
                        execution,
                        prompt.expect("fresh claims have a render attempt"),
                        now,
                    )?;
                }
                // One decision per routine per pass. The event loop rechecks
                // time immediately if the next deadline is already due.
                break;
            }
        }
        Ok(())
    }

    fn manual(
        &mut self,
        launcher: &mut impl Launcher,
        id: &RoutineId,
        at: Option<&str>,
    ) -> Result<ManualOutcome> {
        let invoked_at = (self.now)();
        let timer = self.timers.get(id).context("routine is not deployed")?;
        let reference = at
            .map(|at| parse_at(at, timer.definition.timezone))
            .transpose()?
            .unwrap_or(invoked_at);
        let prompt = prepare_manual(&timer.definition, reference, None);
        let rendered = prompt.as_ref().ok();
        let digest = rendered.map(prompt_digest);
        let mut now = invoked_at;
        let claim = self.store.claim_prepared(
            store_id(id),
            timer.row.generation,
            digest
                .as_deref()
                .zip(rendered.map(|prompt| &prompt.context)),
            || {
                now = (self.now)();
                Some((
                    Trigger::Manual {
                        reference_at: reference.timestamp(),
                    },
                    now.timestamp(),
                ))
            },
        )?;
        match claim {
            Some(Claim::Blocked(id)) => Ok(ManualOutcome::Blocked(id)),
            Some(Claim::Claimed(execution)) => {
                hand_off(&mut self.store, launcher, id, timer, execution, prompt, now)
            }
            _ => unreachable!("manual claims cannot consume a tick"),
        }
    }
}

fn store_id(id: &RoutineId) -> store::RoutineId<'_> {
    store::RoutineId {
        source: id.source(),
        name: id.name(),
    }
}

pub(crate) fn prompt_digest(prompt: &PreparedPrompt) -> String {
    format!("sha256:{:x}", Sha256::digest(prompt.prompt.as_bytes()))
}

fn hand_off(
    store: &mut Store,
    launcher: &mut impl Launcher,
    id: &RoutineId,
    timer: &Timer,
    execution: i64,
    prompt: Result<PreparedPrompt>,
    now: DateTime<Utc>,
) -> Result<ManualOutcome> {
    let diagnostic;
    let (detail, unresolved) = match prompt {
        Ok(prompt) => {
            match launcher.launch(Launch {
                execution,
                id,
                definition: &timer.definition,
                prompt: &prompt,
            }) {
                Ok(()) => return Ok(ManualOutcome::HandedOff(execution)),
                Err(LaunchFailure::NotStarted) => ("launcher confirmed non-start", false),
                Err(LaunchFailure::Rejected(detail)) => (detail, false),
                Err(LaunchFailure::Uncertain) => ("launcher could not confirm non-start", true),
            }
        }
        Err(error) => {
            diagnostic = failure_detail(id.name(), &timer.definition, &error);
            (diagnostic.as_str(), false)
        }
    };
    store.record_next(
        execution,
        now.timestamp(),
        EventKind::Transition {
            to: Status::Failed,
            unresolved,
        },
        detail,
    )?;
    Ok(if unresolved {
        ManualOutcome::Unresolved(execution)
    } else {
        ManualOutcome::Failed(execution)
    })
}

#[cfg(test)]
mod tests;
