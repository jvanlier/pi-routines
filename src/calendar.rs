//! Calendar queries use UTC identity and interpret cron fields in local wall time.

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, LocalResult, NaiveDateTime, Offset, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use croner::{Cron, parser::CronParser};

use crate::definition::Definition;

pub(crate) fn parse_schedule(value: &str) -> Result<Cron> {
    const MONTHS: &[&str] = &[
        "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
    ];
    const WEEKDAYS: &[&str] = &["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];
    let upper = value.to_ascii_uppercase();
    let fields: Vec<_> = upper.split_ascii_whitespace().collect();
    ensure!(
        fields.len() == 5,
        "schedule: expected five Unix cron fields"
    );
    // Croner also recognizes Quartz-style modifiers; keep the authored dialect Unix-like.
    for (field, names) in fields.iter().zip([&[][..], &[], &[], MONTHS, WEEKDAYS]) {
        for word in field.split(|c: char| c.is_ascii_digit() || matches!(c, '*' | ',' | '-' | '/'))
        {
            ensure!(
                word.is_empty() || names.contains(&word),
                "schedule: unsupported cron syntax"
            );
        }
    }
    CronParser::builder()
        .dom_and_dow(false)
        .build()
        .parse(&fields.join(" "))
        .context("schedule: invalid cron expression")
}

/// The latest tick at or before `reference`, for latest-only reconciliation.
pub fn latest_tick(definition: &Definition, reference: DateTime<Utc>) -> Result<DateTime<Utc>> {
    find_tick(definition, reference, Search::AtOrBefore)
}

/// The latest tick strictly before `reference`, even when it is off schedule.
pub fn previous_tick(definition: &Definition, reference: DateTime<Utc>) -> Result<DateTime<Utc>> {
    find_tick(definition, reference, Search::Before)
}

/// The first tick strictly after `reference`.
pub fn next_tick(definition: &Definition, reference: DateTime<Utc>) -> Result<DateTime<Utc>> {
    find_tick(definition, reference, Search::After)
}

enum Search {
    AtOrBefore,
    Before,
    After,
}

fn find_tick(
    definition: &Definition,
    reference: DateTime<Utc>,
    search: Search,
) -> Result<DateTime<Utc>> {
    let tz = definition.timezone;
    let offset = tz.offset_from_utc_datetime(&reference.naive_utc());
    let mut wall = reference
        .naive_utc()
        .checked_add_offset(offset.fix())
        .context("reference outside local calendar")?;
    let forward = matches!(search, Search::After);
    if !forward
        && let LocalResult::Ambiguous(earlier, later) = tz.from_local_datetime(&wall)
        && later == reference
    {
        // In the second fold, the first occurrences of later wall times may
        // already be in the past. Start beyond them and compare actual instants.
        wall = wall
            .checked_add_signed(later - earlier)
            .context("repeated time outside local calendar")?;
    }
    // Search in a synthetic UTC calendar to get unmodified wall-clock cron
    // matches, independent of Croner's DST policies. Include the starting
    // second; the instant comparison below also handles subsecond references.
    let mut cursor = wall
        .with_nanosecond(0)
        .context("invalid reference time")?
        .and_utc();
    let mut inclusive = true;
    loop {
        let candidate = if forward {
            definition.schedule.find_next_occurrence(&cursor, inclusive)
        } else {
            definition
                .schedule
                .find_previous_occurrence(&cursor, inclusive)
        }
        .context("finding cron tick")?;
        // Drop spring gaps. In autumn only the earlier occurrence is a tick.
        if let Some(local) = tz.from_local_datetime(&candidate.naive_utc()).earliest() {
            let tick = local.to_utc();
            if match search {
                Search::AtOrBefore => tick <= reference,
                Search::Before => tick < reference,
                Search::After => tick > reference,
            } {
                return Ok(tick);
            }
        }
        cursor = candidate;
        inclusive = false;
    }
}

/// Resolve an invocation override. `Z` denotes an absolute UTC instant;
/// a numeric offset must agree with the routine's time zone at that wall time.
pub fn parse_at(input: &str, timezone: Tz) -> Result<DateTime<Utc>> {
    if let Ok(explicit) = DateTime::parse_from_rfc3339(input)
        .or_else(|_| DateTime::parse_from_str(input, "%Y-%m-%dT%H:%M%:z"))
    {
        ensure!(
            input.ends_with(['Z', 'z'])
                || explicit.with_timezone(&timezone).offset().fix() == *explicit.offset(),
            "--at: offset does not match timezone {timezone} at that wall time"
        );
        return Ok(explicit.to_utc());
    }
    let wall = NaiveDateTime::parse_from_str(input, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(input, "%Y-%m-%dT%H:%M"))
        .context("--at: expected YYYY-MM-DDTHH:MM[:SS] with optional offset")?;
    match timezone.from_local_datetime(&wall) {
        LocalResult::Single(local) => Ok(local.to_utc()),
        LocalResult::Ambiguous(_, _) => {
            bail!("--at: ambiguous local time in {timezone}; specify its offset")
        }
        LocalResult::None => bail!("--at: nonexistent local time in {timezone}"),
    }
}
