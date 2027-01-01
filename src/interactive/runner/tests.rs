use std::{os::unix::fs::PermissionsExt, time::Instant};

use chrono::DateTime;

use super::*;
use crate::{
    definition::{RoutineId, parse},
    render::prepare_manual,
    store::{self, Claim, Snapshot, Trigger},
};

#[test]
fn guest_mount_violation_is_distinct_from_transport_failure_and_identity_loss() {
    let error = guest_identity(b"mount-violation\n").unwrap_err();
    assert!(matches!(
        error.downcast_ref::<ObservationLoss>(),
        Some(ObservationLoss::Evidence(_))
    ));
    let error = guest_identity(b"absent\n").unwrap_err();
    assert!(matches!(
        error.downcast_ref::<ObservationLoss>(),
        Some(ObservationLoss::Identity)
    ));
    assert_eq!(
        guest_identity(b"00000000-0000-4000-8000-000000000001:123\n").unwrap(),
        "00000000-0000-4000-8000-000000000001:123"
    );
    assert!(guest_identity(b"untrusted diagnostic:123\n").is_err());
}

#[test]
fn guest_paths_translate_only_under_the_pinned_mount_and_future_mounts_reject_symlinks() {
    assert_eq!(
        scoped_path(
            Path::new("/guest/mount/topic"),
            Path::new("/guest/mount"),
            Path::new("/host/fixture")
        )
        .unwrap(),
        Path::new("/host/fixture/topic")
    );
    for path in [
        "/guest/mount-other/topic",
        "/guest/mount/../other",
        "/host/fixture/topic",
    ] {
        assert!(
            scoped_path(
                Path::new(path),
                Path::new("/guest/mount"),
                Path::new("/host/fixture")
            )
            .is_err()
        );
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    assert!(check_planned_path(&root.join("fresh-vm/agent")).is_ok());
    std::os::unix::fs::symlink(&root, root.join("redirect")).unwrap();
    assert!(check_planned_path(&root.join("redirect/agent")).is_err());
}

#[test]
fn worker_keeps_lost_create_excluded_without_retrying_or_blocking_another_job() {
    let private = tempfile::tempdir().unwrap();
    let home = private.path().canonicalize().unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let workspace = workspace.path().canonicalize().unwrap();
    fs::create_dir(workspace.join("accepted")).unwrap();
    fs::create_dir(workspace.join("rejected")).unwrap();
    let db = home.join("state.sqlite");
    let mut store = Store::open(&db).unwrap();
    let bundle = home.join("Herdr.app");
    let app = bundle.join("Contents/MacOS/Herdr");
    fs::create_dir_all(app.parent().unwrap()).unwrap();
    fs::write(
        &app,
        r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
case "$1" in
    ls) printf '[]\n' ;;
    server) printf '{"core":{"id":"synthetic-core"},"pid":%s}\n' "$PPID" ;;
    do) printf '%s\n' "$2" >> create-attempts; exit 1 ;;
    *) exit 2 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&app, fs::Permissions::from_mode(0o700)).unwrap();
    let pivm = home.join("pivm");
    fs::write(&pivm, "not an executable").unwrap();
    let agent = tempfile::tempdir().unwrap();
    let agent_root = agent.path().canonicalize().unwrap();
    let guest_root = workspace.clone();
    let cli = app.clone();
    let launcher = InteractiveLauncher::with_desktop(
        Config {
            home: home.clone(),
            database: db,
            desktop_app: app.clone(),
            desktop_bundle: bundle,
            core: app.clone(),
            pivm,
        },
        move |cwd| {
            ensure!(cwd.ends_with("accepted"), "simulated mount refusal");
            Ok(GuestScope {
                workspace: guest_root.clone(),
                mount_covers: vec![guest_root.clone(), agent_root.clone()],
                session_root: agent_root.join("sessions"),
                guest_workspace: guest_root.clone(),
                guest_session_root: agent_root.join("sessions"),
                guest_mounts: vec![guest_root.clone(), agent_root.clone()],
                excluded_handoff_mount: PathBuf::from("/synthetic-handoffs"),
                git_common: None,
                limactl: cli.clone(),
                lima_home: guest_root.clone(),
                instance: "synthetic".into(),
            })
        },
        None,
        None,
        |config| Desktop::new(&config.desktop_app, &config.core),
    )
    .unwrap();
    let definitions: Vec<_> = ["accepted", "rejected"]
        .into_iter()
        .map(|name| {
            let body = format!(
                "+++\nschedule = '0 9 * * *'\ncwd = '{}'\n+++\nSynthetic",
                workspace.join(name).display()
            );
            store::Definition {
                name: name.into(),
                schedule: "0 9 * * *".into(),
                timezone: "UTC".into(),
                body,
            }
        })
        .collect();
    store
        .deploy(
            Snapshot {
                alias: "fixture",
                repository: &workspace,
                revision: "synthetic",
                routines: &definitions,
            },
            now(),
        )
        .unwrap();
    let mut executions = Vec::new();
    for definition in definitions {
        let authored = parse(definition.body.as_bytes()).unwrap();
        let reference = now();
        let prompt = prepare_manual(
            &authored,
            DateTime::from_timestamp(reference, 0).unwrap(),
            None,
        )
        .unwrap();
        let id = RoutineId::new("fixture", &definition.name).unwrap();
        let Claim::Claimed(execution) = store
            .claim(
                store::RoutineId {
                    source: id.source(),
                    name: id.name(),
                },
                1,
                Trigger::Manual {
                    reference_at: reference,
                },
                reference,
            )
            .unwrap()
        else {
            panic!("expected a fresh claim");
        };
        assert!(
            store
                .authorize_launch(execution, &scheduler::prompt_digest(&prompt), reference)
                .unwrap()
        );
        let pending = PendingLaunch::new(&Launch {
            execution,
            id: &id,
            definition: &authored,
            prompt: &prompt,
        })
        .unwrap();
        assert!(
            launcher
                .queue
                .try_send(Job {
                    pending,
                    cwd: workspace.join(&definition.name),
                    space: "Fixture".into(),
                    name: id.to_string(),
                    disable_resources: true
                })
                .is_ok()
        );
        executions.push(execution);
    }
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let first = store.execution(executions[0]).unwrap().unwrap();
        let second = store.execution(executions[1]).unwrap().unwrap();
        if first.status == Status::Failed && second.status == Status::Failed {
            assert!(first.unresolved);
            assert!(!second.unresolved);
            assert!(first.terminal_ref.is_none());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "worker did not record synthetic launch failures"
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        fs::read_to_string(app.parent().unwrap().join("create-attempts")).unwrap(),
        "space.new\n"
    );
    assert_eq!(
        store
            .unsettled()
            .unwrap()
            .iter()
            .map(|row| row.id)
            .collect::<Vec<_>>(),
        [executions[0]]
    );
}
