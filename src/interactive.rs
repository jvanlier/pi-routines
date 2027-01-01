//! Local checks for a future Desktop adapter. This module cannot start work.

use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};

use crate::definition::Definition;

/// Inputs checked locally, not authorization to create a space, tab or Pi session.
#[derive(Debug)]
pub struct Preflight<'a> {
    cwd: PathBuf,
    space: &'a str,
    disable_optional_resources: bool,
}

impl Preflight<'_> {
    /// Use the same resolved directory for all launch surfaces, not its repo root.
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn space(&self) -> &str {
        self.space
    }

    /// Distinguish an explicit `enable = ["none"]` from omitted `enable`.
    pub fn disable_optional_resources(&self) -> bool {
        self.disable_optional_resources
    }
}

/// Check a routine without reading PiVM configuration or invoking any tool.
/// `pi_enable` must come from the effective launcher environment, not merely
/// the scheduler's environment. An adapter that cannot verify it must stop.
pub fn preflight<'a>(
    definition: &'a Definition,
    home: Option<&Path>,
    pi_enable: Option<&OsStr>,
) -> Result<Preflight<'a>> {
    ensure!(definition.interactive, "expected an interactive definition");
    ensure!(
        !definition.space.trim().is_empty() && !definition.space.chars().any(char::is_control),
        "space: expected a nonblank name without control characters"
    );
    ensure!(
        definition.slot.is_none(),
        "slot: availability cannot be verified before launch"
    );
    ensure!(
        pi_enable.is_none(),
        "enable: inherited PI_ENABLE is not permitted"
    );
    let disable_optional_resources = match definition.enable.as_deref() {
        None => false,
        Some([selector]) if selector == "none" => true,
        Some(_) => anyhow::bail!(
            "enable: only explicit 'none' is supported without a resource readiness check"
        ),
    };

    let authored = &definition.cwd;
    ensure!(!authored.contains('\0'), "cwd: path contains NUL");
    let expanded = if authored == "~" || authored.starts_with("~/") {
        let home = home
            .filter(|path| path.is_absolute())
            .context("cwd: expected an absolute home directory")?;
        match authored.strip_prefix("~/") {
            // Drop repeated separators after `~` so `join` cannot discard home.
            Some(relative) => home.join(relative.trim_start_matches('/')),
            None => home.to_path_buf(),
        }
    } else {
        PathBuf::from(authored)
    };
    ensure!(
        expanded.is_absolute(),
        "cwd: expected an absolute or ~/ path"
    );
    let cwd = fs::canonicalize(expanded).context("cwd: cannot resolve requested directory")?;
    ensure!(cwd.is_dir(), "cwd: requested path is not a directory");
    ensure!(cwd.to_str().is_some(), "cwd: Desktop requires a UTF-8 path");

    Ok(Preflight {
        cwd,
        space: &definition.space,
        disable_optional_resources,
    })
}

#[cfg(test)]
mod tests;
