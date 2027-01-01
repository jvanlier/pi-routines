use std::{fs, time::Duration};

use pi_routines::definition::{RoutineId, validate_file};

const REQUIRED: &str = "schedule = \"0 18 * * 1-5\"\ncwd = \"~/synthetic\"\n";

#[test]
fn requires_qualified_ids_with_valid_components() {
    let id: RoutineId = "source-2:synthetic_1".parse().unwrap();
    assert_eq!(id.source(), "source-2");
    assert_eq!(id.name(), "synthetic_1");
    assert_eq!(id.to_string(), "source-2:synthetic_1");
    for id in [
        "bare", "a:", ":b", "a:b:c", "A:b", "a:é", "a:b/c", "a:b.c", "a:b c",
    ] {
        assert!(id.parse::<RoutineId>().is_err(), "accepted {id}");
    }
}

#[test]
fn applies_defaults_without_normalizing_the_body_or_resolving_cwd() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("synthetic.md");
    let body = "\r\nFixture: café\r\n+++\r\n";
    fs::write(
        &path,
        format!("+++\r\n{}+++\r\n{body}", REQUIRED.replace('\n', "\r\n")),
    )
    .unwrap();
    let def = validate_file(&path).unwrap();
    assert_eq!(def.body, body);
    assert_eq!(def.cwd, "~/synthetic");
    assert_eq!(def.timezone, chrono_tz::Europe::Amsterdam);
    assert!(def.interactive);
    assert_eq!(def.space, "Routines");
    assert_eq!(def.max_lateness, Duration::from_secs(8 * 3600));
    assert_eq!(def.timeout, None);
    assert_eq!(def.slot, None);
    assert_eq!(def.enable, None);
}

#[test]
fn applies_headless_default_and_explicit_overrides() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("synthetic.md");
    let options = "interactive = false\ntimezone = 'UTC'\nspace = 'Sandbox'\nslot = 'test-slot'\nenable = ['synthetic']\nmax_lateness = '0s'\n";
    fs::write(&path, format!("+++\n{REQUIRED}{options}+++\nBody")).unwrap();
    let def = validate_file(&path).unwrap();
    assert!(!def.interactive);
    assert_eq!(def.timezone, chrono_tz::UTC);
    assert_eq!(def.space, "Sandbox");
    assert_eq!(def.slot.as_deref(), Some("test-slot"));
    assert_eq!(def.enable.unwrap(), ["synthetic"]);
    assert_eq!(def.max_lateness, Duration::ZERO);
    assert_eq!(def.timeout, Some(Duration::from_secs(4 * 3600)));
    fs::write(
        &path,
        format!("+++\n{REQUIRED}{options}timeout = '1h 2m'\n+++\nBody"),
    )
    .unwrap();
    assert_eq!(
        validate_file(&path).unwrap().timeout,
        Some(Duration::from_secs(3720))
    );
}

#[test]
fn restricted_days_match_by_unix_or() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("synthetic.md");
    fs::write(
        &path,
        "+++\nschedule = '0 18 1 JUL MON'\ncwd = '/synthetic'\n+++\nBody",
    )
    .unwrap();
    let schedule = validate_file(&path).unwrap().schedule;
    use croner::Weekday::{Monday, Tuesday, Wednesday};
    for (day, weekday, expected) in [(1, Wednesday, true), (6, Monday, true), (7, Tuesday, false)] {
        assert_eq!(
            schedule.pattern.day_match(2026, 7, day, weekday).unwrap(),
            expected
        );
    }
}

#[test]
fn reports_file_and_reason_for_invalid_definitions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("synthetic.md");
    let cases = [
        (format!(" +++\n{REQUIRED}+++\nBody"), "line 1"),
        (format!("+++\n{REQUIRED}+++ \nBody"), "closing"),
        (
            format!("+++\n{REQUIRED}+++\n \n\t"),
            "nonempty Markdown body",
        ),
        ("+++\ncwd = '/synthetic'\n+++\nBody".into(), "schedule"),
        ("+++\nschedule = '* * * * *'\n+++\nBody".into(), "cwd"),
        (
            "+++\nschedule = '* * * * *'\ncwd = ' '\n+++\nBody".into(),
            "cwd",
        ),
        (
            "+++\nschedule = 42\ncwd = '/synthetic'\n+++\nBody".into(),
            "line 2",
        ),
    ];
    let extras = [
        ("slot = [\n", "frontmatter"),
        ("extra = true", "unknown field"),
        ("cwd = '/duplicate'", "duplicate key"),
        ("interactive = 'false'", "invalid type"),
        ("enable = ['valid', 42]", "invalid type"),
        ("timezone = 'Atlantis/Nowhere'", "timezone"),
        ("max_lateness = 'soon'", "max_lateness"),
        ("max_lateness = '-1h'", "max_lateness"),
        ("timeout = '4h'", "only for headless"),
        ("interactive = false\ntimeout = '0s'", "positive duration"),
        ("interactive = false\ntimeout = '2'", "invalid duration"),
    ];
    let schedules = [
        "* * * *",
        "0 * * * * *",
        "@daily",
        "60 0 * * *",
        "0 24 * * *",
        "0 0 0 * *",
        "0 0 * 13 *",
        "0 0 * * 8",
        "0 0 * * MON#1",
        "0 0 1 * +MON",
        "*/0 * * * *",
        "1,,3 * * * *",
    ];
    for (input, reason) in cases
        .into_iter()
        .chain(extras.map(|(extra, reason)| (format!("+++\n{REQUIRED}{extra}\n+++\nBody"), reason)))
        .chain(schedules.map(|schedule| {
            (
                format!("+++\nschedule = '{schedule}'\ncwd = '/synthetic'\n+++\nBody"),
                "schedule",
            )
        }))
    {
        fs::write(&path, &input).unwrap();
        let error = validate_file(&path)
            .err()
            .unwrap_or_else(|| panic!("accepted {input:?}"));
        let diagnostic = format!("{error:#}");
        assert!(diagnostic.contains("synthetic.md"), "{diagnostic}");
        // A malformed TOML document should identify the failing line.
        assert!(
            diagnostic.contains(if reason == "frontmatter" {
                "line "
            } else {
                reason
            }),
            "{diagnostic}"
        );
    }
    fs::write(&path, [0xff]).unwrap();
    assert!(format!("{:#}", validate_file(&path).err().unwrap()).contains("UTF-8"));
    let invalid_stem = dir.path().join("Invalid.md");
    fs::rename(&path, &invalid_stem).unwrap();
    assert!(format!("{:#}", validate_file(&invalid_stem).err().unwrap()).contains("filename stem"));
}
