use std::{fs, os::unix::fs::PermissionsExt, sync::mpsc};

use chrono::DateTime;
use tempfile::TempDir;

use super::*;
use crate::{
    definition::{self, RoutineId},
    render::{PreparedPrompt, prepare_manual},
    scheduler::{self, Event, ManualOutcome},
    store::{self, Claim, Snapshot, Trigger},
};

const SESSION: &str = "synthetic-session";

struct Fixture {
    root: TempDir,
    workspace: PathBuf,
    database: PathBuf,
    id: i64,
    at: i64,
    definition: definition::Definition,
    prompt: PreparedPrompt,
}

impl Fixture {
    fn new(at: i64, options: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().canonicalize().unwrap();
        let workspace = path.join("workspace");
        let state = path.join("host-state");
        for directory in [&workspace, &state, &path.join("sessions")] {
            fs::create_dir(directory).unwrap();
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let database = state.join("state.db");
        let mut store = Store::open(&database).unwrap();
        let body = format!(
            "+++\nschedule = \"0 9 * * *\"\ntimezone = \"UTC\"\ncwd = {:?}\ninteractive = false\nslot = \"balanced\"\nenable = [\"none\"]\n{options}+++\nSynthetic prompt\nSecond line\n",
            workspace.to_str().unwrap()
        );
        let definition = definition::parse(body.as_bytes()).unwrap();
        let id = RoutineId::new("synthetic", "headless").unwrap();
        store
            .deploy(
                Snapshot {
                    alias: id.source(),
                    repository: &path.join("synthetic.git"),
                    revision: "fixture",
                    routines: &[store::Definition {
                        name: id.name().into(),
                        schedule: "0 9 * * *".into(),
                        timezone: "UTC".into(),
                        body,
                    }],
                },
                at - 1,
            )
            .unwrap();
        let generation = store.routines().unwrap()[0].generation;
        let Claim::Claimed(id) = store
            .claim(
                store::RoutineId {
                    source: id.source(),
                    name: id.name(),
                },
                generation,
                Trigger::Manual { reference_at: at },
                at,
            )
            .unwrap()
        else {
            panic!("expected a fresh claim")
        };
        let prompt =
            prepare_manual(&definition, DateTime::from_timestamp(at, 0).unwrap(), None).unwrap();
        assert!(
            store
                .authorize_launch(id, &prompt_digest(&prompt), at)
                .unwrap()
        );
        Self {
            root,
            workspace,
            database,
            id,
            at,
            definition,
            prompt,
        }
    }

    fn store(&self) -> Store {
        Store::open(&self.database).unwrap()
    }

    fn launch(&self, scenario: &str, instance: &str) -> HeadlessLauncher {
        let home = self.root.path().canonicalize().unwrap();
        let pivm = home.join("pivm");
        let limactl = home.join("limactl");
        for binary in [&pivm, &limactl] {
            fs::write(
                binary,
                include_bytes!("../../../tests/fixtures/headless-pivm.mjs"),
            )
            .unwrap();
            fs::set_permissions(binary, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(self.workspace.join("scenario"), scenario).unwrap();
        let workspace = self.workspace.clone();
        let sessions = home.join("sessions");
        let lima_home = home.clone();
        let instance = instance.to_owned();
        let mut launcher = HeadlessLauncher::new(
            Config {
                home,
                database: self.database.clone(),
                pivm,
            },
            move |cwd| {
                ensure!(cwd == workspace, "unexpected fixture cwd");
                Ok(GuestScope {
                    workspace: workspace.clone(),
                    mount_covers: vec![workspace.clone(), sessions.clone()],
                    session_root: sessions.clone(),
                    guest_workspace: workspace.clone(),
                    guest_session_root: sessions.clone(),
                    guest_mounts: vec![workspace.clone(), sessions.clone()],
                    excluded_handoff_mount: PathBuf::from("/synthetic-handoffs"),
                    git_common: None,
                    repository_trust_scope_verified: false,
                    limactl: limactl.clone(),
                    lima_home: lima_home.clone(),
                    instance: instance.clone(),
                })
            },
        )
        .unwrap();
        assert!(
            launcher
                .launch(Launch {
                    execution: self.id,
                    id: &RoutineId::new("synthetic", "headless").unwrap(),
                    definition: &self.definition,
                    prompt: &self.prompt,
                })
                .is_ok()
        );
        launcher
    }

    fn wait(&self, detail: &str, unresolved: bool) -> store::Execution {
        let store = self.store();
        let until = Instant::now() + Duration::from_secs(8);
        loop {
            let row = store.execution(self.id).unwrap().unwrap();
            let events = store.events(self.id).unwrap();
            if row.unresolved == unresolved
                && row.finalized_at.is_some()
                && events.iter().any(|event| event.detail == detail)
            {
                assert!(
                    events
                        .iter()
                        .all(|event| !event.detail.contains("synthetic-private"))
                );
                return row;
            }
            assert!(
                Instant::now() < until,
                "expected {detail}; got {row:?}, {events:?}"
            );
            thread::sleep(POLL);
        }
    }
}

#[test]
fn full_adapter_requires_a_scoped_report_clean_exit_and_verified_guest_stop() {
    for (scenario, instance, detail, unresolved, delivered) in [
        ("success", "synthetic", "clean exit", false, true),
        ("success", "synthetic-delayed", "clean exit", false, true),
        ("retry", "synthetic", "clean exit", false, true),
        ("large", "synthetic", "clean exit", false, true),
        (
            "success",
            "synthetic-live",
            "headless guest cleanup unconfirmed",
            true,
            true,
        ),
        (
            "success",
            "synthetic-unknown",
            "headless guest cleanup unconfirmed",
            true,
            true,
        ),
        (
            "missing",
            "synthetic",
            "missing outcome report",
            false,
            true,
        ),
        (
            "invalid",
            "synthetic",
            "invalid outcome evidence; verify armed channel and turn sequence",
            false,
            true,
        ),
        ("attention", "synthetic", "headless attention", false, true),
        (
            "reported-failure",
            "synthetic",
            "reported failure",
            false,
            true,
        ),
        (
            "question",
            "synthetic",
            "headless session requested input",
            false,
            true,
        ),
        (
            "trust",
            "synthetic",
            "headless project trust prompt",
            true,
            false,
        ),
        (
            "tty",
            "synthetic",
            "headless launcher required a TTY",
            true,
            false,
        ),
        (
            "abort",
            "synthetic",
            "headless agent aborted or errored",
            false,
            true,
        ),
        (
            "settle-abort",
            "synthetic",
            "agent aborted or errored",
            false,
            true,
        ),
        (
            "nonzero",
            "synthetic",
            "headless launcher exited without clean completion",
            false,
            true,
        ),
        (
            "crash",
            "synthetic",
            "headless launcher exited without clean completion",
            false,
            true,
        ),
        (
            "extra-turn",
            "synthetic",
            "invalid headless RPC evidence",
            false,
            true,
        ),
        (
            "malformed",
            "synthetic",
            "invalid headless RPC evidence",
            false,
            true,
        ),
        (
            "foreign",
            "synthetic",
            "headless guest or session correlation failed",
            true,
            false,
        ),
        (
            "rebind",
            "synthetic",
            "headless guest or session correlation failed",
            false,
            true,
        ),
    ] {
        let fixture = Fixture::new(now(), "");
        let _launcher = fixture.launch(scenario, instance);
        let row = fixture.wait(detail, unresolved);
        assert_eq!(
            row.status,
            if detail == "clean exit" {
                Status::Succeeded
            } else {
                Status::Failed
            },
            "{scenario}"
        );
        if delivered {
            assert_eq!(
                fs::read_to_string(fixture.workspace.join("delivery-count")).unwrap(),
                "one\n"
            );
            assert!(row.session_ref.is_some(), "{scenario}");
            assert!(row.process_ref.is_some(), "{scenario}");
        } else {
            assert!(
                !fixture.workspace.join("delivery-count").exists(),
                "{scenario}"
            );
        }
        assert!(row.terminal_ref.is_none(), "{scenario}");
    }
}

#[test]
fn wake_checks_both_persisted_deadlines_at_exact_boundaries() {
    for (override_text, runtime_secs) in [("", 4 * 60 * 60), ("timeout = \"7s\"\n", 7)] {
        let fixture = Fixture::new(1000, override_text);
        let mut store = fixture.store();
        let channel = store.arm_outcomes(fixture.id, &fixture.workspace).unwrap();
        let deadline = store.outcome_startup_deadline(fixture.id).unwrap().unwrap();
        let stopped = AtomicBool::new(false);
        let mut clock = fixture.at;
        let mut collector = Collector::new(fixture.id, &channel, deadline, fixture.at);
        assert_eq!(deadline, clock + 600);
        clock += 700;
        assert_eq!(collector.check(clock, &stopped), Err(Fault::Startup));
        clock = deadline - 1;
        assert_eq!(collector.check(clock, &stopped), Ok(()));
        let root = channel.extension().parent().unwrap().to_path_buf();
        let token = fs::read_to_string(root.join("current")).unwrap();
        fs::write(
            root.join(format!("binding-{token}/ready.json")),
            format!("{}\n", json!({"v":1, "execution":token, "session":SESSION})),
        )
        .unwrap();
        collector.session = Some(SESSION.into());
        collector
            .record(&mut store, clock, Signal::Attached)
            .unwrap();
        collector.phase = Phase::Working;
        collector
            .frame(&mut store, clock, &json!({"type":"turn_start"}))
            .unwrap();
        let reopened = fixture.store();
        assert_eq!(
            reopened.outcome_runtime_deadline(fixture.id).unwrap(),
            Some(clock + runtime_secs)
        );
        assert_eq!(reopened.outcome_startup_deadline(fixture.id).unwrap(), None);
        assert_eq!(collector.check(clock + runtime_secs - 1, &stopped), Ok(()));
        assert_eq!(
            collector.check(clock + runtime_secs, &stopped),
            Err(Fault::Runtime)
        );
        assert_eq!(
            collector.check(clock + runtime_secs + 100, &stopped),
            Err(Fault::Runtime)
        );
        finish_failure(
            &mut store,
            fixture.id,
            clock + runtime_secs,
            Fault::Runtime,
            true,
        );
        assert!(store.execution(fixture.id).unwrap().unwrap().unresolved);
    }
}

#[test]
fn restart_does_not_dispatch_an_unresolved_assignment_again() {
    struct NoReplay;
    impl Launcher for NoReplay {
        fn launch(&mut self, _: Launch<'_>) -> Result<(), LaunchFailure> {
            panic!("unexpected dispatch")
        }
    }
    let fixture = Fixture::new(now(), "");
    {
        let _launcher = fixture.launch("success", "synthetic-unknown");
        fixture.wait("headless guest cleanup unconfirmed", true);
    }
    let (events, receiver) = mpsc::channel();
    let (reply, result) = mpsc::channel();
    events
        .send(Event::Manual {
            id: RoutineId::new("synthetic", "headless").unwrap(),
            at: None,
            reply,
        })
        .unwrap();
    events.send(Event::Shutdown).unwrap();
    scheduler::run(fixture.store(), NoReplay, receiver).unwrap();
    assert!(matches!(
        result.recv().unwrap().unwrap(),
        ManualOutcome::Blocked(_)
    ));
    assert_eq!(
        fs::read_to_string(fixture.workspace.join("delivery-count")).unwrap(),
        "one\n"
    );
}
