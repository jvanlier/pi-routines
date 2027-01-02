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
fn repository_approval_is_local_to_the_verified_repo_and_mount() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    fs::create_dir(&workspace).unwrap();
    git(&workspace, &["init", "--bare", ".git"]).unwrap();
    let common = workspace.join(".git");
    // Create a commit without hooks, a checkout, or personal Git config.
    let tree = git(&common, &["mktree"]).unwrap();
    let tree = std::str::from_utf8(&tree).unwrap().trim();
    let commit = git(
        &common,
        &[
            "-c",
            "user.name=Synthetic",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgSign=false",
            "commit-tree",
            tree,
            "-m",
            "synthetic",
        ],
    )
    .unwrap();
    let commit = std::str::from_utf8(&commit).unwrap().trim();
    git(&common, &["update-ref", "refs/heads/main", commit]).unwrap();
    let cwd = workspace.join("main");
    let sibling = workspace.join("sibling");
    git(&common, &["worktree", "add", cwd.to_str().unwrap(), "main"]).unwrap();
    git(
        &common,
        &[
            "worktree",
            "add",
            "-b",
            "sibling",
            sibling.to_str().unwrap(),
            "main",
        ],
    )
    .unwrap();
    let outside = root.join("workspace-other");
    fs::create_dir(&outside).unwrap();
    git(&outside, &["init"]).unwrap();
    let outside_common = outside.join(".git");
    let mut guest = GuestScope {
        workspace: workspace.clone(),
        mount_covers: vec![workspace.clone(), root.join("agent")],
        session_root: root.join("agent/sessions"),
        guest_workspace: workspace.clone(),
        guest_session_root: root.join("agent/sessions"),
        guest_mounts: vec![workspace.clone(), root.join("agent")],
        excluded_handoff_mount: root.join("handoffs"),
        git_common: Some(common.clone()),
        repository_trust_scope_verified: true,
        limactl: PathBuf::from("/usr/bin/false"),
        lima_home: root.clone(),
        instance: "synthetic".into(),
    };
    guest.validate(&cwd, &root.join("private/db")).unwrap();
    let approvals = [RepositoryApproval::from_worktree(&cwd).unwrap()];
    let mut recipe = Recipe {
        cwd: cwd.clone(),
        pivm: root.join("pivm"),
        extensions: vec![],
        selectors: Selectors {
            slot: None,
            enable: Some(vec!["none".into()]),
        },
        repo_approval: guest.repository_approval(&cwd, &[]).unwrap(),
        fixture: false,
        fixture_home: None,
        expected_home: None,
    };
    assert_eq!(recipe.options(), ["--no-handoffs", "--enable", "none"]);
    recipe.repo_approval = guest.repository_approval(&cwd, &approvals).unwrap();
    assert_eq!(
        recipe.options(),
        ["--no-handoffs", "--approve", "--enable", "none"]
    );
    assert!(
        guest
            .repository_approval(&sibling, &approvals)
            .unwrap()
            .is_some()
    );
    assert!(
        guest
            .verify_target(&sibling, Some(approvals[0].identity))
            .is_ok()
    );
    assert!(
        guest
            .verify_target(&outside, Some(approvals[0].identity))
            .is_err()
    );
    assert!(
        guest
            .repository_approval(&cwd.join(".git"), &approvals)
            .is_err()
    );
    guest.git_common = Some(outside_common);
    assert!(
        guest
            .repository_approval(&outside, &approvals)
            .unwrap()
            .is_none()
    );
    guest.git_common = Some(common.clone());
    guest.repository_trust_scope_verified = false;
    assert!(guest.repository_approval(&cwd, &approvals).is_err());
    guest.repository_trust_scope_verified = true;
    guest.mount_covers.push(root.clone());
    assert!(guest.repository_approval(&cwd, &approvals).is_err());
    guest.mount_covers.pop();
    guest.guest_mounts.push(root.clone());
    assert!(guest.repository_approval(&cwd, &approvals).is_err());
    guest.guest_mounts.pop();
    let external = root.join("external");
    let external = external.to_str().unwrap();
    git(
        &common,
        &["worktree", "add", "-b", "external", external, "main"],
    )
    .unwrap();
    assert!(guest.repository_approval(&cwd, &approvals).is_err());
    assert!(recipe.repo_approval.as_ref().unwrap().verify(&cwd).is_err());
    git(&common, &["worktree", "remove", external]).unwrap();
    fs::rename(&common, workspace.join("old.git")).unwrap();
    git(&workspace, &["init", "--bare", ".git"]).unwrap();
    assert!(recipe.repo_approval.as_ref().unwrap().verify(&cwd).is_err());
}

