//! Assignment-scoped receiver. Launcher/monitor adapters are intentionally separate:
//! only an independently correlated host observer can supply lifecycle inputs.

mod channel;
pub use channel::Channel;
use channel::{Report, TURNS};

use super::{EventKind, Status, Store, read_execution};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior::Immediate, params};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Copy, Debug, Serialize)]
pub enum Signal {
    /// Observer has verified the process and the session (e.g. correlated RPC get_state).
    Attached,
    Start(u32),
    /// Independent notification that the named tool completed in this turn.
    ResultReady(u32),
    End {
        turn: u32,
        clean: bool,
    },
    Question,
    Resume,
    /// A correlated Pi trust dialog is actually blocked, not a pre-trust hook.
    TrustWait,
    /// The observed trust dialog ended; this does not assert approval.
    TrustResume,
    /// Final agent settle, not an idle indicator or intermediate retry. An adapter
    /// must withhold this event until it can rule out a runtime handoff.
    Settled {
        clean: bool,
    },
    /// Independently recognized same-assignment runtime replacement. Retires
    /// this channel before any replacement is installed; never authorizes replay.
    Handoff,
    /// Independent process identity is gone; `clean` additionally requires a known zero exit.
    Exited {
        clean: bool,
    },
    /// Missing lifecycle stream or unverifiable process; no confirmed exit.
    Lost,
    StartupTimeout,
    HandoffTimeout,
    AttachmentTimeout,
}

impl Signal {
    fn lost_evidence(self) -> bool {
        matches!(
            self,
            Self::Lost | Self::StartupTimeout | Self::HandoffTimeout | Self::AttachmentTimeout
        )
    }
}

