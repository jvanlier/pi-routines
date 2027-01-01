//! Opt-in disposable P9 exercise using the real scheduler and InteractiveLauncher.

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() -> anyhow::Result<()> {
    mac::run()
}

#[cfg(target_os = "macos")]
mod mac {
    use anyhow::{Context, Result, ensure};
    use chrono::Timelike;
    use pi_routines::{
        definition::RoutineId,
        interactive::{
            runner::{Config, GuestScope, InteractiveLauncher, check_planned_path},
            wrapper,
        },
        scheduler::{self, Event, ManualOutcome},
        store::{Definition, Snapshot, Status, Store},
    };
    use serde::Deserialize;
    use std::{
        env, fs,
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
        process::{Command, Stdio},
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    #[derive(Deserialize)]
    struct Plan {
        cwd: PathBuf,
        common: PathBuf,
        instance: String,
        lima_home: PathBuf,
        r#move: Option<PathBuf>,
        suffix: String,
        host_mounts: Vec<PathBuf>,
        guest_mounts: Vec<PathBuf>,
        session_root: PathBuf,
        excluded_handoff_mount: PathBuf,
    }

    pub fn run() -> Result<()> {
        let args: Vec<_> = env::args().skip(1).collect();
        if let [mode, reference] = args.as_slice()
            && mode == wrapper::MODE
        {
            return wrapper::run(reference)
                .map_err(|_| anyhow::anyhow!("fixture wrapper denied or failed"));
        }
        let [mode, fixture, node, herdr, core_socket, pivm, lima] = args.as_slice() else {
            anyhow::bail!(
                "usage: scheduler_desktop_probe MODE FIXTURE NODE HERDR_APP CORE_SOCKET PIVM LIMACTL"
            );
        };
        let (native_trust, check_only) = match mode.as_str() {
            "--check-verified-disposable" => (false, true),
            "--run-verified-disposable" => (false, false),
            "--check-native-trust-disposable" => (true, true),
            "--run-native-trust-disposable" => (true, false),
            _ => anyhow::bail!("explicit approved-fixture or native-trust check/run mode required"),
        };
        let fixture = executable_input(fixture)?;
        let node = executable_input(node)?;
        let herdr = executable_input(herdr)?;
        let core_socket = PathBuf::from(core_socket);
        ensure!(
            core_socket.is_absolute(),
            "expected an absolute Core socket path"
        );
        let pivm = executable_input(pivm)?;
        let lima = executable_input(lima)?;
        let home = PathBuf::from(env::var_os("HOME").context("missing home")?);
        ensure!(
            !native_trust || home == Path::new("/Users/pi-routines-fixture"),
            "native trust requires the dedicated disposable macOS login"
        );
        let output = Command::new(node)
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "--input-type=module",
                "-e",
                include_str!("../experiments/desktop/scheduler-scope.mjs"),
                "--",
            ])
            .arg(&fixture)
            .arg(&pivm)
            .arg(if native_trust {
                "native-trust"
            } else {
                "approved-fixture"
            })
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()?;
        ensure!(
            output.status.success(),
            "fixture/version/VM/mount preflight rejected; no launch attempted"
        );
        let plan: Plan = serde_json::from_slice(&output.stdout)?;
        for path in &plan.host_mounts {
            check_planned_path(path)?;
        }
        check_planned_path(&plan.lima_home)?;
        if check_only {
            println!(
                "Verified disposable fixture, unused VM identity and four --no-handoffs mounts (offline)."
            );
            return Ok(());
        }
        ensure!(
            env::var_os("PI_ENABLE").is_none(),
            "fixture invocation inherited PI_ENABLE"
        );
        let time: chrono::DateTime<chrono::Utc> = std::time::SystemTime::now().into();
        ensure!(
            time.time().num_seconds_from_midnight() < 86_400 - 600,
            "too close to the fixture's unused daily tick"
        );
        let ledger = tempfile::Builder::new()
            .prefix("pi-routines-scheduler-ledger.")
            .tempdir_in("/private/tmp")?;
        fs::set_permissions(ledger.path(), fs::Permissions::from_mode(0o700))?;
        ensure!(
            plan.host_mounts
                .iter()
                .all(|mount| !ledger.path().starts_with(mount)),
            "host ledger overlaps a guest mount"
        );
        // Exclusive marker: even an inconclusive trial makes this fixture unusable for retries.
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(fixture.join(".scheduler-probe-used"))?
            .sync_all()?;
        let ledger = ledger.keep();
        // Preserve the verified instance and mount IDs for exact-scope cleanup.
        // The private directory also avoids logging these paths to the terminal.
        fs::write(ledger.join("verified-scope.json"), &output.stdout)?;
        let db = ledger.join("probe.sqlite");
        let mut store = Store::open(&db)?;
        let space = format!("routines-scheduler-{}", plan.suffix);
        let names: &[&str] = if native_trust {
            &["trust"]
        } else {
            &["move-a", "move-b"]
        };
        let definitions: Vec<_> = names.iter().map(|&name| {
            let instruction = if native_trust {
                "Native trust observation fixture. Do not call tools. No inference is expected; the operator closes the disposable tab without answering trust.".into()
            } else {
                let after = if name == "move-b" { "Ask red or blue and report needs_attention. After one answer, report success." } else { "Report success with a short synthetic summary." };
                format!("Call move_to_worktree for {name} as the only action in main. Only after reaching {name}, {after}")
            };
            Definition { name: name.into(), schedule: "0 0 * * *".into(), timezone: "UTC".into(), body: format!(
                "+++\nschedule = '0 0 * * *'\ntimezone = 'UTC'\ncwd = '{}'\nspace = '{space}'\nmax_lateness = '0s'\n+++\nSynthetic fixture {}: {instruction}", plan.cwd.display(), plan.suffix) }
        }).collect();
        store.deploy(
            Snapshot {
                alias: "synthetic",
                repository: &plan.common,
                revision: "disposable-fixture",
                routines: &definitions,
            },
            time.timestamp(),
        )?;
        let bundle = herdr
            .ancestors()
            .nth(3)
            .context("expected Herdr app bundle")?
            .to_path_buf();
        let expected = plan.cwd.clone();
        let config = Config {
            home,
            database: db,
            desktop_app: herdr,
            desktop_bundle: bundle,
            core_socket,
            pivm,
            approved_repositories: vec![],
        };
        let installed_move = plan.r#move;
        let scope = move |cwd: &Path| {
            ensure!(
                cwd == expected,
                "fixture launch requested a different checkout"
            );
            Ok(GuestScope {
                workspace: fixture.clone(),
                mount_covers: plan.host_mounts.clone(),
                session_root: plan.session_root.clone(),
                guest_workspace: fixture.clone(),
                guest_session_root: plan.session_root.clone(),
                guest_mounts: plan.guest_mounts.clone(),
                excluded_handoff_mount: plan.excluded_handoff_mount.clone(),
                git_common: Some(plan.common.clone()),
                repository_trust_scope_verified: false,
                limactl: lima.clone(),
                lima_home: plan.lima_home.clone(),
                instance: plan.instance.clone(),
            })
        };
        let launcher = if native_trust {
            InteractiveLauncher::native_trust_fixture(config, scope)?
        } else {
            InteractiveLauncher::fixture(
                config,
                scope,
                installed_move.context("missing verified move extension")?,
            )?
        };
        let (send, receive) = mpsc::channel();
        let engine = thread::spawn(move || scheduler::run(store, launcher, receive));
        println!("Private fixture ledger: {}", ledger.display());
        let result = observe_assignments(
            send.clone(),
            &ledger.join("probe.sqlite"),
            names,
            native_trust,
        );
        let _ = send.send(Event::Shutdown);
        engine
            .join()
            .map_err(|_| anyhow::anyhow!("fixture scheduler stopped unexpectedly"))??;
        result
    }

    fn executable_input(value: &str) -> Result<PathBuf> {
        let path = Path::new(value);
        ensure!(
            path.is_absolute(),
            "expected absolute local fixture and tool paths"
        );
        Ok(path.canonicalize()?)
    }

    fn observe_assignments(
        send: mpsc::Sender<Event>,
        db: &Path,
        names: &[&str],
        native_trust: bool,
    ) -> Result<()> {
        let mut ids = Vec::new();
        for &name in names {
            let (reply, result) = mpsc::channel();
            send.send(Event::Manual {
                id: RoutineId::new("synthetic", name)?,
                at: None,
                reply,
            })?;
            let ManualOutcome::HandedOff(id) = result.recv_timeout(Duration::from_secs(8))?? else {
                anyhow::bail!("fixture assignment was not accepted");
            };
            ids.push(id);
        }
        let store = Store::open(db)?;
        let deadline = Instant::now() + Duration::from_secs(240);
        let mut shown = vec![None; ids.len()];
        let mut native_terminal_shown = false;
        while Instant::now() < deadline {
            for (index, id) in ids.iter().enumerate() {
                let row = store.execution(*id)?.context("fixture execution missing")?;
                if native_trust {
                    if !native_terminal_shown && let Some(terminal) = &row.terminal_ref {
                        println!("Exact disposable native-trust terminal: {terminal}");
                        native_terminal_shown = true;
                    }
                    if row.status == Status::Waiting {
                        ensure!(
                            row.session_ref.is_none()
                                && store.outcome_startup_deadline(*id)?.is_none()
                                && store
                                    .events(*id)?
                                    .last()
                                    .is_some_and(|event| event.detail == "project trust dialog"),
                            "wait is not the expected native startup trust gate"
                        );
                        println!(
                            "Observed native startup trust wait; no decision sent. Close only the scoped disposable tab."
                        );
                        return Ok(());
                    }
                    ensure!(
                        row.status == Status::Starting && row.session_ref.is_none(),
                        "native trust fixture progressed or failed without the expected wait; close only the scoped tab and do not retry"
                    );
                }
                if shown[index] != Some(row.status) {
                    println!("Fixture assignment {id}: {:?}", row.status);
                    if row.status == Status::Waiting
                        && let Some(terminal) = row.terminal_ref
                    {
                        println!("Waiting fixture terminal: {terminal}");
                    }
                    shown[index] = Some(row.status);
                }
            }
            if shown
                .iter()
                .all(|status| *status == Some(Status::Succeeded))
            {
                return Ok(());
            }
            if shown.contains(&Some(Status::Failed)) {
                anyhow::bail!("fixture failed; do not retry either submission");
            }
            thread::sleep(Duration::from_millis(300));
        }
        anyhow::bail!("fixture observation timed out; do not retry either submission")
    }
}
