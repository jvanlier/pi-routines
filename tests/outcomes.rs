use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use pi_routines::store::outcomes::{Applied, Channel, Observation, Signal, Timing};
use pi_routines::store::{
    Claim, Definition, EventKind, Evidence, RoutineId, Snapshot, Status, Store, Trigger,
};
use serde_json::{Value, json};
use tempfile::TempDir;

const SESSION: &str = "session-fixture";
const ROUTINE: RoutineId<'_> = RoutineId {
    source: "synthetic",
    name: "check",
};

struct Runtime {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl Runtime {
    fn new(extension: &Path) -> Self {
        let mut child = Command::new("node")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/outcome-runtime.mjs"))
            .arg(extension)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("Node is required for the synthetic outcome integration tests");
        Self {
            stdin: child.stdin.take(),
            stdout: BufReader::new(child.stdout.take().unwrap()),
            child,
        }
    }

    fn send(&mut self, value: Value) -> Value {
        writeln!(self.stdin.as_mut().unwrap(), "{value}").unwrap();
        let mut response = String::new();
        assert_ne!(self.stdout.read_line(&mut response).unwrap(), 0);
        serde_json::from_str(&response).unwrap()
    }

    fn event(&mut self, event: &str) -> Value {
        self.send(json!({"event": event}))
    }

    fn report(&mut self, status: &str) -> bool {
        self.send(json!({"event":"report", "status":status, "summary":"synthetic-only detail"}))["submitted"]
            == true
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.wait();
    }
}

struct Assignment {
    _dir: TempDir,
    mount: PathBuf,
    db: PathBuf,
    store: Store,
    id: i64,
    channel: Channel,
    next: i64,
}

impl Assignment {
    fn new(interactive: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().join("isolated-workspace");
        fs::create_dir(&mount).unwrap();
        let db = dir.path().join("host-only.db");
        let mut store = Store::open(&db).unwrap();
        let body = format!(
            "+++\nschedule = \"0 9 * * *\"\ntimezone = \"UTC\"\ncwd = \".\"\ninteractive = {interactive}\n+++\nSynthetic fixture only."
        );
        store
            .deploy(
                Snapshot {
                    alias: ROUTINE.source,
                    repository: &dir.path().join("synthetic.git"),
                    revision: "fixture",
                    routines: &[Definition {
                        name: ROUTINE.name.into(),
                        schedule: "0 9 * * *".into(),
                        timezone: "UTC".into(),
                        body,
                    }],
                },
                0,
            )
            .unwrap();
        let Claim::Claimed(id) = store
            .claim(
                ROUTINE,
                1,
                Trigger::Scheduled {
                    tick: 1,
                    stale: false,
                },
                1,
            )
            .unwrap()
        else {
            panic!("claim expected")
        };
        assert!(store.arm_outcomes(id, &mount).is_err());
        assert!(store.authorize_launch(id, "fixture-digest", 1).unwrap());
        assert!(store.arm_outcomes(id, dir.path()).is_err());
        let channel = store.arm_outcomes(id, &mount).unwrap();
        assert!(store.arm_outcomes(id, &mount).is_err());
        Self {
            _dir: dir,
            mount,
            db,
            store,
            id,
            channel,
            next: 1,
        }
    }

    fn dir(&self) -> PathBuf {
        let entry = self.channel.extension();
        let root = entry.parent().unwrap();
        root.join(format!(
            "binding-{}",
            fs::read_to_string(root.join("current")).unwrap()
        ))
    }

    fn observing(
        &mut self,
        sequence: i64,
        at: i64,
        session: &str,
        signal: Signal,
    ) -> anyhow::Result<Applied> {
        self.store.record_outcome(
            self.id,
            &self.channel,
            Observation {
                sequence,
                at,
                session: Some(session),
                signal,
            },
        )
    }

    fn signal(&mut self, at: i64, signal: Signal) -> Applied {
        let recorded = self.observing(self.next, at, SESSION, signal).unwrap();
        self.next += 1;
        recorded
    }

    fn attached(&mut self) -> Runtime {
        let mut runtime = Runtime::new(&self.channel.extension());
        assert_eq!(runtime.event("startup")["registered"], true);
        assert_eq!(self.signal(2, Signal::Attached), Applied::Recorded);
        runtime
    }

