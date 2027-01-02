//! Notification policy and delivery from committed scheduler state.

use std::io::{Write, stderr};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::with_native;

use crate::{
    definition::RoutineId,
    interactive::DESKTOP_NOT_RUNNING,
    store::{Execution, Notice, Status, Store, StoredEvent},
};

const REMINDER_SECONDS: i64 = 8 * 60 * 60;
const RECENT_SECONDS: i64 = 24 * 60 * 60;
const ID_COMPONENT_LIMIT: usize = 48;

#[derive(Clone, Copy)]
pub enum Failure {
    Terminal,
    DesktopNotRunning,
    Interrupted,
    StartupTimeout,
    HeadlessTimeout,
    HandoffTimeout,
    UncertainStart,
    UncertainStop,
}

impl Failure {
    /// `event` must come from this execution's history, not a guest report.
    pub fn from_finalized(execution: &Execution, event: &StoredEvent) -> Option<Self> {
        if execution.status != Status::Failed || execution.finalized_at != Some(event.at) {
            return None;
        }
        Self::from_transition(&event.kind, &event.detail)
    }

    fn from_transition(kind: &str, detail: &str) -> Option<Self> {
        // Match known host reasons exactly. Never forward stored detail as text.
        match (kind, detail) {
            ("failed", DESKTOP_NOT_RUNNING) => Some(Self::DesktopNotRunning),
            (
                "failed" | "failed_unresolved",
                "interactive startup timed out before allocation"
                | "interactive startup timed out"
                | "Pi runtime attachment timed out"
                | "headless startup timed out",
            ) => Some(Self::StartupTimeout),
            ("failed" | "failed_unresolved", "headless runtime timed out") => {
                Some(Self::HeadlessTimeout)
            }
            ("failed" | "failed_unresolved", "interactive worktree handoff timed out") => {
                Some(Self::HandoffTimeout)
            }
            (
                "failed",
                "restart: no launch intent"
                | "restart: external launch was not reserved"
                | "restart: original guest interrupted and verified absent"
                | "headless interrupted: original guest verified absent"
                | "interactive interrupted: original guest verified absent",
            ) => Some(Self::Interrupted),
            (
                "failed_unresolved",
                "launcher could not confirm non-start"
                | "Desktop allocation or grant uncertain"
                | "restart: launch remains unconfirmed",
            ) => Some(Self::UncertainStart),
            ("failed_unresolved", _) => Some(Self::UncertainStop),
            ("failed", _) => Some(Self::Terminal),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
pub struct Wait {
    /// Durable identity of the genuine wait entry, not the current poll or turn.
    pub episode: i64,
    /// UTC Unix seconds at entry.
    pub since: i64,
}

impl Wait {
    /// Use a fresh execution and its sequence-ordered history. Waiting is a
    /// lifecycle transition, not an inference from an idle or moving terminal.
    pub fn current(execution: &Execution, history: &[StoredEvent]) -> Option<Self> {
        if execution.status != Status::Waiting {
            return None;
        }
        let entry = history.iter().rfind(|event| event.kind == "waiting")?;
        Some(Self {
            episode: entry.sequence,
            since: entry.at,
        })
    }
}

pub enum Event {
    Failure(Failure),
    /// A skipped scheduled tick. Deduplicate and display against the blocker.
    Overlap {
        blocked_by: i64,
    },
    WaitEntered(Wait),
    /// Pass only the current genuine wait from fresh state, or `None` after
    /// resume, cancellation or finalization. Never pass a captured timer snapshot.
    CheckReminder(Option<Wait>),
    Started,
    Succeeded,
    SkippedStale,
    Cancelled,
    WorktreeHandoff,
}

pub struct Alert {
    execution: i64,
    notice: Notice,
    text: String,
}

impl Alert {
    pub fn execution(&self) -> i64 {
        self.execution
    }

    pub fn notice(&self) -> Notice {
        self.notice
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Claim the attempt before sending. A denied or ambiguous delivery consumes
    /// the claim; callers must report it separately from execution outcomes.
    pub fn attempt<E>(
        &self,
        claim: impl FnOnce(i64, Notice) -> anyhow::Result<bool>,
        send: impl FnOnce(&str) -> Result<(), E>,
    ) -> anyhow::Result<Attempt<E>> {
        if !claim(self.execution, self.notice)? {
            return Ok(Attempt::Duplicate);
        }
        Ok(match send(&self.text) {
            Ok(()) => Attempt::Delivered,
            Err(error) => Attempt::DeliveryFailed(error),
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Attempt<E> {
    Duplicate,
    Delivered,
    DeliveryFailed(E),
}

/// Produce a candidate using UTC Unix seconds supplied by the caller. The
/// qualified ID is validated before it reaches this boundary.
pub fn decide(id: &RoutineId, execution: i64, event: Event, now: i64) -> Option<Alert> {
    let (execution, notice, reason) = match event {
        Event::Failure(failure) => {
            let reason = match failure {
                Failure::Terminal => "execution failed",
                Failure::DesktopNotRunning => DESKTOP_NOT_RUNNING,
                Failure::Interrupted => "execution interrupted",
                Failure::StartupTimeout => "startup timed out",
                Failure::HeadlessTimeout => "headless execution timed out",
                Failure::HandoffTimeout => "worktree handoff timed out",
                Failure::UncertainStart => "launch could not be confirmed",
                Failure::UncertainStop => "stop could not be confirmed",
            };
            (execution, Notice::Failure, reason)
        }
        Event::Overlap { blocked_by } => {
            (blocked_by, Notice::Overlap, "skipped an overlapping tick")
        }
        Event::WaitEntered(wait) => (execution, Notice::Wait(wait.episode), "needs input"),
        Event::CheckReminder(Some(wait)) if now.saturating_sub(wait.since) >= REMINDER_SECONDS => (
            execution,
            Notice::Reminder(wait.episode),
            "still needs input",
        ),
        Event::CheckReminder(_)
        | Event::Started
        | Event::Succeeded
        | Event::SkippedStale
        | Event::Cancelled
        | Event::WorktreeHandoff => return None,
    };
    Some(Alert {
        execution,
        notice,
        text: format!(
            "{}:{} · #{execution} — {reason}",
            bounded_component(id.source()),
            bounded_component(id.name())
        ),
    })
}

/// Dispatch committed candidates using the caller's clock and sink. Delivery and
/// ledger errors are reported separately and never mutate execution state.
/// `running` is checked between attempts so shutdown does not drain a backlog.
/// Returns the next UTC check needed if no other connection writes to the store.
pub fn dispatch_pending<E>(
    store: &mut Store,
    now: i64,
    mut running: impl FnMut() -> bool,
    mut send: impl FnMut(&str) -> Result<(), E>,
) -> anyhow::Result<Option<i64>> {
    let mut next = None::<i64>;
    let mut recheck = |at| next = Some(next.map_or(at, |previous| previous.min(at)));
    for candidate in store.pending_notices(now.saturating_sub(RECENT_SECONDS))? {
        if !running() {
            break;
        }
        let execution = candidate.execution;
        let Ok(id) = RoutineId::new(&candidate.source, &candidate.name) else {
            let _ = writeln!(
                stderr(),
                "Invalid notification routine ID for execution #{execution}"
            );
            continue;
        };
        let event = match candidate.notice {
            Notice::Wait(episode) => Event::WaitEntered(Wait {
                episode,
                since: candidate.at,
            }),
            Notice::Reminder(episode) => {
                // The initial attempt may have occurred late after an outage.
                let due = candidate.at.saturating_add(REMINDER_SECONDS);
                if now < due {
                    recheck(due);
                    continue;
                }
                Event::CheckReminder(Some(Wait {
                    episode,
                    since: candidate.at,
                }))
            }
            Notice::Overlap => Event::Overlap {
                blocked_by: execution,
            },
            Notice::Failure => {
                let Some(failure) = candidate
                    .failure
                    .as_ref()
                    .and_then(|(kind, detail)| Failure::from_transition(kind, detail))
                else {
                    continue;
                };
                Event::Failure(failure)
            }
        };
        let Some(alert) = decide(&id, execution, event, now) else {
            continue;
        };
        let delivered = match alert.attempt(
            |execution, notice| Ok(store.begin_notice(execution, notice, now)?),
            &mut send,
        ) {
            Ok(Attempt::Duplicate) => continue,
            Ok(Attempt::Delivered) => true,
            Ok(Attempt::DeliveryFailed(_)) => {
                let _ = writeln!(
                    stderr(),
                    "Notification delivery failed for execution #{execution}"
                );
                false
            }
            Err(_) => {
                let _ = writeln!(
                    stderr(),
                    "Could not claim notification for execution #{execution}"
                );
                recheck(now.saturating_add(1));
                continue;
            }
        };
        if matches!(alert.notice(), Notice::Wait(_)) {
            recheck(now.saturating_add(REMINDER_SECONDS));
        }
        if !matches!(
            store.finish_notice(execution, alert.notice(), delivered),
            Ok(true)
        ) {
            let _ = writeln!(
                stderr(),
                "Could not record notification delivery result for execution #{execution}"
            );
        }
    }
    Ok(next)
}

fn bounded_component(component: &str) -> String {
    if component.len() > ID_COMPONENT_LIMIT {
        // RoutineId guarantees ASCII, so the byte boundary is safe.
        format!("{}...", &component[..ID_COMPONENT_LIMIT - 3])
    } else {
        component.into()
    }
}
