use std::{fs, path::PathBuf, process::Command};

use chrono::{DateTime, Utc};
use chrono_tz::Europe::Amsterdam;
use pi_routines::{
    calendar::{latest_tick, next_tick, parse_at, previous_tick},
    definition::validate_file,
    render::{prepare_manual, prepare_scheduled, preview_file},
};

const CONTEXT: &str = "{{ scheduled_at }}\n{{ scheduled_date }}\n{{ scheduled_week }}\n{{ previous_scheduled_at }}\n{{ timezone }}\n";

fn fixture(schedule: &str, body: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("synthetic.md");
    fs::write(
        &file,
        format!("+++\nschedule = '{schedule}'\ncwd = '/synthetic'\n+++\n{body}"),
    )
    .unwrap();
    (dir, file)
}

fn instant(input: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(input).unwrap().to_utc()
}

#[test]
fn late_digest_keeps_wednesdays_cutoff_and_matches_preview_and_manual() {
    let (_dir, file) = fixture("0 18 * * 1-5", CONTEXT);
    let definition = validate_file(&file).unwrap();
    let thursday = instant("2026-07-16T08:30:00+02:00");
    let wednesday = instant("2026-07-15T18:00:00+02:00");
    let scheduled_tick = latest_tick(&definition, thursday).unwrap();
    assert_eq!(scheduled_tick, wednesday);
    assert!(prepare_scheduled(&definition, thursday).is_err());
    let scheduled = prepare_scheduled(&definition, scheduled_tick).unwrap();
    assert_eq!(
        scheduled.prompt,
        "2026-07-15T18:00:00+02:00\n2026-07-15\n2026-W29\n2026-07-14T18:00:00+02:00\nEurope/Amsterdam\n"
    );
    let at = Some("2026-07-15T18:00");
    assert_eq!(
        scheduled,
        prepare_manual(&definition, thursday, at).unwrap()
    );
    assert_eq!(scheduled, preview_file(&file, thursday, at).unwrap());
}

#[test]
fn defaults_to_invocation_time_and_handles_weekend_and_subsecond_references() {
    let (_dir, file) = fixture("0 18 * * 1-5", CONTEXT);
    let definition = validate_file(&file).unwrap();
    let monday_tick = instant("2026-07-20T18:00:00+02:00");
    let friday_tick = instant("2026-07-17T18:00:00+02:00");
    assert_eq!(next_tick(&definition, friday_tick).unwrap(), monday_tick);
    assert_eq!(latest_tick(&definition, monday_tick).unwrap(), monday_tick);
    assert_eq!(
        previous_tick(&definition, monday_tick).unwrap(),
        friday_tick
    );

    let monday_morning = instant("2026-07-20T08:15:00+02:00");
    let manual = prepare_manual(&definition, monday_morning, None).unwrap();
    assert_eq!(manual.context.scheduled_at, "2026-07-20T08:15:00+02:00");
    assert_eq!(
        manual.context.previous_scheduled_at,
        "2026-07-17T18:00:00+02:00"
    );
    assert_eq!(manual, preview_file(&file, monday_morning, None).unwrap());

    let just_after = instant("2026-07-20T18:00:00.001+02:00");
    assert_eq!(previous_tick(&definition, just_after).unwrap(), monday_tick);
    let manual = prepare_manual(&definition, just_after, None).unwrap();
    assert_eq!(manual.context.scheduled_at, "2026-07-20T18:00:00.001+02:00");
    assert_eq!(
        manual.context.previous_scheduled_at,
        "2026-07-20T18:00:00+02:00"
    );
    let just_before = instant("2026-07-20T17:59:59.999+02:00");
    assert_eq!(next_tick(&definition, just_before).unwrap(), monday_tick);
}

#[test]
fn iso_week_and_date_use_the_routines_local_calendar() {
    let (_dir, file) = fixture("0 18 * * 1-5", CONTEXT);
    let result = preview_file(&file, instant("2026-12-31T23:30:00Z"), None).unwrap();
    assert_eq!(result.context.scheduled_date, "2027-01-01");
    assert_eq!(result.context.scheduled_week, "2026-W53");
    let result = preview_file(&file, instant("2024-12-30T12:00:00Z"), None).unwrap();
    assert_eq!(result.context.scheduled_week, "2025-W01");
}

#[test]
fn five_field_schedule_uses_unix_or() {
    let (_dir, file) = fixture("0 18 1 JUL MON", CONTEXT);
    let definition = validate_file(&file).unwrap();
    let july_first = instant("2026-07-01T18:00:00+02:00");
    let july_monday = instant("2026-07-06T18:00:00+02:00");
    assert_eq!(
        next_tick(&definition, instant("2026-06-30T20:00:00+02:00")).unwrap(),
        july_first
    );
    assert_eq!(next_tick(&definition, july_first).unwrap(), july_monday);
    assert_eq!(previous_tick(&definition, july_monday).unwrap(), july_first);
    assert_eq!(
        latest_tick(&definition, instant("2026-07-07T20:00:00+02:00")).unwrap(),
        july_monday
    );
    let (_dir, file) = fixture("0 18 */2 JUL MON", CONTEXT);
    let definition = validate_file(&file).unwrap();
    let july_fifth = instant("2026-07-05T18:00:00+02:00");
    assert_eq!(next_tick(&definition, july_fifth).unwrap(), july_monday);
}