    fn start(&mut self, runtime: &mut Runtime, turn: u32, at: i64) {
        runtime.event("turn_start");
        self.signal(at, Signal::Start(turn));
    }

    fn end(&mut self, runtime: &mut Runtime, turn: u32, at: i64, clean: bool) -> Applied {
        runtime.event("turn_end");
        self.signal(at, Signal::End { turn, clean })
    }

    fn execution(&self) -> pi_routines::store::Execution {
        self.store.execution(self.id).unwrap().unwrap()
    }

    fn reopen(&mut self) {
        self.store = Store::open(&self.db).unwrap();
        self.channel = self.store.reopen_outcomes(self.id, &self.mount).unwrap();
    }
}

#[test]
fn observed_trust_suspends_startup_budget_without_implying_approval_or_work() {
    let mut a = Assignment::new(true);
    assert_eq!(a.store.outcome_startup_deadline(a.id).unwrap(), Some(601));
    let status_event = |a: &mut Assignment, sequence, at, signal| {
        a.store.record_outcome(
            a.id,
            &a.channel,
            Observation {
                sequence,
                at,
                session: None,
                signal,
            },
        )
    };
    assert!(status_event(&mut a, 1, 10, Signal::TrustResume).is_err());
    assert_eq!(
        status_event(&mut a, 1, 100, Signal::TrustWait).unwrap(),
        Applied::Recorded
    );
    assert_eq!(a.execution().status, Status::Waiting);
    assert!(
        a.store
            .record(
                a.id,
                Evidence {
                    sequence: 2,
                    turn: None,
                    at: 101,
                    kind: EventKind::Transition {
                        to: Status::Starting,
                        unresolved: false
                    },
                    detail: "not observed by trust receiver"
                }
            )
            .is_err()
    );
    assert_eq!(a.store.outcome_startup_deadline(a.id).unwrap(), None);
    a.reopen();
    assert_eq!(a.store.outcome_startup_deadline(a.id).unwrap(), None);
    assert_eq!(
        status_event(&mut a, 2, 1_000, Signal::TrustResume).unwrap(),
        Applied::Recorded
    );
    assert_eq!(a.execution().status, Status::Starting);
    assert_eq!(a.store.outcome_startup_deadline(a.id).unwrap(), Some(1_501));
    assert_eq!(
        a.store
            .outcome_timing(a.id)
            .unwrap()
            .unwrap()
            .waiting_seconds,
        900
    );
    assert_eq!(
        a.store.outcome_timing(a.id).unwrap().unwrap().first_work_at,
        None
    );

    let mut headless = Assignment::new(false);
    assert!(status_event(&mut headless, 1, 5, Signal::TrustWait).is_err());
    let mut expired = Assignment::new(true);
    assert!(status_event(&mut expired, 1, 600, Signal::StartupTimeout).is_err());
    assert!(status_event(&mut expired, 1, 601, Signal::TrustWait).is_err());
    assert_eq!(
        status_event(&mut expired, 1, 601, Signal::StartupTimeout).unwrap(),
        Applied::Recorded
    );
    assert_eq!(expired.execution().status, Status::Failed);
    assert!(expired.execution().unresolved);
    assert_eq!(
        expired.store.events(expired.id).unwrap()[0].detail,
        "interactive startup timed out"
    );
}

#[test]
fn scheduled_only_and_headless_success_requires_independent_exit() {
    let mut a = Assignment::new(false);
    let mut ordinary = Runtime::new(&a.channel.extension());
    assert_eq!(
        ordinary.send(json!({"event":"startup", "load":false}))["registered"],
        false
    );
    assert_eq!(
        ordinary.send(json!({"event":"startup", "restored":true}))["registered"],
        false
    );
    assert!(!a.dir().join("consumed").exists());
    let mut unarmed = Runtime::new(&a.mount.join("extension.ts"));
    fs::copy(
        a.channel.extension().with_file_name("journal.mjs"),
        a.mount.join("journal.mjs"),
    )
    .unwrap();
    assert_eq!(unarmed.event("startup")["registered"], false);
    let mut runtime = a.attached();
    assert_eq!(ordinary.event("startup")["registered"], false);
    assert_eq!(
        a.observing(1, 2, SESSION, Signal::Attached).unwrap(),
        Applied::Duplicate
    );
    assert!(a.observing(1, 3, SESSION, Signal::Attached).is_err());
    assert!(
        a.observing(2, 3, "stale-session", Signal::Start(1))
            .is_err()
    );
    assert!(a.observing(3, 3, SESSION, Signal::Start(1)).is_err());
    a.start(&mut runtime, 1, 3);
    assert!(runtime.report("success"));
    assert!(
        !fs::read_to_string(a.dir().join("report-1.json"))
            .unwrap()
            .contains("synthetic-only detail")
    );
    assert!(!a.mount.join("host-only.db").exists());
    a.signal(4, Signal::ResultReady(1));
    a.end(&mut runtime, 1, 5, true);
    a.start(&mut runtime, 2, 6);
    a.end(&mut runtime, 2, 7, true);
    a.signal(8, Signal::Settled { clean: true });
    assert_eq!(a.execution().status, Status::Working);
    a.reopen();
    assert_eq!(a.execution().status, Status::Working);
    runtime.event("session_shutdown");
    a.signal(10, Signal::Exited { clean: true });
    assert_eq!(a.execution().status, Status::Succeeded);
    assert_eq!(a.execution().finalized_at, Some(10));
    assert!(a.dir().join("disarmed").exists());
}

#[test]
fn interactive_question_resume_and_post_success_continuation_do_not_change_history() {
    let mut a = Assignment::new(true);
    let mut runtime = a.attached();
    a.start(&mut runtime, 1, 3);
    a.signal(5, Signal::Question);
    assert_eq!(a.execution().status, Status::Waiting);
    let waiting_sequence = a.next - 1;
    a.reopen();
    assert_eq!(
        a.observing(waiting_sequence, 5, SESSION, Signal::Question)
            .unwrap(),
        Applied::Duplicate
    );
    a.signal(11, Signal::Resume);
    a.end(&mut runtime, 1, 12, true);
    a.start(&mut runtime, 2, 13);
    assert!(runtime.report("success"));
    a.end(&mut runtime, 2, 14, true);
    a.signal(15, Signal::Settled { clean: true });
    assert_eq!(a.execution().status, Status::Succeeded);
    let timing = Timing {
        first_work_at: Some(3),
        active_seconds: 6,
        waiting_seconds: 6,
    };
    assert_eq!(a.store.outcome_timing(a.id).unwrap(), Some(timing));
    let events = a.store.events(a.id).unwrap();
    assert_eq!(events.iter().filter(|e| e.kind == "waiting").count(), 1);
    assert_eq!(
        runtime.event("before_agent_start")["active"],
        json!(["unrelated_tool"])
    );
    runtime.event("turn_start");
    assert!(!runtime.report("failure"));
    runtime.event("turn_end");
    assert!(!a.dir().join("turn-3.json").exists());
    assert_eq!(a.signal(20, Signal::Start(3)), Applied::Disarmed);
    // Simulate a crash after the DB commit and before the marker reached disk.
    fs::remove_file(a.dir().join("disarmed")).unwrap();
    assert_eq!(
        runtime.send(json!({"event":"startup", "restored":true}))["registered"],
        false
    );
    a.reopen();
    assert!(a.dir().join("disarmed").exists());
    assert_eq!(a.store.outcome_timing(a.id).unwrap(), Some(timing));
    assert_eq!(a.store.events(a.id).unwrap(), events);
    assert_eq!(a.execution().finalized_at, Some(15));
}

#[test]
fn abort_or_unproven_completion_defeats_success() {
    for (signal, expected_unresolved) in [
        (Signal::Settled { clean: false }, true),
        (Signal::Lost, true),
        (Signal::Exited { clean: true }, false),
        (Signal::Exited { clean: false }, false),
    ] {
        let mut a = Assignment::new(false);
        let mut runtime = a.attached();
        a.start(&mut runtime, 1, 3);
        assert!(runtime.report("success"));
        a.end(&mut runtime, 1, 5, true);
        a.reopen();
        a.signal(20, signal);
        assert_eq!(a.execution().status, Status::Failed);
        assert_eq!(a.execution().unresolved, expected_unresolved);
        assert!(a.dir().join("disarmed").exists());
        if matches!(signal, Signal::Lost) {
            assert_eq!(
                a.store
                    .outcome_timing(a.id)
                    .unwrap()
                    .unwrap()
                    .active_seconds,
                2
            );
            assert_eq!(
                a.store
                    .claim(ROUTINE, 1, Trigger::Manual { reference_at: 21 }, 21)
                    .unwrap(),
                Claim::Blocked(a.id)
            );
            assert!(
                !a.store
                    .authorize_launch(a.id, "fixture-digest", 21)
                    .unwrap()
            );
        }
    }
    let mut a = Assignment::new(true);
    let mut runtime = a.attached();
    a.start(&mut runtime, 1, 3);
    assert!(runtime.report("success"));
    a.end(&mut runtime, 1, 4, true);
    a.start(&mut runtime, 2, 5);
    a.end(&mut runtime, 2, 6, false);
    a.signal(7, Signal::Settled { clean: true });
    assert_eq!(a.execution().status, Status::Failed);
}

#[test]
fn attention_and_missing_reports_wait_only_in_interactive_mode() {
    for status in [None, Some("needs_attention"), Some("failure")] {
        for interactive in [true, false] {
            let mut a = Assignment::new(interactive);
            let mut runtime = a.attached();
            a.start(&mut runtime, 1, 3);
            if let Some(status) = status {
                assert!(runtime.report(status));
                a.signal(4, Signal::ResultReady(1));
            }
            if !interactive && status == Some("needs_attention") {
                assert_eq!(a.execution().status, Status::Failed);
                assert!(a.execution().unresolved);
                continue;
            }
            a.end(&mut runtime, 1, 5, true);
            a.signal(6, Signal::Settled { clean: true });
            if interactive && status != Some("failure") {
                assert_eq!(a.execution().status, Status::Waiting);
                a.signal(7, Signal::Resume);
                a.start(&mut runtime, 2, 8);
                assert!(runtime.report("success"));
                a.end(&mut runtime, 2, 9, true);
                a.signal(10, Signal::Settled { clean: true });
                assert_eq!(a.execution().status, Status::Succeeded);
            } else {
                assert_eq!(a.execution().status, Status::Failed);
            }
        }
    }
    let mut a = Assignment::new(false);
    let mut runtime = a.attached();
    a.start(&mut runtime, 1, 3);
    a.signal(4, Signal::Question);
    assert_eq!(a.execution().status, Status::Failed);
    assert!(a.execution().unresolved);
}

#[test]
fn handoff_retires_old_arm_before_idle_and_preserves_one_assignment() {
    let mut a = Assignment::new(true);
    let mut original = a.attached();
    a.start(&mut original, 1, 3);
    assert!(original.report("success"));
    a.end(&mut original, 1, 4, true);
    a.signal(5, Signal::Handoff);
    assert_eq!(a.execution().status, Status::Working);
    assert!(a.dir().join("disarmed").exists());
    assert!(
        a.observing(a.next, 6, SESSION, Signal::Settled { clean: true })
            .is_err()
    );
    a.signal(6, Signal::Exited { clean: true });
    assert_eq!(a.execution().status, Status::Working);
    original.event("session_shutdown");
    assert_eq!(
        original.send(json!({"event":"startup", "reason":"resume", "restored":true}))["registered"],
        false
    );
    a.reopen();
    let entry = a.channel.extension();
    let selector = entry.parent().unwrap().join("current");
    let retired_selector = fs::read(&selector).unwrap();
    let replacement = a.store.replace_outcomes(a.id, &a.channel).unwrap();
    assert_eq!(entry, replacement.extension());
    let old = std::mem::replace(&mut a.channel, replacement);
    // Recover the durable selection if the collector died before publishing it.
    fs::write(&selector, retired_selector).unwrap();
    a.reopen();
    assert!(
        a.store
            .record_outcome(
                a.id,
                &old,
                Observation {
                    sequence: a.next,
                    at: 7,
                    session: Some(SESSION),
                    signal: Signal::Settled { clean: true }
                }
            )
            .is_err()
    );
    let mut impostor = Runtime::new(&a.channel.extension());
    assert_eq!(impostor.send(json!({"event":"startup", "session":"wrong-session", "reason":"resume", "restored":true}))["registered"], false);
    assert_eq!(impostor.event("before_agent_start")["registered"], false);
    // The original process has already rebuilt using the same -e path; it can
    // pick up a just-published binding before its first continuation.
    let mut runtime = original;
    assert_eq!(runtime.event("before_agent_start")["registered"], true);
    assert!(
        a.observing(a.next, 12, "wrong-session", Signal::Attached)
            .is_err()
    );
    a.signal(12, Signal::Attached);
    a.start(&mut runtime, 1, 13);
    a.end(&mut runtime, 1, 14, true);
    a.signal(15, Signal::Settled { clean: true });
    assert_eq!(
        a.execution().status,
        Status::Waiting,
        "old success must not carry to a new binding"
    );
    assert_eq!(
        a.store
            .outcome_timing(a.id)
            .unwrap()
            .unwrap()
            .active_seconds,
        4
    );
    assert_eq!(
        a.store.outcome_timing(a.id).unwrap().unwrap().first_work_at,
        Some(3)
    );
}

#[test]
fn recovery_after_a_pre_report_error_differs_from_loss_while_awaiting_exit() {
    for (completion, expected) in [
        (Signal::Exited { clean: true }, Status::Succeeded),
        (Signal::Lost, Status::Failed),
    ] {
        let mut a = Assignment::new(false);
        let mut runtime = a.attached();
        a.start(&mut runtime, 1, 3);
        a.end(&mut runtime, 1, 4, false);
        a.start(&mut runtime, 2, 5);
        assert!(runtime.report("success"));
        a.end(&mut runtime, 2, 6, true);
        a.signal(7, Signal::Settled { clean: true });
        assert_eq!(a.execution().status, Status::Working);
        a.signal(8, completion);
        assert_eq!(a.execution().status, expected);
        assert_eq!(a.execution().unresolved, expected == Status::Failed);
    }
}

#[test]
fn unannounced_reload_never_resets_the_same_binding() {
    let mut a = Assignment::new(true);
    let mut runtime = a.attached();
    a.start(&mut runtime, 1, 3);
    a.end(&mut runtime, 1, 4, true);
    runtime.event("session_shutdown");
    assert_eq!(
        runtime.send(json!({"event":"startup","reason":"reload"}))["registered"],
        false
    );
    a.start(&mut runtime, 2, 5);
    assert_eq!(a.end(&mut runtime, 2, 6, true), Applied::RejectedEvidence);
    assert_eq!(a.execution().status, Status::Failed);
}

#[test]
fn resume_invalidates_pre_question_success_with_or_without_early_observation() {
    for early in [true, false] {
        let mut a = Assignment::new(true);
        let mut runtime = a.attached();
        a.start(&mut runtime, 1, 3);
        assert!(runtime.report("success"));
        if early {
            a.signal(4, Signal::ResultReady(1));
        }
        a.signal(5, Signal::Question);
        a.signal(6, Signal::Resume);
        a.end(&mut runtime, 1, 7, true);
        a.signal(8, Signal::Settled { clean: true });
        assert_eq!(a.execution().status, Status::Waiting);
    }
}

#[test]
fn resume_does_not_read_an_in_progress_report_frame() {
    let mut a = Assignment::new(true);
    let mut runtime = a.attached();
    a.start(&mut runtime, 1, 3);
    assert!(runtime.report("success"));
    let report = a.dir().join("report-1.json");
    let complete = fs::read(&report).unwrap();
    fs::write(&report, &complete[..5]).unwrap();
    a.signal(4, Signal::Question);
    a.signal(5, Signal::Resume);
    assert_eq!(a.execution().status, Status::Working);
    fs::write(report, complete).unwrap();
    a.signal(6, Signal::ResultReady(1));
    a.end(&mut runtime, 1, 7, true);
    a.signal(8, Signal::Settled { clean: true });
    assert_eq!(a.execution().status, Status::Waiting);
}

#[test]
fn malformed_stale_conflicting_and_missing_guest_records_fail_closed() {
    for mutation in [
        "wrong execution",
        "wrong turn",
        "wrong status",
        "unknown field",
        "duplicate field",
        "partial",
        "oversized",
        "symlink",
        "missing",
        "conflict",
        "repeated",
        "validation failure",
        "summary",
    ] {
        let mut a = Assignment::new(true);
        let mut runtime = a.attached();
        a.start(&mut runtime, 1, 3);
        if mutation == "validation failure" {
            runtime.send(
                json!({"event":"tool_execution_end", "toolName":"routine_result", "isError":true}),
            );
        } else if mutation == "summary" {
            assert_eq!(
                runtime
                    .send(json!({"event":"report","status":"success","summary":"x".repeat(257)}))["submitted"],
                false
            );
        } else {
            assert!(runtime.report("success"));
        }
        if mutation == "repeated" {
            assert!(!runtime.report("failure"));
        }
        runtime.event("turn_end");
        let record = a.dir().join("turn-1.json");
        let mut frame: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        match mutation {
            "wrong execution" => frame["execution"] = json!("stale"),
            "wrong turn" => frame["turn"] = json!(2),
            "wrong status" => frame["result"] = json!("malformed"),
            "unknown field" => frame["path"] = json!("not allowed"),
            "conflict" => frame["result"] = json!("failure"),
            _ => (),
        }
        match mutation {
            "missing" => fs::remove_file(&record).unwrap(),
            "partial" => fs::write(&record, frame.to_string()).unwrap(),
            "oversized" => fs::write(&record, "a".repeat(513)).unwrap(),
            "duplicate field" => fs::write(
                &record,
                format!("{{\"turn\":1,{}\n", &frame.to_string()[1..]),
            )
            .unwrap(),
            "symlink" => {
                fs::remove_file(&record).unwrap();
                symlink(&a.db, &record).unwrap();
            }
            _ => fs::write(&record, format!("{frame}\n")).unwrap(),
        }
        assert_eq!(
            a.signal(
                4,
                Signal::End {
                    turn: 1,
                    clean: true
                }
            ),
            Applied::RejectedEvidence,
            "{mutation}"
        );
        assert_eq!(a.execution().status, Status::Failed, "{mutation}");
        assert!(a.execution().unresolved);
    }
}

#[test]
fn failed_commit_leaves_final_observation_retryable() {
    let mut a = Assignment::new(true);
    let mut runtime = a.attached();
    a.start(&mut runtime, 1, 3);
    assert!(runtime.report("success"));
    a.end(&mut runtime, 1, 4, true);
    let conn = rusqlite::Connection::open(&a.db).unwrap();
    conn.execute_batch("CREATE TRIGGER reject_outcome BEFORE INSERT ON outcome_inputs BEGIN SELECT RAISE(ABORT, 'fixture rollback'); END;").unwrap();
    assert!(
        a.observing(a.next, 5, SESSION, Signal::Settled { clean: true })
            .is_err()
    );
    assert_eq!(a.execution().status, Status::Working);
    assert!(!a.dir().join("disarmed").exists());
    assert_eq!(
        a.store
            .outcome_timing(a.id)
            .unwrap()
            .unwrap()
            .active_seconds,
        1
    );
    conn.execute_batch("DROP TRIGGER reject_outcome").unwrap();
    a.reopen();
    a.signal(5, Signal::Settled { clean: true });
    assert_eq!(a.execution().status, Status::Succeeded);
    assert_eq!(
        a.store
            .outcome_timing(a.id)
            .unwrap()
            .unwrap()
            .active_seconds,
        2
    );
}

#[test]
fn two_assignments_in_one_mount_do_not_share_arms_or_records() {
    let mut a = Assignment::new(true);
    let second = RoutineId {
        source: "other-synthetic",
        name: ROUTINE.name,
    };
    let definition = a.execution().definition;
    a.store
        .deploy(
            Snapshot {
                alias: second.source,
                repository: &a._dir.path().join("other.git"),
                revision: "fixture",
                routines: &[definition],
            },
            0,
        )
        .unwrap();
    let Claim::Claimed(id) = a
        .store
        .claim(
            second,
            1,
            Trigger::Scheduled {
                tick: 1,
                stale: false,
            },
            1,
        )
        .unwrap()
    else {
        panic!("second claim expected")
    };
    a.store.authorize_launch(id, "separate-fixture", 1).unwrap();
    let sibling = a.store.arm_outcomes(id, &a.mount).unwrap();
    let sibling_entry = sibling.extension();
    let sibling_root = sibling_entry.parent().unwrap();
    let sibling_dir = sibling_root.join(format!(
        "binding-{}",
        fs::read_to_string(sibling_root.join("current")).unwrap()
    ));
    let mut runtime = a.attached();
    assert!(!sibling_dir.join("consumed").exists());
    assert!(
        a.store
            .record_outcome(
                id,
                &a.channel,
                Observation {
                    sequence: 1,
                    at: 2,
                    session: Some(SESSION),
                    signal: Signal::Attached
                }
            )
            .is_err()
    );
    a.start(&mut runtime, 1, 3);
    assert!(runtime.report("success"));
    a.end(&mut runtime, 1, 4, true);
    let mut sibling_runtime = Runtime::new(&sibling_entry);
    assert_eq!(sibling_runtime.event("startup")["registered"], true);
    for (sequence, signal) in [(1, Signal::Attached), (2, Signal::Start(1))] {
        a.store
            .record_outcome(
                id,
                &sibling,
                Observation {
                    sequence,
                    at: sequence + 1,
                    session: Some(SESSION),
                    signal,
                },
            )
            .unwrap();
    }
    for name in ["report-1.json", "turn-1.json"] {
        fs::copy(a.dir().join(name), sibling_dir.join(name)).unwrap();
    }
    assert_eq!(
        a.store
            .record_outcome(
                id,
                &sibling,
                Observation {
                    sequence: 3,
                    at: 4,
                    session: Some(SESSION),
                    signal: Signal::End {
                        turn: 1,
                        clean: true
                    }
                }
            )
            .unwrap(),
        Applied::RejectedEvidence
    );
    assert_eq!(
        a.store.execution(id).unwrap().unwrap().status,
        Status::Failed
    );
    a.signal(5, Signal::Settled { clean: true });
    assert_eq!(a.execution().status, Status::Succeeded);
}

#[test]
fn stopping_requires_confirmed_exit_and_rejects_further_work() {
    for (signal, expected) in [
        (Signal::Exited { clean: false }, Status::Cancelled),
        (Signal::Lost, Status::Failed),
    ] {
        let mut a = Assignment::new(true);
        let mut runtime = a.attached();
        a.start(&mut runtime, 1, 3);
        a.store
            .record(
                a.id,
                Evidence {
                    sequence: 3,
                    turn: None,
                    at: 4,
                    kind: EventKind::Transition {
                        to: Status::Stopping,
                        unresolved: false,
                    },
                    detail: "synthetic stop",
                },
            )
            .unwrap();
        assert!(
            a.observing(a.next, 5, SESSION, Signal::Settled { clean: true })
                .is_err()
        );
        a.signal(6, signal);
        assert_eq!(a.execution().status, expected);
        assert_eq!(a.execution().unresolved, expected == Status::Failed);
    }
}

#[test]
fn turn_budget_exhaustion_cannot_implicitly_succeed() {
    let mut a = Assignment::new(true);
    let mut runtime = a.attached();
    for turn in 1..=64 {
        a.start(&mut runtime, turn, i64::from(turn) * 2 + 1);
        a.end(&mut runtime, turn, i64::from(turn) * 2 + 2, true);
    }
    assert_eq!(
        runtime.event("turn_start")["active"],
        json!(["unrelated_tool"])
    );
    assert_eq!(a.signal(131, Signal::Start(65)), Applied::RejectedEvidence);
    assert_eq!(a.execution().status, Status::Failed);
    assert!(!a.dir().join("turn-65.json").exists());
}

#[test]
fn rejects_a_prefix_changed_after_provisional_headless_success() {
    let mut a = Assignment::new(false);
    let mut runtime = a.attached();
    a.start(&mut runtime, 1, 3);
    assert!(runtime.report("success"));
    a.end(&mut runtime, 1, 4, true);
    a.signal(5, Signal::Settled { clean: true });
    fs::remove_file(a.dir().join("turn-1.json")).unwrap();
    assert_eq!(
        a.signal(6, Signal::Exited { clean: true }),
        Applied::RejectedEvidence
    );
    assert_eq!(a.execution().status, Status::Failed);
    assert!(!a.execution().unresolved);
}
