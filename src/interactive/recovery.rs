//! Host-owned launch coordinates and independently pinned guest identity.
use std::{path::PathBuf, thread, time::Duration};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::runner::{GuestScope, directory_identity};
use crate::{
    scheduler::Liveness,
    store::{Execution, Store},
};

#[derive(Serialize, Deserialize)]
pub(super) struct Scope {
    pub guest: GuestScope,
    pub cwd: PathBuf,
    pub original_repo: Option<(u64, u64)>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct GuestIdentity {
    pub pid: u32,
    pub key: String,
    instance_dir: (u64, u64),
}

impl Scope {
    pub fn load(store: &Store, id: i64) -> Result<Self> {
        let saved = store
            .launch_state(id)?
            .scope
            .context("missing original launch scope")?;
        Ok(serde_json::from_str(&saved)?)
    }
}

impl GuestIdentity {
    pub fn load(store: &Store, id: i64) -> Result<Self> {
        let saved = store
            .launch_state(id)?
            .guest
            .context("original guest was not pinned")?;
        Ok(serde_json::from_str(&saved)?)
    }

    pub fn bind(
        guest: &GuestScope,
        pid: u32,
        cwd: &std::path::Path,
        loader: &std::path::Path,
    ) -> Result<Self> {
        let instance_dir = Self::instance_dir(guest)?;
        let key = guest.guest_process(pid, cwd, loader)?;
        ensure!(
            Self::instance_dir(guest)? == instance_dir,
            "Lima instance changed during attachment"
        );
        Ok(Self {
            pid,
            key,
            instance_dir,
        })
    }

    fn instance_dir(guest: &GuestScope) -> Result<(u64, u64)> {
        let expected = guest.lima_home.join(&guest.instance);
        ensure!(
            expected.canonicalize()? == expected,
            "Lima instance path changed"
        );
        directory_identity(&expected)
    }

    fn verify_instance(&self, guest: &GuestScope) -> Result<()> {
        ensure!(
            Self::instance_dir(guest)? == self.instance_dir,
            "Lima instance was replaced"
        );
        Ok(())
    }

    pub fn liveness(&self, guest: &GuestScope) -> Liveness {
        let probe = || -> Result<bool> {
            self.verify_instance(guest)?;
            let stopped = guest.guest_stopped(self.pid, &self.key)?;
            self.verify_instance(guest)?;
            Ok(stopped)
        };
        match probe() {
            Ok(true) => Liveness::Absent,
            Ok(false) => Liveness::Live,
            Err(_) => Liveness::Unknown,
        }
    }

    pub fn stop_headless(&self, guest: &GuestScope) -> bool {
        if self.liveness(guest) == Liveness::Absent {
            return true;
        }
        if self.verify_instance(guest).is_ok() {
            // Signal errors do not establish exit, and a successful send is not an exit either.
            let _ = guest.terminate_guest(self.pid, &self.key);
        }
        self.confirm_absent(guest)
    }

    pub fn confirm_absent(&self, guest: &GuestScope) -> bool {
        for attempt in 0..3 {
            if attempt > 0 {
                thread::sleep(Duration::from_millis(250));
            }
            if self.liveness(guest) == Liveness::Absent {
                return true;
            }
        }
        false
    }
}

pub(super) fn repair_finalized(store: &mut Store) -> Result<()> {
    for id in store.unfinished_disarms()? {
        if let Ok(scope) = Scope::load(store, id)
            && let Ok(channel) = store.reopen_outcomes(id, &scope.guest.workspace)
            && super::monitor::repair_finished(&channel).is_ok()
        {
            store.disarm_repaired(id)?;
        }
    }
    Ok(())
}

pub(super) fn liveness(store: &Store, row: &Execution) -> Liveness {
    let (Ok(scope), Ok(identity)) = (
        Scope::load(store, row.id),
        GuestIdentity::load(store, row.id),
    ) else {
        return Liveness::Unknown;
    };
    identity.liveness(&scope.guest)
}
