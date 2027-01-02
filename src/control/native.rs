use std::{
    collections::BTreeMap,
    env,
    fs::OpenOptions,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use super::{Daemon, private_directory, private_file};
use crate::{
    interactive::runner::{Config, GuestScope, both, check_planned_path},
    notifications,
    store::{Store, maintenance::Mode},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunnerConfig {
    desktop_bundle: PathBuf,
    core_socket: PathBuf,
    pivm: PathBuf,
    scopes: BTreeMap<PathBuf, GuestScope>,
}

/// The owner supplies a private, version-verified mount plan. Never infer a
/// VM, executable, checkout or approval from a deployment or guest report.
pub fn run_native(state: &Path) -> Result<()> {
    let state = private_directory(state)
        .context("create a private state directory and runner.json first")?;
    let path = state.join("runner.json");
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .context("daemon needs a private runner.json with owner-verified scopes")?;
    private_file(&path, &file.metadata()?)?;
    const CONFIG_LIMIT: u64 = 256 * 1024;
    let mut bytes = Vec::new();
    file.take(CONFIG_LIMIT + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= CONFIG_LIMIT,
        "runner.json is too large"
    );
    let plan: RunnerConfig = serde_json::from_slice(&bytes).map_err(|error| {
        anyhow::anyhow!(
            "invalid runner.json at line {}, column {}",
            error.line(),
            error.column()
        )
    })?;
    for path in [&plan.desktop_bundle, &plan.core_socket, &plan.pivm] {
        ensure!(path.is_absolute(), "expected absolute runner paths");
    }
    for (cwd, scope) in &plan.scopes {
        check_planned_path(cwd)?;
        ensure!(
            cwd.starts_with(&scope.workspace),
            "configured cwd is outside its workspace"
        );
        for mount in &scope.mount_covers {
            check_planned_path(mount)?;
            ensure!(
                !state.starts_with(mount) && !mount.starts_with(&state),
                "private state directory overlaps a configured guest mount"
            );
        }
    }
    let home = PathBuf::from(env::var_os("HOME").context("HOME is not set")?);
    ensure!(home.is_absolute(), "expected an absolute HOME");
    let daemon = Daemon::open(&state)?;
    let database = daemon.database().to_path_buf();
    ensure!(
        Store::open(&database)?.mode()? != Mode::Quarantined,
        "restored ledger is quarantined; daemon cannot open it"
    );
    let config = Config {
        home,
        database: database.clone(),
        desktop_app: plan.desktop_bundle.join("Contents/MacOS/Herdr"),
        desktop_bundle: plan.desktop_bundle,
        core_socket: plan.core_socket,
        pivm: plan.pivm,
        approved_repositories: Vec::new(),
    };
    let launcher = both(config, move |cwd| {
        plan.scopes
            .get(cwd)
            .cloned()
            .context("no verified guest scope for this cwd")
    })?;
    notifications::with_native(&database, || daemon.run(launcher))
}
