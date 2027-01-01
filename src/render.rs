//! Shared prompt preparation for scheduled, manual and preview callers.

use std::path::Path;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Datelike, SecondsFormat, Utc};
use minijinja::{Environment, UndefinedBehavior};
use serde::Serialize;

use crate::{
    calendar::{latest_tick, parse_at, previous_tick},
    definition::{Definition, validate_file},
};

#[derive(Debug, Eq, PartialEq, Serialize)]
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