#[test]
fn leading_at_prompt_is_recorded_as_non_start_before_queueing() {
    let private = tempfile::tempdir().unwrap();
    let cwd = private.path().canonicalize().unwrap();
    let (queue, jobs) = mpsc::sync_channel(1);
    let launcher = InteractiveLauncher {
        queue,
        stopped: Arc::new(AtomicBool::new(false)),
        home: cwd.clone(),
        database: cwd.join("fixture.db"),
        config: Arc::new(Config {
            home: cwd.clone(),
            database: cwd.join("fixture.db"),
            desktop_app: cwd.join("unused-app"),
            desktop_bundle: cwd.join("unused.app"),
            core_socket: cwd.join("unused.sock"),
            pivm: cwd.join("unused-pivm"),
            approved_repositories: Vec::new(),
        }),
    };
    let body = format!(
        "+++\nschedule = '0 9 * * *'\ncwd = '{}'\n+++\n@synthetic-path",
        cwd.display()
    );
    let definition = parse(body.as_bytes()).unwrap();
    let id = RoutineId::new("fixture", "prompt").unwrap();
    for input in ["@", "@synthetic-path", "@ file\nmore prose"] {
        assert!(validate_prompt(input).is_err());
    }
    for input in [
        "Email @someone",
        " @someone",
        "--leading dash",
        "/skill:desktop-fixture use @someone",
    ] {
        assert!(validate_prompt(input).is_ok());
    }

    let database = cwd.join("state.sqlite");
    let mut store = Store::open(&database).unwrap();
    store
        .deploy(
            Snapshot {
                alias: "fixture",
                repository: &cwd,
                revision: "synthetic",
                routines: &[store::Definition {
                    name: id.name().into(),
                    schedule: definition.schedule.to_string(),
                    timezone: definition.timezone.name().into(),
                    body,
                }],
            },
            now(),
        )
        .unwrap();
    let (send, events) = mpsc::channel();
    let (reply, outcome) = mpsc::channel();
    send.send(scheduler::Event::Manual {
        id,
        at: None,
        reply,
    })
    .unwrap();
    send.send(scheduler::Event::Shutdown).unwrap();
    scheduler::run(store, launcher, events).unwrap();
    let scheduler::ManualOutcome::Failed(execution) = outcome.recv().unwrap().unwrap() else {
        panic!("expected a confirmed non-start");
    };
    let store = Store::open(&database).unwrap();
    let row = store.execution(execution).unwrap().unwrap();
    assert_eq!(row.status, Status::Failed);
    assert!(!row.unresolved && row.terminal_ref.is_none());
    assert!(matches!(
        jobs.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
    let evidence = store.events(execution).unwrap();
    assert_eq!(evidence.len(), 1);
    assert!(evidence[0].detail.contains("edit the routine"));
    assert!(!evidence[0].detail.contains("synthetic-path"));
}

#[test]
fn worker_settles_closed_desktop_and_keeps_lost_create_excluded_without_replay() {
    let private = tempfile::tempdir_in("/private/tmp").unwrap();
    let home = private.path().canonicalize().unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let workspace = workspace.path().canonicalize().unwrap();
    fs::create_dir(workspace.join("closed")).unwrap();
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
    let first = std::cell::Cell::new(true);
    let core_socket = crate::interactive::desktop::tests::fake_core(&home);
    let launcher = InteractiveLauncher::with_desktop(
        Config {
            home: home.clone(),
            database: db,
            desktop_app: app.clone(),
            desktop_bundle: bundle,
            core_socket: core_socket.clone(),
            pivm,
            approved_repositories: vec![],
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
                repository_trust_scope_verified: false,
                limactl: cli.clone(),
                lima_home: guest_root.clone(),
                instance: "synthetic".into(),
            })
        },
        None,
        None,
        move |config| {
            if first.replace(false) {
                Desktop::ready_with_lookup(
                    &config.desktop_app,
                    &config.core_socket,
                    &config.desktop_bundle,
                    |_, _| Ok(None),
                )
            } else {
                Desktop::connect(config.desktop_app.clone(), &config.core_socket, None)
            }
        },
    )
    .unwrap();
    let definitions: Vec<_> = ["closed", "accepted", "rejected"]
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
            now() - 1,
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
                Trigger::Scheduled {
                    tick: reference,
                    stale: false,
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
                    selectors: Selectors::default(),
                })
                .is_ok()
        );
        executions.push(execution);
    }
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let closed = store.execution(executions[0]).unwrap().unwrap();
        let uncertain = store.execution(executions[1]).unwrap().unwrap();
        let rejected = store.execution(executions[2]).unwrap().unwrap();
        if [closed.status, uncertain.status, rejected.status] == [Status::Failed; 3] {
            assert!(uncertain.unresolved && uncertain.terminal_ref.is_none());
            assert!(!rejected.unresolved);
            assert!(
                !closed.unresolved
                    && closed.terminal_ref.is_none()
                    && closed.finalized_at.is_some()
            );
            assert!(store.outcome_timing(closed.id).unwrap().is_none());
            let events = store.events(closed.id).unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].kind, "failed");
            assert_eq!(events[0].detail, DESKTOP_NOT_RUNNING);
            let mut messages = Vec::new();
            crate::notifications::dispatch_pending(
                &mut store,
                now(),
                || true,
                |text| {
                    messages.push(text.to_owned());
                    Ok::<_, ()>(())
                },
            )
            .unwrap();
            assert_eq!(messages.len(), 3);
            assert_eq!(
                messages[0],
                format!("fixture:closed · #{} — {DESKTOP_NOT_RUNNING}", closed.id)
            );
            assert_eq!(
                store
                    .claim(
                        store::RoutineId {
                            source: "fixture",
                            name: "closed"
                        },
                        1,
                        Trigger::Scheduled {
                            tick: closed.tick.unwrap(),
                            stale: false
                        },
                        now(),
                    )
                    .unwrap(),
                Claim::AlreadyHandled
            );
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
        [executions[1]]
    );
    drop(std::os::unix::net::UnixStream::connect(&core_socket).unwrap());
}