#[derive(Serialize)]
pub struct Observation<'a> {
    /// Stable, consecutive, one-based sequence assigned by the trusted adapter,
    /// continuous across handoff and retries. Retry with the original timestamp.
    pub sequence: i64,
    pub at: i64,
    pub session: Option<&'a str>,
    pub signal: Signal,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Applied {
    Recorded,
    Duplicate,
    Disarmed,
    RejectedEvidence,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timing {
    pub first_work_at: Option<i64>,
    /// Closed spans through the latest durable observation (not a live timer).
    pub active_seconds: i64,
    pub waiting_seconds: i64,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Phase {
    Unknown,
    Active,
    Waiting,
}

#[derive(Serialize, Deserialize)]
struct State {
    loader: String,
    interactive: bool,
    attached: bool,
    session: Option<String>,
    handoff: bool,
    records: Vec<Report>,
    open_turn: bool,
    early_report: Option<Report>,
    pending: Option<Report>,
    fault: bool,
    ended: bool,
    question: bool,
    discard_turn_result: bool,
    awaiting_exit: bool,
    next: i64,
    last_at: i64,
    phase: Phase,
    timing: Timing,
    #[serde(default)]
    startup_deadline: Option<i64>,
    #[serde(default)]
    trust_since: Option<i64>,
    #[serde(default)]
    runtime_limit: Option<i64>,
    #[serde(default)]
    runtime_deadline: Option<i64>,
}

impl State {
    fn new(interactive: bool, at: i64, loader: String) -> Self {
        Self {
            loader,
            interactive,
            attached: false,
            session: None,
            handoff: false,
            records: Vec::new(),
            open_turn: false,
            early_report: None,
            pending: None,
            fault: false,
            ended: false,
            question: false,
            discard_turn_result: false,
            awaiting_exit: false,
            next: 1,
            last_at: at,
            phase: Phase::Unknown,
            timing: Timing::default(),
            startup_deadline: Some(at.saturating_add(600)),
            trust_since: None,
            runtime_limit: None,
            runtime_deadline: None,
        }
    }

    fn advance(&mut self, at: i64, gap: bool) {
        let seconds = if gap {
            0
        } else {
            at.saturating_sub(self.last_at)
        };
        let total = match self.phase {
            Phase::Active => Some(&mut self.timing.active_seconds),
            Phase::Waiting => Some(&mut self.timing.waiting_seconds),
            Phase::Unknown => None,
        };
        if let Some(total) = total {
            *total = total.saturating_add(seconds);
        }
        self.last_at = at;
        self.next += 1;
    }

    fn current_turn(&self) -> u32 {
        self.records.len() as u32 + 1
    }

    fn check_turn(&self, turn: u32) -> Result<()> {
        ensure!(
            self.open_turn && turn == self.current_turn(),
            "stale or unexpected outcome turn"
        );
        Ok(())
    }

    fn verify_seal(channel: &Channel, turn: u32) -> Result<Report> {
        let seal = channel.seal(turn)?.context("missing outcome turn seal")?;
        let report = channel.report(turn)?;
        ensure!(
            seal == Report::Invalid
                || report == Some(seal) && seal != Report::NoResult
                || seal == Report::NoResult && report.is_none(),
            "conflicting outcome report and seal"
        );
        Ok(seal)
    }

    fn verify_prefix(&self, channel: &Channel) -> Result<()> {
        for (index, expected) in self.records.iter().enumerate() {
            ensure!(
                Self::verify_seal(channel, index as u32 + 1)? == *expected,
                "outcome journal changed"
            );
        }
        Ok(())
    }

    fn work(&mut self) -> Decision {
        self.phase = Phase::Active;
        Decision::transition(Status::Working, "work")
    }

    fn wait(&mut self) -> Decision {
        if self.interactive {
            self.question = true;
            self.phase = Phase::Waiting;
            Decision::transition(Status::Waiting, "attention")
        } else {
            Decision::fail("headless attention", true)
        }
    }

    fn observe(
        &mut self,
        current: Status,
        channel: &Channel,
        input: &Observation<'_>,
    ) -> Result<Decision> {
        use Signal::*;
        if let Attached = input.signal {
            ensure!(!self.attached, "outcome channel already attached");
            let session = input
                .session
                .context("attachment requires a verified session")?;
            ensure!(
                self.session.as_deref().is_none_or(|id| id == session),
                "replacement session identity mismatch"
            );
            channel.ready(session)?;
            self.session = Some(session.into());
            self.attached = true;
            return Ok(Decision::note("attached"));
        }
        ensure!(
            input.session == self.session.as_deref(),
            "stale outcome session"
        );
        match input.signal {
            TrustWait => {
                ensure!(
                    self.interactive
                        && self
                            .startup_deadline
                            .is_none_or(|deadline| input.at < deadline)
                        && !self.open_turn
                        && !self.question
                        && self.trust_since.is_none()
                        && current != Status::Stopping,
                    "unexpected project trust wait"
                );
                self.trust_since = Some(input.at);
                self.phase = Phase::Waiting;
                return Ok(Decision::transition(
                    Status::Waiting,
                    "project trust dialog",
                ));
            }
            TrustResume => {
                ensure!(
                    current == Status::Waiting,
                    "project trust dialog is not active"
                );
                let since = self
                    .trust_since
                    .take()
                    .context("project trust dialog was not observed")?;
                self.startup_deadline = self
                    .startup_deadline
                    .map(|deadline| deadline.saturating_add(input.at.saturating_sub(since)));
                self.phase = Phase::Unknown;
                let status = if self.timing.first_work_at.is_some() {
                    Status::Working
                } else {
                    Status::Starting
                };
                return Ok(Decision::transition(status, "project trust dialog ended"));
            }
            Lost => return Ok(Decision::fail("lifecycle observation lost", true)),
            StartupTimeout => {
                ensure!(
                    self.trust_since.is_none()
                        && self
                            .startup_deadline
                            .is_some_and(|deadline| input.at >= deadline),
                    "startup budget has not expired"
                );
                let detail = if self.interactive {
                    "interactive startup timed out"
                } else {
                    "headless startup timed out"
                };
                return Ok(Decision::fail(detail, true));
            }
            AttachmentTimeout => {
                return Ok(Decision::fail("Pi runtime attachment timed out", true));
            }
            HandoffTimeout => {
                return Ok(Decision::fail(
                    "interactive worktree handoff timed out",
                    true,
                ));
            }
            Exited { clean } => {
                if current == Status::Stopping {
                    return Ok(Decision::transition(Status::Cancelled, "exit confirmed"));
                }
                if self.handoff {
                    return Ok(Decision::note("retired handoff process exited"));
                }
                return Ok(if clean && self.awaiting_exit && !self.open_turn {
                    if self.verify_prefix(channel).is_ok() {
                        Decision::transition(Status::Succeeded, "clean exit")
                    } else {
                        Decision::invalid(false)
                    }
                } else {
                    Decision::fail("process exited without clean completion", false)
                });
            }
            _ => ensure!(
                self.attached && current != Status::Stopping,
                "outcome lifecycle not active"
            ),
        }
        if self.awaiting_exit {
            return Ok(Decision::fail("continued before headless exit", true));
        }
        Ok(match input.signal {
            Start(turn) => {
                ensure!(
                    !self.open_turn && turn == self.current_turn(),
                    "stale or unexpected turn start"
                );
                if turn > TURNS {
                    return Ok(Decision::invalid(true));
                }
                self.open_turn = true;
                self.early_report = None;
                self.discard_turn_result = false;
                ensure!(
                    self.trust_since.is_none(),
                    "turn began before the observed trust wait ended"
                );
                if self.timing.first_work_at.is_none() {
                    self.timing.first_work_at = Some(input.at);
                    self.runtime_deadline = self
                        .runtime_limit
                        .map(|limit| input.at.saturating_add(limit));
                }
                self.startup_deadline = None;
                if self.question {
                    Decision::note("turn while waiting")
                } else {
                    self.work()
                }
            }
            ResultReady(turn) => {
                self.check_turn(turn)?;
                if self.early_report.is_some() || self.pending.is_some() {
                    return Ok(Decision::invalid(true));
                }
                match channel.report(turn) {
                    Ok(Some(
                        report @ (Report::Success | Report::Failure | Report::NeedsAttention),
                    )) => {
                        self.early_report = Some(report);
                        if report == Report::NeedsAttention && !self.discard_turn_result {
                            self.wait()
                        } else {
                            Decision::note("report provisional")
                        }
                    }
                    _ => Decision::invalid(true),
                }
            }
            End { turn, clean } => {
                self.check_turn(turn)?;
                let Ok(seal) = Self::verify_seal(channel, turn) else {
                    return Ok(Decision::invalid(true));
                };
                if seal == Report::Invalid || self.early_report.is_some_and(|report| report != seal)
                {
                    return Ok(Decision::invalid(true));
                }
                self.records.push(seal);
                self.open_turn = false;
                self.ended = true;
                // A later clean retry can recover a pre-report error. A fault
                // during or after the turn that reported cannot be recovered.
                self.fault = !clean || self.fault && self.pending.is_some();
                if seal == Report::Failure || !self.discard_turn_result && seal != Report::NoResult
                {
                    if self.pending.replace(seal).is_some() {
                        return Ok(Decision::invalid(true));
                    }
                    if seal == Report::NeedsAttention && self.early_report.is_none() {
                        return Ok(self.wait());
                    }
                }
                Decision::note(if clean { "turn ended" } else { "turn failed" })
            }
            Question => self.wait(),
            Resume => {
                ensure!(
                    self.question && current == Status::Waiting,
                    "outcome is not waiting"
                );
                if self.pending != Some(Report::Failure) {
                    self.pending = None;
                }
                self.question = false;
                if self.open_turn {
                    let Ok(started) = channel.report_started(self.current_turn()) else {
                        return Ok(Decision::invalid(true));
                    };
                    if self.early_report.is_some() && !started {
                        return Ok(Decision::invalid(true));
                    }
                    self.discard_turn_result |= started;
                }
                self.work()
            }
            Settled { clean } => {
                if !clean || self.fault {
                    Decision::fail("agent aborted or errored", !self.interactive)
                } else if self.open_turn || !self.ended || self.verify_prefix(channel).is_err() {
                    Decision::invalid(true)
                } else {
                    self.ended = false;
                    match self.pending.take() {
                        Some(Report::Failure) => {
                            Decision::fail("reported failure", !self.interactive)
                        }
                        Some(Report::Success) if !self.question => {
                            if self.interactive {
                                Decision::transition(
                                    Status::Succeeded,
                                    "reported success and clean settle",
                                )
                            } else {
                                self.awaiting_exit = true;
                                self.phase = Phase::Unknown;
                                Decision::note("awaiting clean exit")
                            }
                        }
                        None if !self.interactive => Decision::fail("missing outcome report", true),
                        _ => self.wait(),
                    }
                }
            }
            Handoff => {
                if self.fault {
                    return Ok(Decision::fail(
                        "turn failed before handoff",
                        !self.interactive,
                    ));
                }
                self.handoff = true;
                self.phase = Phase::Unknown;
                Decision::note("handoff")
            }
            Attached
            | Lost
            | StartupTimeout
            | HandoffTimeout
            | AttachmentTimeout
            | Exited { .. }
            | TrustWait
            | TrustResume => unreachable!(),
        })
    }
}

struct Decision {
    status: Option<Status>,
    detail: &'static str,
    unresolved: bool,
    invalid: bool,
}

impl Decision {
    fn note(detail: &'static str) -> Self {
        Self {
            status: None,
            detail,
            unresolved: false,
            invalid: false,
        }
    }

    fn transition(status: Status, detail: &'static str) -> Self {
        Self {
            status: Some(status),
            ..Self::note(detail)
        }
    }

    fn fail(detail: &'static str, unresolved: bool) -> Self {
        Self {
            unresolved,
            ..Self::transition(Status::Failed, detail)
        }
    }

    fn invalid(unresolved: bool) -> Self {
        Self {
            invalid: true,
            ..Self::fail(
                "invalid outcome evidence; verify armed channel and turn sequence",
                unresolved,
            )
        }
    }
}

impl Store {
    /// Arm only an assignment with freshly authorized launch intent. This
    /// creates files, not a process, and never authorizes a prompt on restart.
    pub fn arm_outcomes(&mut self, id: i64, mount: &Path) -> Result<Channel> {
        let tx = self.0.transaction_with_behavior(Immediate)?;
        let execution = tx.query_row(
            "SELECT * FROM executions WHERE id = ?1",
            [id],
            read_execution,
        )?;
        let intent = execution
            .intent_at
            .context("assignment has no launch intent")?;
        ensure!(
            execution.status == Status::Starting && load(&tx, id)?.is_none(),
            "assignment cannot be armed"
        );
        let definition = crate::definition::parse(execution.definition.body.as_bytes())?;
        let runtime_limit = definition.timeout.map(|duration| {
            // Lifecycle observations and deadlines use whole UTC seconds.
            let seconds = duration.as_secs() + u64::from(duration.subsec_nanos() > 0);
            i64::try_from(seconds).expect("validated headless duration")
        });
        check_mount(&tx, mount)?;
        let channel = Channel::create(mount)?;
        tx.execute(
            "INSERT INTO outcome_receivers VALUES (?1, ?2, ?3)",
            params![
                id,
                channel.token,
                serde_json::to_string(&State {
                    startup_deadline: Some(execution.claimed_at.saturating_add(600)),
                    runtime_limit,
                    ..State::new(definition.interactive, intent, channel.loader.clone())
                })?
            ],
        )?;
        tx.commit()?;
        Ok(channel)
    }

    /// Only a pre-arm rejection may finish an unowned assignment. Serialize
    /// with arming so a competing launch callback cannot release its claim.
    #[cfg(target_os = "macos")]
    pub(crate) fn reject_unarmed(&mut self, id: i64, at: i64, detail: &str) -> Result<()> {
        let tx = self.0.transaction_with_behavior(Immediate)?;
        if status(&tx, id)? == Status::Starting && load(&tx, id)?.is_none() {
            Self::stage_next(
                &tx,
                id,
                None,
                at,
                EventKind::Transition {
                    to: Status::Failed,
                    unresolved: false,
                },
                detail,
                false,
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Reopen host state without rearming. If the last collector died after the
    /// DB commit but before the disarm marker, repair the marker before returning.
    pub fn reopen_outcomes(&mut self, id: i64, mount: &Path) -> Result<Channel> {
        let tx = self.0.transaction_with_behavior(Immediate)?;
        let (token, state) = load(&tx, id)?.context("assignment has no outcome channel")?;
        check_mount(&tx, mount)?;
        let channel = Channel::reopen(mount, state.loader, token)?;
        if state.handoff || !status(&tx, id)?.active() {
            channel.disarm()?;
        } else {
            channel.publish()?;
        }
        tx.commit()?;
        Ok(channel)
    }

    /// Only after independently identifying the same logical session through a
    /// handoff. No new prompt or launch intent. A fresh channel is one-use again.
    pub fn replace_outcomes(&mut self, id: i64, old: &Channel) -> Result<Channel> {
        let tx = self.0.transaction_with_behavior(Immediate)?;
        let (token, state) = load(&tx, id)?.context("assignment has no outcome channel")?;
        let status = status(&tx, id)?;
        ensure!(
            token == old.token && state.handoff && status.active() && status != Status::Stopping,
            "no pending handoff for this channel"
        );
        old.disarm()?;
        let channel = old.replacement(
            state
                .session
                .as_deref()
                .context("handoff has no verified session")?,
        )?;
        let replacement = State {
            session: state.session,
            next: state.next,
            timing: state.timing,
            question: state.question,
            startup_deadline: state.startup_deadline,
            ..State::new(state.interactive, state.last_at, state.loader)
        };
        tx.execute(
            "UPDATE outcome_receivers SET channel = ?2, state = ?3 WHERE execution = ?1",
            params![id, channel.token, serde_json::to_string(&replacement)?],
        )?;
        tx.commit()?;
        // Publish the replacement only after its binding is durable. Reopen can
        // finish publication if the collector is interrupted here.
        let published = self.reopen_outcomes(id, &old.mount)?;
        ensure!(
            published.token == channel.token,
            "outcome binding changed during handoff"
        );
        Ok(published)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn outcome_cursor(&self, id: i64) -> Result<Option<(i64, i64, bool)>> {
        Ok(load(&self.0, id)?
            .map(|(_, state)| (state.next, state.last_at, state.trust_since.is_some())))
    }

    /// Persisted startup budget. A recognized trust dialog suspends it until
    /// explicitly observed to end; a generic terminal status cannot do so.
    pub fn outcome_startup_deadline(&self, id: i64) -> Result<Option<i64>> {
        Ok(load(&self.0, id)?.and_then(|(_, state)| {
            if state.trust_since.is_some() {
                None
            } else {
                state.startup_deadline
            }
        }))
    }

    pub fn outcome_runtime_deadline(&self, id: i64) -> Result<Option<i64>> {
        Ok(load(&self.0, id)?.and_then(|(_, state)| state.runtime_deadline))
    }

    pub fn outcome_timing(&self, id: i64) -> Result<Option<Timing>> {
        Ok(load(&self.0, id)?.map(|(_, state)| state.timing))
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn note_recovery_gap(&mut self, id: i64, at: i64) -> Result<()> {
        let tx = self.0.transaction_with_behavior(Immediate)?;
        let (_, mut state) = load(&tx, id)?.context("assignment has no outcome channel")?;
        if status(&tx, id)?.active() {
            // No evidence describes this span, so do not bill it as work or wait.
            state.last_at = state.last_at.max(at);
            tx.execute(
                "UPDATE outcome_receivers SET state = ?2 WHERE execution = ?1",
                params![id, serde_json::to_string(&state)?],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn inspect_outcomes(&self, id: i64, mount: &Path) -> Result<Channel> {
        let (token, state) = load(&self.0, id)?.context("assignment has no outcome channel")?;
        check_mount(&self.0, mount)?;
        Channel::reopen(mount, state.loader, token)
    }

    /// Atomically deduplicate, persist timing and record status. If writing the
    /// post-commit disarm marker fails, retry the same input or reopen; the DB
    /// state remains final and no further guest evidence can change it.
    pub fn record_outcome(
        &mut self,
        id: i64,
        channel: &Channel,
        input: Observation<'_>,
    ) -> Result<Applied> {
        self.record_outcome_inner(id, channel, input, None)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn record_interactive_outcome(
        &mut self,
        id: i64,
        channel: &Channel,
        input: Observation<'_>,
        cursor: Option<&str>,
    ) -> Result<Applied> {
        self.record_outcome_inner(id, channel, input, cursor)
    }

    fn record_outcome_inner(
        &mut self,
        id: i64,
        channel: &Channel,
        input: Observation<'_>,
        cursor: Option<&str>,
    ) -> Result<Applied> {
        ensure!(
            input.session.is_none_or(valid_session),
            "invalid session identifier"
        );
        let tx = self.0.transaction_with_behavior(Immediate)?;
        let (token, mut state) = load(&tx, id)?.context("assignment has no outcome channel")?;
        ensure!(token == channel.token, "stale outcome channel");
        let status = status(&tx, id)?;
        if !status.active() {
            channel.disarm()?;
            return Ok(Applied::Disarmed);
        }
        let serialized = serde_json::to_string(&(&channel.token, &input))?;
        if input.sequence > 0 && input.sequence < state.next {
            let previous: String = tx.query_row(
                "SELECT input FROM outcome_inputs WHERE execution = ?1 AND sequence = ?2",
                params![id, input.sequence],
                |row| row.get(0),
            )?;
            ensure!(previous == serialized, "conflicting outcome observation");
            if state.handoff {
                channel.disarm()?;
            }
            return Ok(Applied::Duplicate);
        }
        ensure!(
            input.sequence == state.next && input.sequence < i64::MAX && input.at >= state.last_at,
            "out-of-order outcome observation"
        );
        ensure!(
            !state.handoff
                || input.signal.lost_evidence()
                || matches!(input.signal, Signal::Exited { .. }),
            "retired outcome channel"
        );
        state.advance(input.at, input.signal.lost_evidence());
        let decision = state.observe(status, channel, &input)?;
        let turn = match input.signal {
            Signal::Start(turn) | Signal::End { turn, .. } | Signal::ResultReady(turn) => {
                Some(i64::from(turn))
            }
            _ => None,
        };
        let kind = match decision.status {
            Some(to) if to != status => EventKind::Transition {
                to,
                unresolved: decision.unresolved,
            },
            _ => EventKind::Observation("outcome"),
        };
        Self::stage_next(
            &tx,
            id,
            turn,
            input.at,
            kind,
            decision.detail,
            matches!(input.signal, Signal::TrustResume),
        )?;
        tx.execute(
            "INSERT INTO outcome_inputs VALUES (?1, ?2, ?3)",
            params![id, input.sequence, serialized],
        )?;
        tx.execute(
            "UPDATE outcome_receivers SET state = ?2 WHERE execution = ?1",
            params![id, serde_json::to_string(&state)?],
        )?;
        if let Some(cursor) = cursor {
            ensure!(
                state.interactive && status != Status::Stopping,
                "interactive cursor is no longer active"
            );
            tx.execute(
                "UPDATE executions SET monitor_cursor = ?2 WHERE id = ?1",
                params![id, cursor],
            )?;
        }
        tx.commit()?;
        if state.handoff || decision.status.is_some_and(|s| !s.active()) {
            channel.disarm()?;
        }
        Ok(if decision.invalid {
            Applied::RejectedEvidence
        } else {
            Applied::Recorded
        })
    }
}

fn load(conn: &Connection, execution: i64) -> Result<Option<(String, State)>> {
    let raw: Option<(String, String)> = conn
        .query_row(
            "SELECT channel, state FROM outcome_receivers WHERE execution = ?1",
            [execution],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    raw.map(|(token, json)| Ok((token, serde_json::from_str(&json)?)))
        .transpose()
}

fn status(conn: &Connection, id: i64) -> Result<Status> {
    Ok(
        conn.query_row("SELECT status FROM executions WHERE id = ?1", [id], |r| {
            Status::read(r, "status")
        })?,
    )
}

fn check_mount(conn: &Connection, mount: &Path) -> Result<()> {
    // Defense in depth: the launcher must separately verify the actual VM mount
    // set and keep other host state (including the control socket) outside it.
    let db = conn
        .path()
        .filter(|path| !path.is_empty())
        .context("expected a private database file")?;
    ensure!(
        !Path::new(db)
            .canonicalize()?
            .starts_with(mount.canonicalize()?),
        "outcome mount contains the host database"
    );
    Ok(())
}

fn valid_session(session: &str) -> bool {
    (1..=128).contains(&session.len())
        && session
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}
