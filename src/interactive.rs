//! Interactive launch preflight, one-shot host authorization, and macOS adapter.

use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};

#[cfg(target_os = "macos")]
pub mod desktop;
#[cfg(target_os = "macos")]
mod monitor;
#[cfg(target_os = "macos")]
pub mod runner;
#[cfg(target_os = "macos")]
pub mod wrapper;

#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug)]
enum ObservationLoss {
    Identity,
    StartupTimeout,
    HandoffTimeout,
    AttachmentTimeout,
    Evidence(&'static str),
    Unavailable(&'static str),
    DatabaseContention,
    Internal,
}

#[cfg(target_os = "macos")]
impl std::fmt::Display for ObservationLoss {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::Identity => "original terminal or process identity lost",
            Self::StartupTimeout => "interactive startup timed out",
            Self::HandoffTimeout => "interactive worktree handoff timed out",
            Self::AttachmentTimeout => "Pi runtime attachment timed out",
            Self::Evidence(reason) | Self::Unavailable(reason) => reason,
            Self::DatabaseContention => {
                "interactive monitor database contention exhausted; reconcile assignment"
            }
            Self::Internal => "interactive monitor state or storage failed; reconcile assignment",
        })
    }
}

#[cfg(target_os = "macos")]
impl std::error::Error for ObservationLoss {}

use crate::definition::Definition;
#[cfg(any(target_os = "macos", test))]
use crate::{
    scheduler::{Launch, prompt_digest},
    store::Store,
};

/// Ephemeral daemon state for the original Desktop create attempt. Never stash
/// it in Core, a mounted directory, or reconstruct it from a stored intent.
/// The reference is visible in Core and is not a credential.
#[cfg(any(target_os = "macos", test))]
pub struct PendingLaunch {
    execution: i64,
    reference: String,
    digest: String,
    prompt: String,
}

#[cfg(any(target_os = "macos", test))]
impl PendingLaunch {
    /// Call only from the scheduler's fresh launch callback after preflight.
    /// Drop on expiry, an uncertain create, or loss of the original peer.
    pub fn new(launch: &Launch<'_>) -> Result<Self> {
        ensure!(
            launch.definition.interactive,
            "expected an interactive definition"
        );
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes)
            .map_err(|_| anyhow::anyhow!("launch reference entropy unavailable"))?;
        let reference = u128::from_be_bytes(bytes);
        Ok(Self {
            execution: launch.execution,
            reference: format!("{reference:032x}"),
            digest: prompt_digest(launch.prompt),
            prompt: launch.prompt.prompt.clone(),
        })
    }

    pub fn reference(&self) -> &str {
        &self.reference
    }

    /// Daemon only, after independently verifying the original host wrapper
    /// peer and its exact terminal. Do not expose this as a reference-only RPC.
    /// Drop the pending request on a store error or failed reply. Neither is
    /// retryable, even if the child never launched PiVM.
    fn redeem(&self, store: &mut Store, reference: &str, terminal: &str) -> Result<Option<&str>> {
        if reference != self.reference
            || !store.redeem_wrapper(self.execution, &self.digest, terminal)?
        {
            return Ok(None);
        }
        Ok(Some(&self.prompt))
    }
}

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
