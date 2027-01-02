use std::fmt::Write;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;

use super::Query;
use crate::{
    calendar::next_tick,
    definition::parse,
    store::{Execution, RoutineId, Store},
};

pub(crate) fn inspect(store: &Store, query: Query, now: DateTime<Utc>) -> Result<String> {
    let mut out = String::new();
    match query {
        Query::List => {
            for row in store.routines()? {
                let floor = row
                    .checkpoint
                    .unwrap_or(row.activated_at)
                    .max(row.activated_at);
                let floor =
                    DateTime::from_timestamp(floor, 0).context("invalid schedule checkpoint")?;
                let definition = parse(row.definition.body.as_bytes())?;
                let next = next_tick(&definition, floor)?.with_timezone(&definition.timezone);
                writeln!(
                    out,
                    "{}:{} revision={} schedule={} timezone={} next={}",
                    row.source,
                    row.definition.name,
                    row.revision,
                    row.definition.schedule,
                    definition.timezone,
                    next.to_rfc3339()
                )?;
            }
            if out.is_empty() {
                out.push_str("No deployed routines.\n");
            }
        }
        Query::Status => {
            writeln!(
                out,
                "Ledger mode: {} at {}",
                store.mode()?.label(),
                now.to_rfc3339()
            )?;
            let unsettled = store.unsettled()?;
            if unsettled.is_empty() {
                writeln!(out, "No active, waiting or unresolved executions.")?;
            }
            for row in unsettled {
                execution(&mut out, store, &row, now)?;
            }
            writeln!(out, "Recent settled failures (up to 10):")?;
            for row in store.history(None, true, 10)? {
                execution(&mut out, store, &row, now)?;
            }
        }
        Query::History(id) => {
            writeln!(out, "Execution history (latest 100):")?;
            let id = id.as_ref().map(|id| RoutineId {
                source: id.source(),
                name: id.name(),
            });
            for row in store.history(id, false, 100)? {
                execution(&mut out, store, &row, now)?;
            }
        }
        Query::Logs(id) => {
            let row = store.execution(id)?.context("execution not found")?;
            execution(&mut out, store, &row, now)?;
            let timezone = timezone(&row)?;
            writeln!(out, "Sanitized events (latest 200):")?;
            for event in store.recent_events(id, 200)? {
                write!(
                    out,
                    "{} {} {}",
                    event.sequence,
                    timestamp(event.at, timezone),
                    event.kind
                )?;
                if let Some(turn) = event.turn {
                    write!(out, " turn={turn}")?;
                }
                if let Some(value) = event.value {
                    write!(out, " {value:?}")?;
                }
                writeln!(out, " {:?}", event.detail)?;
            }
        }
    }
    Ok(out)
}

fn timezone(row: &Execution) -> Result<Tz> {
    row.definition
        .timezone
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid execution timezone"))
}

fn timestamp(at: i64, timezone: Tz) -> String {
    DateTime::from_timestamp(at, 0).map_or_else(
        || "unknown".into(),
        |time| time.with_timezone(&timezone).to_rfc3339(),
    )
}

fn execution(out: &mut String, store: &Store, row: &Execution, now: DateTime<Utc>) -> Result<()> {
    let timezone = timezone(row)?;
    write!(
        out,
        "{} {}:{} {:?}",
        row.id, row.source, row.definition.name, row.status
    )?;
    if row.unresolved {
        write!(out, " (unresolved)")?;
    }
    write!(out, " revision={}", row.revision)?;
    if let Some(tick) = row.tick {
        write!(
            out,
            " scheduled={} claim-delay={}s",
            timestamp(tick, timezone),
            row.claimed_at.saturating_sub(tick)
        )?;
    } else {
        let reference = row.render_context.as_ref().map_or_else(
            || timestamp(row.reference_at, timezone),
            |context| context.scheduled_at.clone(),
        );
        write!(out, " manual-reference={reference}")?;
    }
    write!(out, " claimed={}", timestamp(row.claimed_at, timezone))?;
    if let Some(id) = row.blocked_by {
        write!(out, " blocked-by={id}")?;
    }
    if let Some(at) = row.finalized_at {
        write!(out, " finalized={}", timestamp(at, timezone))?;
    }
    let elapsed = row
        .finalized_at
        .unwrap_or(now.timestamp())
        .saturating_sub(row.claimed_at);
    if elapsed < 0 {
        write!(out, " ledger-elapsed=unknown (clock moved)")?;
    } else {
        write!(out, " ledger-elapsed={elapsed}s")?;
    }
    let lifecycle = store.lifecycle_times(row.id)?;
    if let Some((_, first)) = lifecycle.iter().find(|(kind, _)| kind == "working") {
        write!(out, " first-work={}", timestamp(*first, timezone))?;
        let startup = first.saturating_sub(row.claimed_at);
        if startup >= 0 {
            write!(out, " claim-to-work={startup}s")?;
        }
    }
    // Only closed intervals between durable transitions count. Never call an
    // unresolved or still-open interval observed work or CPU time.
    for (state, label) in [("working", "working-spans"), ("waiting", "waiting-spans")] {
        let mut seconds = 0i64;
        let mut unknown = false;
        for (index, (kind, from)) in lifecycle.iter().enumerate() {
            if kind != state {
                continue;
            }
            match lifecycle.get(index + 1) {
                Some((next, to)) if next != "failed_unresolved" && to >= from => {
                    seconds = seconds.saturating_add(to.saturating_sub(*from));
                }
                _ => unknown = true,
            }
        }
        write!(
            out,
            " {label}={seconds}s{}",
            if unknown { "+unknown" } else { "" }
        )?;
    }
    writeln!(out)?;
    Ok(())
}
