//! Shared prompt preparation for scheduled, manual and preview callers.

use std::path::Path;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Datelike, SecondsFormat, Utc};
use minijinja::{Environment, ErrorKind, UndefinedBehavior};
use serde::{Deserialize, Serialize};

use crate::{
    calendar::{latest_tick, parse_at, previous_tick},
    definition::{Definition, validate_file},
};

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RenderContext {
    pub scheduled_at: String,
    pub scheduled_date: String,
    pub scheduled_week: String,
    pub previous_scheduled_at: String,
    pub timezone: String,
}

#[derive(Debug, Eq, PartialEq)]
pub struct PreparedPrompt {
    pub context: RenderContext,
    pub prompt: String,
}

fn environment() -> Environment<'static> {
    let mut env = Environment::new();
    env.set_undefined_behavior(UndefinedBehavior::Strict);
    env.set_keep_trailing_newline(true);
    env
}

pub(crate) fn validate_template(body: &str) -> Result<()> {
    environment()
        .template_from_str(body)
        .context("prompt template syntax")?;
    Ok(())
}

/// Prepare from the original occurrence, never from the eventual launch clock.
pub fn prepare_scheduled(
    definition: &Definition,
    scheduled_tick: DateTime<Utc>,
) -> Result<PreparedPrompt> {
    ensure!(
        latest_tick(definition, scheduled_tick)? == scheduled_tick,
        "scheduled cutoff is not a cron tick"
    );
    render_at(definition, scheduled_tick)
}

/// Prepare a manual run using the caller's deployed definition and invocation time.
/// The caller must handle claims and must not launch if this returns an error.
pub fn prepare_manual(
    definition: &Definition,
    invoked_at: DateTime<Utc>,
    at: Option<&str>,
) -> Result<PreparedPrompt> {
    let reference = match at {
        Some(at) => parse_at(at, definition.timezone)?,
        None => invoked_at,
    };
    render_at(definition, reference)
}

/// Preview a local definition without deployment or launch.
pub fn preview_file(
    path: &Path,
    invoked_at: DateTime<Utc>,
    at: Option<&str>,
) -> Result<PreparedPrompt> {
    let definition = validate_file(path)?;
    prepare_manual(&definition, invoked_at, at).with_context(|| format!("{}", path.display()))
}

/// Keep engine detail, debug context and source snippets out of durable history.
/// For a bare undefined variable, the engine span can identify its name safely.
pub(crate) fn failure_detail(
    filename_stem: &str,
    definition: &Definition,
    error: &anyhow::Error,
) -> String {
    // Validated routine IDs contain only ASCII. Bound the evidence even for
    // callers with a synthetic ID longer than a filesystem filename.
    let stem = &filename_stem[..filename_stem.len().min(255)];
    let Some(error) = error.downcast_ref::<minijinja::Error>() else {
        return format!("{stem}.md: could not calculate prompt context");
    };
    let mut location = format!("{stem}.md");
    if let Some(line) = error.line()
        && let Some(header) = definition.markdown.strip_suffix(&definition.body)
    {
        let header_lines = header.bytes().filter(|&byte| byte == b'\n').count();
        location.push_str(&format!(":{}", header_lines + line));
    }
    let kind = error.kind();
    if kind == ErrorKind::UndefinedError
        && let Some(name) = error.range().and_then(|span| definition.body.get(span))
        && name.len() <= 64
        && name
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return format!("{location}: undefined variable `{name}`");
    }
    format!("{location}: prompt rendering failed ({kind})")
}

fn render_at(definition: &Definition, reference: DateTime<Utc>) -> Result<PreparedPrompt> {
    let tz = definition.timezone;
    let local = reference.with_timezone(&tz);
    let previous = previous_tick(definition, reference)?.with_timezone(&tz);
    let week = local.iso_week();
    let context = RenderContext {
        scheduled_at: local.to_rfc3339_opts(SecondsFormat::AutoSi, false),
        scheduled_date: local.date_naive().to_string(),
        scheduled_week: format!("{:04}-W{:02}", week.year(), week.week()),
        previous_scheduled_at: previous.to_rfc3339_opts(SecondsFormat::AutoSi, false),
        timezone: tz.to_string(),
    };
    let prompt = environment()
        .template_from_str(&definition.body)
        .context("prompt template syntax")?
        .render(&context)
        .context("rendering prompt template")?;
    Ok(PreparedPrompt { context, prompt })
}
