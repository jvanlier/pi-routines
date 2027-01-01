//! Routine IDs and offline validation. This module does not read Git or activate routines.

use std::{fmt, fs, path::Path, str, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use chrono_tz::Tz;
use croner::{Cron, parser::CronParser};
use serde::Deserialize;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct RoutineId {
    source: String,
    name: String,
}

impl RoutineId {
    pub fn new(source: &str, name: &str) -> Result<Self> {
        validate_component("source alias", source)?;
        validate_component("filename stem", name)?;
        Ok(Self {
            source: source.into(),
            name: name.into(),
        })
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

impl fmt::Display for RoutineId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.source, self.name)
    }
}

impl str::FromStr for RoutineId {
    type Err = anyhow::Error;

    fn from_str(id: &str) -> Result<Self> {
        let (source, name) = id.split_once(':').context("expected a source:name ID")?;
        Self::new(source, name)
    }
}

pub(crate) fn validate_component(kind: &str, value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-')),
        "invalid {kind} {value:?}: expected lowercase ASCII letters, digits, '_' or '-'"
    );
    Ok(())
}

pub struct Definition {
    pub schedule: Cron,
    pub timezone: Tz,
    /// Literal authored directory; host expansion/availability belongs to launch.
    pub cwd: String,
    pub interactive: bool,
    pub space: String,
    pub slot: Option<String>,
    pub enable: Option<Vec<String>>,
    pub max_lateness: Duration,
    /// `None` for interactive routines, a positive limit for headless work.
    pub timeout: Option<Duration>,
    pub body: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    schedule: String,
    cwd: String,
    timezone: Option<String>,
    interactive: Option<bool>,
    space: Option<String>,
    slot: Option<String>,
    enable: Option<Vec<String>>,
    max_lateness: Option<String>,
    timeout: Option<String>,
}

/// Validate a working-copy Markdown file without consulting Git.
pub fn validate_file(path: &Path) -> Result<Definition> {
    (|| {
        ensure!(
            path.extension().is_some_and(|ext| ext == "md"),
            "expected a .md file"
        );
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .context("expected a UTF-8 filename stem")?;
        validate_component("filename stem", stem)?;
        ensure!(
            fs::symlink_metadata(path)?.is_file(),
            "expected a regular Markdown file, not a symlink or other entry"
        );
        parse(&fs::read(path)?)
    })()
    .with_context(|| format!("{}", path.display()))
}

pub(crate) fn parse(bytes: &[u8]) -> Result<Definition> {
    let markdown = str::from_utf8(bytes).context("expected UTF-8 Markdown")?;
    let mut lines = markdown.split_inclusive('\n');
    let delimiter = |line: &str| matches!(line, "+++\n" | "+++\r\n" | "+++");
    let opening = lines
        .next()
        .filter(|line| delimiter(line))
        .context("line 1: expected opening +++ delimiter")?;
    let mut closing_offset = opening.len();
    let closing = loop {
        let line = lines.next().context("missing closing +++ delimiter")?;
        if delimiter(line) {
            break line;
        }
        closing_offset += line.len();
    };
    // Slice from the original Markdown instead of normalizing TOML or the prompt.
    let text = &markdown[opening.len()..closing_offset];
    let body = &markdown[closing_offset + closing.len()..];
    ensure!(!body.trim().is_empty(), "expected a nonempty Markdown body");
    let header: Header = toml::from_str(text).map_err(|error| {
        if let Some(span) = error.span() {
            let prefix = &text.as_bytes()[..span.start];
            let line = prefix.iter().filter(|&&b| b == b'\n').count() + 2;
            anyhow::anyhow!("line {line}: {}", error.message())
        } else {
            anyhow::anyhow!("frontmatter: {}", error.message())
        }
    })?;

    let schedule = parse_schedule(&header.schedule)?;
    let timezone = header
        .timezone
        .as_deref()
        .unwrap_or("Europe/Amsterdam")
        .parse()
        .map_err(|_| anyhow::anyhow!("timezone: expected an IANA timezone"))?;
    ensure!(
        !header.cwd.trim().is_empty() && !header.cwd.contains('\0'),
        "cwd: expected a nonempty path without NUL"
    );
    let interactive = header.interactive.unwrap_or(true);
    let timeout = match (interactive, header.timeout.as_deref()) {
        (true, Some(_)) => {
            bail!("timeout: allowed only for headless routines (interactive = false)")
        }
        (true, None) => None,
        (false, timeout) => {
            let duration = parse_duration("timeout", timeout.unwrap_or("4h"))?;
            ensure!(!duration.is_zero(), "timeout: expected a positive duration");
            Some(duration)
        }
    };
    Ok(Definition {
        schedule,
        timezone,
        cwd: header.cwd,
        interactive,
        space: header.space.unwrap_or_else(|| "Routines".into()),
        slot: header.slot,
        enable: header.enable,
        max_lateness: parse_duration(
            "max_lateness",
            header.max_lateness.as_deref().unwrap_or("8h"),
        )?,
        timeout,
        body: body.into(),
    })
}

fn parse_duration(field: &str, value: &str) -> Result<Duration> {
    humantime::parse_duration(value).with_context(|| format!("{field}: invalid duration"))
}

fn parse_schedule(value: &str) -> Result<Cron> {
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
    CronParser::new()
        .parse(&fields.join(" "))
        .context("schedule: invalid cron expression")
}