#[test]
fn amsterdam_spring_gap_is_skipped_in_both_directions() {
    for (schedule, before, after) in [
        (
            "30 2 * * *",
            "2026-03-28T02:30:00+01:00",
            "2026-03-30T02:30:00+02:00",
        ),
        (
            "30 2-3 * * *",
            "2026-03-28T03:30:00+01:00",
            "2026-03-29T03:30:00+02:00",
        ),
    ] {
        let (_dir, file) = fixture(schedule, CONTEXT);
        let definition = validate_file(&file).unwrap();
        assert_eq!(
            next_tick(&definition, instant(before)).unwrap(),
            instant(after)
        );
        assert_eq!(
            previous_tick(&definition, instant(after)).unwrap(),
            instant(before)
        );
        assert_eq!(
            latest_tick(&definition, instant("2026-03-29T03:00:00+02:00")).unwrap(),
            instant(before)
        );
    }
}

#[test]
fn amsterdam_autumn_fold_uses_earlier_occurrence_even_for_dense_cron() {
    let (_dir, file) = fixture("* * * * *", CONTEXT);
    let definition = validate_file(&file).unwrap();
    let last_early = instant("2026-10-25T02:59:00+02:00");
    let first_after_fold = instant("2026-10-25T03:00:00+01:00");
    let in_late_fold = instant("2026-10-25T02:05:00+01:00");
    assert_eq!(latest_tick(&definition, in_late_fold).unwrap(), last_early);
    assert_eq!(
        next_tick(&definition, last_early).unwrap(),
        first_after_fold
    );
    assert_eq!(
        next_tick(&definition, in_late_fold).unwrap(),
        first_after_fold
    );
    assert_eq!(
        previous_tick(&definition, first_after_fold).unwrap(),
        last_early
    );
    assert_eq!(
        next_tick(&definition, instant("2026-10-25T02:05:00+02:00")).unwrap(),
        instant("2026-10-25T02:06:00+02:00")
    );
}

#[test]
fn at_rejects_gaps_and_requires_a_valid_fold_offset() {
    for (time, reason) in [
        ("2026-03-29T02:30", "nonexistent"),
        ("2026-03-29T02:30+01:00", "offset"),
        ("2026-03-29T02:30+02:00", "offset"),
        ("2026-10-25T02:30", "ambiguous"),
        ("2026-10-25T02:30+03:00", "offset"),
        ("yesterday", "expected"),
    ] {
        assert!(
            parse_at(time, Amsterdam)
                .unwrap_err()
                .to_string()
                .contains(reason)
        );
    }
    let (_dir, file) = fixture("30 2 * * *", CONTEXT);
    let definition = validate_file(&file).unwrap();
    assert_eq!(
        next_tick(&definition, instant("2026-10-25T02:45:00+02:00")).unwrap(),
        instant("2026-10-26T02:30:00+01:00")
    );
    assert!(prepare_scheduled(&definition, instant("2026-10-25T02:30:00+01:00")).is_err());
    let invoked_at = instant("2026-10-26T00:00:00Z");
    for (offset, prior) in [
        ("+02:00", "2026-10-24T02:30:00+02:00"),
        ("+01:00", "2026-10-25T02:30:00+02:00"),
    ] {
        let result = preview_file(
            &file,
            invoked_at,
            Some(&format!("2026-10-25T02:30{offset}")),
        )
        .unwrap();
        assert_eq!(
            result.context.scheduled_at,
            format!("2026-10-25T02:30:00{offset}")
        );
        assert_eq!(result.context.previous_scheduled_at, prior);
    }
    assert_eq!(
        parse_at("2026-10-25T00:30:00Z", Amsterdam).unwrap(),
        instant("2026-10-25T02:30:00+02:00")
    );
}

#[test]
fn syntax_validation_and_strict_render_errors_prevent_preparation() {
    let (_dir, syntax) = fixture("* * * * *", "{{");
    assert!(
        format!("{:#}", validate_file(&syntax).err().unwrap()).contains("prompt template syntax")
    );
    let (_dir, undefined) = fixture(
        "* * * * *",
        "Prefix{% if missing %}{{ scheduled_at }}{% endif %}",
    );
    let definition = validate_file(&undefined).unwrap();
    let reference = instant("2026-07-15T18:00:00+02:00");
    for error in [
        prepare_scheduled(&definition, reference).unwrap_err(),
        prepare_manual(&definition, reference, None).unwrap_err(),
        preview_file(&undefined, reference, None).unwrap_err(),
    ] {
        assert!(format!("{error:#}").contains("undefined"));
    }
}

#[test]
fn cli_preview_labels_local_origin_and_only_prints_complete_prompts() {
    let (_dir, file) = fixture("* * * * *", "Synthetic {{ scheduled_at }}\n");
    let preview = |at| {
        Command::new(env!("CARGO_BIN_EXE_pi-routines"))
            .env_clear()
            .arg("render")
            .arg(&file)
            .args(["--at", at])
            .output()
            .unwrap()
    };
    let output = preview("2026-10-25T02:30+01:00");
    assert!(output.status.success());
    assert_eq!(output.stdout, b"Synthetic 2026-10-25T02:30:00+01:00\n");
    assert!(String::from_utf8_lossy(&output.stderr).contains("Preview of local file:"));
    let output = preview("2026-10-25T02:30");
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("ambiguous"));
    fs::write(
        &file,
        "+++\nschedule = '* * * * *'\ncwd = '/synthetic'\n+++\nPrefix{{ missing }}",
    )
    .unwrap();
    let output = preview("2026-10-25T02:30+01:00");
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}
