//! Offline notification policy. No scheduler or native delivery side effects.

use crate::{
    definition::RoutineId,
    interactive::DESKTOP_NOT_RUNNING,
    store::{Execution, Notice, Status, StoredEvent},
};

const REMINDER_SECONDS: i64 = 8 * 60 * 60;
const ID_COMPONENT_LIMIT: usize = 48;

#[derive(Clone, Copy)]
pub enum Failure {
    Terminal,
    DesktopNotRunning,
    Interrupted,
    StartupTimeout,
    HeadlessTimeout,
    UncertainStop,
}

impl Failure {
    /// `event` must come from this execution's history, not a guest report.
    pub fn from_finalized(execution: &Execution, event: &StoredEvent) -> Option<Self> {
        if execution.status != Status::Failed || execution.finalized_at != Some(event.at) {
            return None;
        }
        // Match known durable reasons exactly; never forward stored detail as text.
        match (event.kind.as_str(), event.detail.as_str()) {
            ("failed_unresolved", _) => Some(Self::UncertainStop),
            ("failed", DESKTOP_NOT_RUNNING) => Some(Self::DesktopNotRunning),
            ("failed", "interactive startup timed out before allocation") => {
                Some(Self::StartupTimeout)
            }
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

fn bounded_component(component: &str) -> String {
    if component.len() > ID_COMPONENT_LIMIT {
        // RoutineId guarantees ASCII, so the byte boundary is safe.
        format!("{}...", &component[..ID_COMPONENT_LIMIT - 3])
    } else {
        component.into()
    }
}
