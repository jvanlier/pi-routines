use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    fs,
    process::Command,
    rc::Rc,
    sync::mpsc::channel,
};

use rusqlite::Connection;
use tempfile::TempDir;

use super::*;
use crate::store::Evidence;

fn time(at: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(at).unwrap().to_utc()
}

#[derive(Clone)]
struct Clock {
    wall: Rc<Cell<DateTime<Utc>>>,
    samples: Rc<RefCell<VecDeque<DateTime<Utc>>>>,
}

impl Clock {
    fn set(&self, at: &str) {
        self.wall.set(time(at));
    }

    fn read(&self) -> DateTime<Utc> {
        if let Some(at) = self.samples.borrow_mut().pop_front() {
            self.wall.set(at);
        }
        self.wall.get()
    }
}

type TestEngine = Engine<Box<dyn Fn() -> DateTime<Utc>>>;

struct Harness {
    dir: TempDir,
    db: PathBuf,
    clock: Clock,
    launcher: FakeLauncher,
}

impl Harness {
    fn new(at: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state.sqlite");
        Self {
            dir,
            db: db.clone(),
            clock: Clock {
                wall: Rc::new(Cell::new(time(at))),
                samples: Default::default(),
            },
            launcher: FakeLauncher {
                db,
                calls: vec![],
                failure: None,
                deferrals: vec![],
            },
        }
    }

    fn start(&self) -> TestEngine {
        let clock = self.clock.clone();
        Engine::load(
            Store::open(&self.db).unwrap(),
            Box::new(move || clock.read()) as Box<dyn Fn() -> _>,
        )
        .unwrap()
    }

    fn repo(&self, parent: &str) -> PathBuf {
        let repo = self.dir.path().join(parent).join("same-basename");
        fs::create_dir_all(repo.join("routines")).unwrap();
        git(&repo, &["init", "--initial-branch=main", "--template="]);
        repo
    }

    fn pass(&mut self, engine: &mut TestEngine, at: &str, wake: Event) {
        let mut wake = Some(wake);
        engine
            .drive(&mut self.launcher, |_| {
                if let Some(wake) = wake.take() {
                    self.clock.set(at);
                    Ok(wake)
                } else {
                    Ok(Event::Shutdown)
                }
            })
            .unwrap();
    }

    fn history(&self) -> Vec<store::Execution> {
        let store = Store::open(&self.db).unwrap();
        let conn = Connection::open(&self.db).unwrap();
        let mut query = conn
            .prepare("SELECT id FROM executions ORDER BY id")
            .unwrap();
        query
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .map(|id| store.execution(id.unwrap()).unwrap().unwrap())
            .collect()
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Call {
    id: String,
    execution: i64,
    prompt: String,
}

struct FakeLauncher {
    db: PathBuf,
    calls: Vec<Call>,
    failure: Option<LaunchFailure>,
    deferrals: Vec<(String, DateTime<Utc>, DateTime<Utc>)>,
}

impl Launcher for FakeLauncher {
    fn launch(&mut self, launch: Launch<'_>) -> std::result::Result<(), LaunchFailure> {
        // Independent connection proves intent committed and no write
        // transaction is held across the external handoff.
        let store = Store::open(&self.db).unwrap();
        let row = store.execution(launch.execution).unwrap().unwrap();
        assert_eq!(row.status, Status::Starting);
        assert!(row.intent_at.is_some());
        assert_eq!(row.prompt_digest, Some(prompt_digest(launch.prompt)));
        assert_eq!(row.render_context.as_ref(), Some(&launch.prompt.context));
        assert_eq!(row.source, launch.id.source());
        assert_eq!(row.definition.name, launch.id.name());
        self.calls.push(Call {
            id: launch.id.to_string(),
            execution: launch.execution,
            prompt: launch.prompt.prompt.clone(),
        });
        if let Some(failure) = self.failure.take() {
            // Some adapters can record evidence before reporting handoff failure.
            let mut store = store;
            store
                .record(
                    launch.execution,
                    Evidence {
                        sequence: 1,
                        turn: None,
                        at: row.intent_at.unwrap(),
                        kind: EventKind::Observation("synthetic_handoff"),
                        detail: "synthetic observation before returning failure",
                    },
                )
                .unwrap();
            Err(failure)
        } else {
            Ok(())
        }
    }

    fn schedule_deferred(
        &mut self,
        id: &RoutineId,
        checkpoint: DateTime<Utc>,
        resumes_at: DateTime<Utc>,
    ) {
        self.deferrals
            .push((id.to_string(), checkpoint, resumes_at));
    }
}

fn git(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .current_dir(repo)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn commit(repo: &Path, text: &str) {
    fs::write(repo.join("routines/journal.md"), text).unwrap();
    git(repo, &["add", "routines"]);
    git(repo, &["commit", "-m", "Synthetic routine"]);
}

fn routine(cron: &str, zone: &str, lateness: &str, label: &str) -> String {
    format!(
        "+++\nschedule = '{cron}'\ntimezone = '{zone}'\ncwd = '/synthetic'\nmax_lateness = '{lateness}'\n+++\n{label} {{{{ scheduled_at }}}} after {{{{ previous_scheduled_at }}}}"
    )
}

fn weekday(repo: &Path) {
    commit(repo, &routine("0 9 * * MON-FRI", "UTC", "15m", "fixture"));
}

fn assert_history(h: &Harness, expected: &[(Status, Option<&str>)]) {
    let rows = h.history();
    assert_eq!(
        rows.iter()
            .map(|row| (row.status, row.tick))
            .collect::<Vec<_>>(),
        expected
            .iter()
            .map(|(status, tick)| (*status, tick.map(|at| time(at).timestamp())))
            .collect::<Vec<_>>()
    );
}

#[test]
fn login_at_boundary_restart_and_two_weeks_away_only_launch_latest() {
    let mut h = Harness::new("2026-07-10T10:00:00Z");
    let repo = h.repo("a");
    weekday(&repo);
    let mut engine = h.start();
    engine.deploy("a", &repo).unwrap();
    drop(engine);
    fs::remove_dir_all(&repo).unwrap();

    h.clock.set("2026-07-13T09:15:00Z");
    let mut engine = h.start();
    h.pass(&mut engine, "2026-07-13T09:15:00Z", Event::Wake);
    assert_eq!(h.launcher.calls.len(), 1);
    assert_eq!(
        h.launcher.calls[0].prompt,
        "fixture 2026-07-13T09:00:00+00:00 after 2026-07-10T09:00:00+00:00"
    );
    // Record a proven completion before the restart; the tick stays handled.
    let id = h.launcher.calls[0].execution;
    for (sequence, to) in [(1, Status::Working), (2, Status::Succeeded)] {
        engine
            .store
            .record(
                id,
                Evidence {
                    sequence,
                    turn: Some(1),
                    at: h.clock.read().timestamp(),
                    kind: EventKind::Transition {
                        to,
                        unresolved: false,
                    },
                    detail: "synthetic completion",
                },
            )
            .unwrap();
    }
    drop(engine);
    h.clock.set("2026-07-13T09:20:00Z");
    let mut engine = h.start();
    h.pass(&mut engine, "2026-07-13T09:20:00Z", Event::Wake);
    assert_eq!(h.launcher.calls.len(), 1);
    h.pass(&mut engine, "2026-07-27T09:10:00Z", Event::Wake);
    assert_eq!(h.launcher.calls.len(), 2);
    assert_history(
        &h,
        &[
            (Status::Succeeded, Some("2026-07-13T09:00:00Z")),
            (Status::Starting, Some("2026-07-27T09:00:00Z")),
        ],
    );
}

#[test]
fn stale_weekend_and_fraction_past_boundary_are_consumed_once() {
    let mut h = Harness::new("2026-07-16T10:00:00Z");
    let repo = h.repo("a");
    weekday(&repo);
    let mut engine = h.start();
    engine.deploy("a", &repo).unwrap();
    h.pass(&mut engine, "2026-07-18T09:00:00Z", Event::Wake);
    drop(engine);
    h.clock.set("2026-07-17T09:15:00Z"); // Restart backwards into freshness.
    let mut engine = h.start();
    h.pass(&mut engine, "2026-07-20T09:15:00.001Z", Event::Wake);
    assert_eq!(h.launcher.calls.len(), 0);
    assert_history(
        &h,
        &[
            (Status::SkippedStale, Some("2026-07-17T09:00:00Z")),
            (Status::SkippedStale, Some("2026-07-20T09:00:00Z")),
        ],
    );
}

#[test]
fn activation_changes_and_failed_commit_refresh_only_last_good_timers() {
    let mut h = Harness::new("2026-07-13T09:00:00Z");
    let repo = h.repo("a");
    weekday(&repo);
    let mut engine = h.start();
    let id = "a:journal".parse().unwrap();
    engine.deploy("a", &repo).unwrap();
    assert_eq!(engine.timers[&id].due, time("2026-07-14T09:00:00Z"));
    h.launcher.failure = Some(LaunchFailure::NotStarted);
    h.pass(&mut engine, "2026-07-14T09:00:00Z", Event::Wake);
    assert_eq!(h.launcher.calls.len(), 1);

    h.clock.set("2026-07-14T09:01:00Z");
    commit(&repo, &routine("00 9 * * 1-5", "UTC", "15m", "edited"));
    engine.deploy("a", &repo).unwrap();
    let row = &engine.timers[&id].row;
    assert_eq!(row.activated_at, time("2026-07-13T09:00:00Z").timestamp());
    assert_eq!(
        row.checkpoint,
        Some(time("2026-07-14T09:00:00Z").timestamp())
    );

    commit(
        &repo,
        &routine("2 9 * * MON-FRI", "UTC", "15m", "new schedule"),
    );
    let conn = Connection::open(&h.db).unwrap();
    conn.execute_batch("CREATE TABLE fixture_parent (id INTEGER PRIMARY KEY);
        CREATE TABLE fixture_child (id INTEGER REFERENCES fixture_parent(id) DEFERRABLE INITIALLY DEFERRED);
        CREATE TRIGGER reject_update AFTER UPDATE ON sources BEGIN INSERT INTO fixture_child VALUES (1); END;").unwrap();
    let old_revision = engine.timers[&id].row.revision.clone();
    let (reply, result) = channel();
    h.pass(
        &mut engine,
        "2026-07-14T09:01:30Z",
        Event::Deploy {
            alias: "a".into(),
            checkout: repo.clone(),
            reply,
        },
    );
    assert!(result.recv().unwrap().is_err());
    assert_eq!(engine.timers[&id].row.revision, old_revision);
    assert_eq!(engine.store.routines().unwrap()[0].revision, old_revision);
    assert_eq!(engine.timers[&id].due, time("2026-07-15T09:00:00Z"));

    conn.execute_batch("DROP TRIGGER reject_update").unwrap();
    let (reply, result) = channel();
    let mut deploy = Some(Event::Deploy {
        alias: "a".into(),
        checkout: repo.clone(),
        reply,
    });
    h.launcher.failure = Some(LaunchFailure::NotStarted);
    engine
        .drive(&mut h.launcher, |timeout| {
            if let Some(deploy) = deploy.take() {
                assert_eq!(timeout, WALL_GUARD);
                Ok(deploy)
            } else if h.clock.read() < time("2026-07-14T09:02:00Z") {
                assert_eq!(timeout, Duration::from_secs(30));
                assert_eq!(
                    result.try_recv().unwrap().unwrap().changes.changed,
                    ["journal"]
                );
                h.clock.set("2026-07-14T09:02:00Z");
                Err(RecvTimeoutError::Timeout)
            } else {
                Ok(Event::Shutdown)
            }
        })
        .unwrap();
    assert_eq!(h.launcher.calls.len(), 2);
    assert!(h.launcher.calls[1].prompt.starts_with("new schedule"));

    commit(
        &repo,
        &routine("2 9 * * MON-FRI", "Europe/Amsterdam", "8h", "zone edit"),
    );
    engine.deploy("a", &repo).unwrap();
    assert_eq!(engine.timers[&id].due, time("2026-07-15T07:02:00Z"));
    h.pass(&mut engine, "2026-07-14T09:03:00Z", Event::Wake);
    assert_eq!(h.launcher.calls.len(), 2);
    h.pass(&mut engine, "2026-07-15T07:02:00Z", Event::Wake);
    assert_eq!(h.launcher.calls.len(), 3);
    assert!(
        h.launcher.calls[2]
            .prompt
            .starts_with("zone edit 2026-07-15T09:02:00+02:00")
    );
}

#[test]
fn durable_pause_does_not_consume_a_due_tick_on_restart() {
    let mut h = Harness::new("2026-07-14T08:59:30Z");
    let repo = h.repo("a");
    weekday(&repo);
    let mut engine = h.start();
    engine.deploy("a", &repo).unwrap();
    let (reply, result) = channel();
    h.pass(&mut engine, "2026-07-14T08:59:31Z", Event::Pause { reply });
    result.recv().unwrap().unwrap();
    drop(engine);

    let mut engine = h.start();
    h.pass(&mut engine, "2026-07-14T09:00:00Z", Event::Wake);
    assert!(h.launcher.calls.is_empty());
    assert!(engine.store.routines().unwrap()[0].checkpoint.is_none());
    assert_eq!(engine.timeout(), WALL_GUARD);
}

#[test]
fn pre_pause_schema_upgrade_does_not_dispatch_a_due_tick() {
    let mut h = Harness::new("2026-07-14T08:59:30Z");
    let repo = h.repo("a");
    weekday(&repo);
    let mut engine = h.start();
    engine.deploy("a", &repo).unwrap();
    drop(engine);
    Connection::open(&h.db)
        .unwrap()
        .execute_batch("DROP TABLE maintenance; PRAGMA user_version=5;")
        .unwrap();

    h.clock.set("2026-07-14T09:00:00Z");
    let mut engine = h.start();
    h.pass(&mut engine, "2026-07-14T09:00:00Z", Event::Wake);
    assert!(engine.paused);
    assert!(h.launcher.calls.is_empty());
    assert!(engine.store.routines().unwrap()[0].checkpoint.is_none());
}

#[test]
fn reversed_wall_deadline_and_guard_recheck_without_idle_sql_or_git() {
    let mut h = Harness::new("2026-07-13T08:59:30Z");
    let repo = h.repo("a");
    weekday(&repo);
    let mut engine = h.start();
    engine.deploy("a", &repo).unwrap();
    let lock = Connection::open(&h.db).unwrap();
    lock.execute_batch("BEGIN EXCLUSIVE").unwrap();
    fs::remove_dir_all(repo).unwrap();
    let mut step = 0;
    engine
        .drive(&mut h.launcher, |timeout| {
            step += 1;
            match step {
                1 => {
                    assert_eq!(timeout, Duration::from_secs(30));
                    h.clock.set("2026-07-13T08:00:00Z");
                }
                2 => assert_eq!(timeout, WALL_GUARD), // idle guard while DB is locked
                3 => {
                    assert_eq!(timeout, WALL_GUARD);
                    lock.execute_batch("ROLLBACK").unwrap();
                    h.clock.set("2026-07-13T09:14:00Z");
                }
                4 => {
                    assert_eq!(timeout, WALL_GUARD);
                    h.clock.set("2026-07-13T08:00:00Z");
                }
                5 => h.clock.set("2026-07-13T09:00:00Z"),
                6 => return Ok(Event::Shutdown),
                _ => panic!("unexpected wait"),
            }
            Err(RecvTimeoutError::Timeout)
        })
        .unwrap();
    assert_eq!(h.launcher.calls.len(), 1);
    assert_history(&h, &[(Status::Starting, Some("2026-07-13T09:00:00Z"))]);
}

#[test]
fn manual_override_is_independent_and_overlap_does_not_resurrect() {
    let mut h = Harness::new("2026-07-13T08:00:00Z");
    let a = h.repo("left");
    let b = h.repo("right");
    weekday(&a);
    weekday(&b);
    let mut engine = h.start();
    engine.deploy("left", &a).unwrap();
    engine.deploy("right", &b).unwrap();
    let id: RoutineId = "left:journal".parse().unwrap();
    let manual = |id, reply| Event::Manual {
        id,
        at: Some("2026-06-03T11:00".into()),
        reply,
    };
    let (reply, result) = channel();
    h.pass(
        &mut engine,
        "2026-07-13T08:55:00Z",
        manual(id.clone(), reply),
    );
    let ManualOutcome::HandedOff(execution) = result.recv().unwrap().unwrap() else {
        panic!("manual should launch")
    };
    assert_eq!(h.launcher.calls.len(), 1);
    assert!(
        h.launcher.calls[0]
            .prompt
            .starts_with("fixture 2026-06-03T11:00:00+00:00")
    );
    assert!(engine.store.routines().unwrap()[0].checkpoint.is_none());
    assert_eq!(
        h.history()[0].reference_at,
        time("2026-06-03T11:00:00Z").timestamp()
    );
    let (reply, result) = channel();
    h.pass(&mut engine, "2026-07-13T08:59:00Z", manual(id, reply));
    assert_eq!(
        result.recv().unwrap().unwrap(),
        ManualOutcome::Blocked(execution)
    );
    h.pass(&mut engine, "2026-07-13T09:00:00Z", Event::Wake);
    assert_eq!(
        h.launcher
            .calls
            .iter()
            .map(|c| c.id.as_str())
            .collect::<Vec<_>>(),
        ["left:journal", "right:journal"]
    );
    assert_eq!(h.history()[1].blocked_by, Some(execution));
    engine
        .store
        .record(
            execution,
            Evidence {
                sequence: 1,
                turn: None,
                at: h.clock.read().timestamp(),
                kind: EventKind::Transition {
                    to: Status::Failed,
                    unresolved: false,
                },
                detail: "synthetic failure",
            },
        )
        .unwrap();
    h.pass(&mut engine, "2026-07-13T09:01:00Z", Event::Wake);
    assert_eq!(h.launcher.calls.len(), 2);
    assert_history(
        &h,
        &[
            (Status::Failed, None),
            (Status::SkippedOverlap, Some("2026-07-13T09:00:00Z")),
            (Status::Starting, Some("2026-07-13T09:00:00Z")),
        ],
    );
}

#[test]
fn same_named_routines_launch_together_and_restart_preserves_active_claims() {
    let mut h = Harness::new("2026-07-13T08:59:00Z");
    let a = h.repo("left");
    let b = h.repo("right");
    weekday(&a);
    weekday(&b);
    let mut engine = h.start();
    engine.deploy("a", &a).unwrap();
    engine.deploy("b", &b).unwrap();
    h.pass(&mut engine, "2026-07-13T09:15:00Z", Event::Wake);
    assert_eq!(
        h.launcher
            .calls
            .iter()
            .map(|c| c.id.as_str())
            .collect::<Vec<_>>(),
        ["a:journal", "b:journal"]
    );
    drop(engine);
    h.clock.set("2026-07-13T09:20:00Z");
    let mut engine = h.start();
    h.pass(&mut engine, "2026-07-13T09:20:00Z", Event::Wake);
    assert_eq!(h.launcher.calls.len(), 2);
    h.pass(&mut engine, "2026-07-14T09:00:00Z", Event::Wake);
    assert_eq!(h.launcher.calls.len(), 2);
    assert_history(
        &h,
        &[
            (Status::Starting, Some("2026-07-13T09:00:00Z")),
            (Status::Starting, Some("2026-07-13T09:00:00Z")),
            (Status::SkippedOverlap, Some("2026-07-14T09:00:00Z")),
            (Status::SkippedOverlap, Some("2026-07-14T09:00:00Z")),
        ],
    );
}

#[test]
fn deploy_replaces_only_its_source_and_new_files_start_at_next_tick() {
    let mut h = Harness::new("2026-07-13T08:59:00Z");
    let a = h.repo("left");
    let b = h.repo("right");
    weekday(&a);
    weekday(&b);
    let mut engine = h.start();
    engine.deploy("a", &a).unwrap();
    engine.deploy("b", &b).unwrap();
    let untouched = "b:journal".parse().unwrap();
    let generation = engine.timers[&untouched].row.generation;
    let deadline = engine.timers[&untouched].due;

    fs::write(
        a.join("routines/impossible.md"),
        routine("0 9 31 2 *", "UTC", "15m", "never fires"),
    )
    .unwrap();
    git(&a, &["add", "routines/impossible.md"]);
    git(&a, &["commit", "-m", "Add an impossible schedule"]);
    assert!(
        format!("{:#}", engine.deploy("a", &a).unwrap_err()).contains("a:impossible: next tick")
    );
    assert_eq!(engine.store.routines().unwrap().len(), 2);
    assert_eq!(engine.timers[&untouched].due, deadline);

    git(&a, &["rm", "routines/impossible.md"]);
    git(&a, &["mv", "routines/journal.md", "routines/new.md"]);
    git(&a, &["commit", "-m", "Rename fixture routine"]);
    h.clock.set("2026-07-13T09:00:00Z");
    let changes = engine.deploy("a", &a).unwrap().changes;
    assert_eq!(changes.removed, ["journal"]);
    assert_eq!(changes.added, ["new"]);
    assert_eq!(engine.timers[&untouched].row.generation, generation);
    assert_eq!(engine.timers[&untouched].due, deadline);
    h.pass(&mut engine, "2026-07-13T09:00:00Z", Event::Wake);
    assert_eq!(h.launcher.calls.len(), 1);
    assert_eq!(h.launcher.calls[0].id, "b:journal");
    h.pass(&mut engine, "2026-07-14T09:00:00Z", Event::Wake);
    assert_eq!(h.launcher.calls.len(), 2);
    assert_eq!(h.launcher.calls[1].id, "a:new");
}

#[test]
fn recheck_uses_new_latest_or_stale_tick_and_never_launches_without_intent() {
    let mut h = Harness::new("2026-07-13T08:59:00Z");
    let repo = h.repo("a");
    commit(&repo, &routine("* 9 * * *", "UTC", "10s", "fixture"));
    let mut engine = h.start();
    engine.deploy("a", &repo).unwrap();
    h.clock.samples.borrow_mut().extend([
        time("2026-07-13T09:00:00Z"),
        time("2026-07-13T09:01:00Z"),
        time("2026-07-13T09:01:11Z"),
    ]);
    engine.dispatch_due(&mut h.launcher).unwrap();
    assert_eq!(h.launcher.calls.len(), 0);
    assert_history(&h, &[(Status::SkippedStale, Some("2026-07-13T09:01:00Z"))]);

    let conn = Connection::open(&h.db).unwrap();
    conn.execute_batch("CREATE TRIGGER reject_intent BEFORE UPDATE OF intent_at ON executions BEGIN SELECT RAISE(ABORT, 'fixture'); END;").unwrap();
    h.clock.set("2026-07-13T09:02:00Z");
    assert!(engine.dispatch_due(&mut h.launcher).is_err());
    assert_eq!(h.launcher.calls.len(), 0);
    assert_history(&h, &[(Status::SkippedStale, Some("2026-07-13T09:01:00Z"))]);
}

#[test]
fn lost_launch_reply_and_failed_failure_record_keep_only_that_routine_excluded() {
    let mut h = Harness::new("2026-07-13T08:00:00Z");
    let repo = h.repo("a");
    weekday(&repo);
    fs::copy(
        repo.join("routines/journal.md"),
        repo.join("routines/other.md"),
    )
    .unwrap();
    git(&repo, &["add", "routines/other.md"]);
    git(
        &repo,
        &[
            "commit",
            "-m",
            "Add independent fixture in the same directory",
        ],
    );
    let mut engine = h.start();
    engine.deploy("a", &repo).unwrap();
    let conn = Connection::open(&h.db).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_event BEFORE INSERT ON events
        WHEN NEW.kind = 'failed_unresolved' BEGIN SELECT RAISE(ABORT, 'fixture'); END;",
    )
    .unwrap();

    // The fake receives the prompt (after checking committed intent), but the
    // response is lost and the scheduler cannot persist its uncertainty either.
    h.launcher.failure = Some(LaunchFailure::Uncertain);
    h.clock.set("2026-07-13T09:00:00Z");
    let error = engine.dispatch_due(&mut h.launcher).unwrap_err();
    assert!(format!("{error:#}").contains("fixture"));
    let execution = h.launcher.calls[0].execution;
    assert_eq!(h.history()[0].status, Status::Starting);
    assert!(h.history()[0].terminal_ref.is_none());
    let evidence = engine.store.events(execution).unwrap();
    assert_eq!(evidence.len(), 1);
    assert_eq!(
        (evidence[0].sequence, evidence[0].kind.as_str()),
        (1, "observation")
    );
    drop(engine);
    conn.execute_batch("DROP TRIGGER reject_event").unwrap();

    let mut engine = h.start();
    let id = "a:journal".parse().unwrap();
    assert_eq!(
        engine.manual(&mut h.launcher, &id, None).unwrap(),
        ManualOutcome::Blocked(execution)
    );
    engine.dispatch_due(&mut h.launcher).unwrap();
    assert_eq!(
        h.launcher
            .calls
            .iter()
            .map(|call| call.id.as_str())
            .collect::<Vec<_>>(),
        ["a:journal", "a:other"]
    );
    assert_eq!(h.history()[0].status, Status::Starting);
}

#[test]
fn scheduled_and_manual_render_failures_keep_sanitized_evidence() {
    let mut h = Harness::new("2026-07-13T08:59:00Z");
    let repo = h.repo("a");
    let header = routine("0 9 * * *", "UTC", "15m", "fixture");
    let (header, _) = header.rsplit_once("+++\n").unwrap();
    commit(
        &repo,
        &format!("{header}+++\nsynthetic-private-prompt\n{{{{ missing_name }}}}"),
    );
    let mut engine = h.start();
    engine.deploy("a", &repo).unwrap();
    h.pass(&mut engine, "2026-07-13T09:00:00Z", Event::Wake);
    let outcome = engine
        .manual(&mut h.launcher, &"a:journal".parse().unwrap(), None)
        .unwrap();
    let ManualOutcome::Failed(manual) = outcome else {
        panic!("expected a render failure")
    };
    assert!(h.launcher.calls.is_empty());
    let rows = h.history();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].id, manual);
    assert!(rows[0].tick.is_some());
    assert!(rows[1].tick.is_none());
    for row in rows {
        assert_eq!(row.status, Status::Failed);
        assert_eq!(row.intent_at, None);
        let events = engine.store.events(row.id).unwrap();
        assert_eq!(
            events[0].detail,
            "journal.md:8: undefined variable `missing_name`"
        );
    }
    // Runtime error details can carry a literal: never archive the engine's full error.
    commit(
        &repo,
        &format!("{header}+++\n{{{{ 'synthetic-private-value' | int }}}}"),
    );
    engine.deploy("a", &repo).unwrap();
    let outcome = engine
        .manual(&mut h.launcher, &"a:journal".parse().unwrap(), None)
        .unwrap();
    let ManualOutcome::Failed(manual) = outcome else {
        panic!("expected a value error")
    };
    let events = engine.store.events(manual).unwrap();
    assert!(
        events[0]
            .detail
            .starts_with("journal.md:7: prompt rendering failed")
    );
    assert!(!events[0].detail.contains("synthetic-private-value"));
    assert!(h.launcher.calls.is_empty());
}

#[test]
fn exact_manual_context_survives_reopen_including_subseconds() {
    let mut h = Harness::new("2026-07-13T08:59:00Z");
    let repo = h.repo("a");
    commit(
        &repo,
        &routine("0 9 * * *", "Europe/Amsterdam", "15m", "fixture"),
    );
    let mut engine = h.start();
    engine.deploy("a", &repo).unwrap();
    let reference = "2026-07-13T09:00:00.123456789+02:00";
    let outcome = engine
        .manual(
            &mut h.launcher,
            &"a:journal".parse().unwrap(),
            Some(reference),
        )
        .unwrap();
    let ManualOutcome::HandedOff(execution) = outcome else {
        panic!("expected launch")
    };
    drop(engine);
    let store = Store::open(&h.db).unwrap();
    let row = store.execution(execution).unwrap().unwrap();
    assert_eq!(row.reference_at, time(reference).timestamp());
    let context = row.render_context.unwrap();
    assert_eq!(context.scheduled_at, reference);
    assert_eq!(context.previous_scheduled_at, "2026-07-13T09:00:00+02:00");
    assert_eq!(context.scheduled_date, "2026-07-13");
    assert_eq!(context.scheduled_week, "2026-W29");
    assert_eq!(context.timezone, "Europe/Amsterdam");
    assert_eq!(h.launcher.calls.len(), 1);
}

#[test]
fn forward_jump_checkpoint_warns_after_reversal_and_never_rewinds() {
    let mut h = Harness::new("2026-07-13T08:59:00Z");
    let repo = h.repo("a");
    weekday(&repo);
    let mut engine = h.start();
    engine.deploy("a", &repo).unwrap();
    let jumped = "2026-07-16T09:00:00Z";
    let resumes_at = "2026-07-17T09:00:00Z";
    h.launcher.failure = Some(LaunchFailure::NotStarted);
    h.pass(&mut engine, jumped, Event::Wake);
    assert_eq!(h.launcher.calls.len(), 1);
    assert!(h.launcher.deferrals.is_empty());

    let corrected = "2026-07-13T09:00:00Z";
    h.pass(&mut engine, corrected, Event::Wake);
    h.pass(&mut engine, "2026-07-14T09:00:00Z", Event::Wake);
    let deferral = ("a:journal".into(), time(jumped), time(resumes_at));
    assert_eq!(
        h.launcher.deferrals.as_slice(),
        std::slice::from_ref(&deferral)
    );
    assert_eq!(h.launcher.calls.len(), 1);
    drop(engine);
    let mut engine = h.start();
    h.pass(&mut engine, "2026-07-15T09:00:00Z", Event::Wake);
    assert_eq!(h.launcher.deferrals, [deferral.clone(), deferral]);
    assert_eq!(
        engine.store.routines().unwrap()[0].checkpoint,
        Some(time(jumped).timestamp())
    );
    h.pass(&mut engine, jumped, Event::Wake);
    assert_eq!(h.launcher.calls.len(), 1);
    h.pass(&mut engine, resumes_at, Event::Wake);
    assert_eq!(h.launcher.calls.len(), 2);
    assert_history(
        &h,
        &[
            (Status::Failed, Some(jumped)),
            (Status::Starting, Some(resumes_at)),
        ],
    );
}

#[test]
fn recovery_excludes_ambiguity_and_resolution_audits_without_launching() {
    struct RecoveryProbe(Liveness);
    impl Launcher for RecoveryProbe {
        fn launch(&mut self, _: Launch<'_>) -> std::result::Result<(), LaunchFailure> {
            panic!("recovery must not replay an assignment")
        }
        fn liveness(&mut self, _: &Store, _: &store::Execution) -> Liveness {
            self.0
        }
    }

    let h = Harness::new("2026-07-13T08:59:00Z");
    let repo = h.repo("recovery");
    weekday(&repo);
    let id = RoutineId::new("home", "journal").unwrap();
    let mut engine = h.start();
    engine.deploy("home", &repo).unwrap();
    let mut initial_launcher = FakeLauncher {
        db: h.db.clone(),
        calls: vec![],
        failure: None,
        deferrals: vec![],
    };
    let ManualOutcome::HandedOff(execution) =
        engine.manual(&mut initial_launcher, &id, None).unwrap()
    else {
        panic!("expected a launch intent")
    };
    drop(engine);
    let mut restarted = h.start();
    let mut launcher = RecoveryProbe(Liveness::Live);
    restarted.reconcile(&mut launcher).unwrap();
    let failed = restarted.store.execution(execution).unwrap().unwrap();
    assert_eq!(failed.status, Status::Failed);
    assert!(failed.unresolved);
    assert_eq!(
        restarted.manual(&mut launcher, &id, None).unwrap(),
        ManualOutcome::Blocked(execution)
    );
    assert!(
        restarted
            .resolve(&mut launcher, execution, "owner", Some("checked guest"))
            .is_err()
    );
    launcher.0 = Liveness::Unknown;
    assert!(
        restarted
            .resolve(&mut launcher, execution, "owner", None)
            .is_err()
    );
    let stale_version = restarted.store.evidence_version(execution).unwrap();
    restarted
        .resolve(
            &mut launcher,
            execution,
            "owner",
            Some("checked original guest separately"),
        )
        .unwrap();
    let mut concurrent = Store::open(&h.db).unwrap();
    assert!(
        concurrent
            .resolve_checked(
                execution,
                stale_version,
                h.clock.read().timestamp(),
                "other",
                "stale confirmation"
            )
            .is_err()
    );
    let row = restarted.store.execution(execution).unwrap().unwrap();
    assert_eq!(row.status, Status::Failed);
    assert_eq!(row.finalized_at, failed.finalized_at);
    assert!(!row.unresolved);
    let events = restarted.store.events(execution).unwrap();
    let audit = events.last().unwrap();
    assert_eq!(audit.kind, "resolved");
    assert_eq!(audit.value.as_deref(), Some("owner"));
    assert_eq!(audit.at, h.clock.read().timestamp());
    assert_eq!(
        audit.detail,
        "owner confirmed independent verification: checked original guest separately"
    );
    assert_eq!(initial_launcher.calls.len(), 1);
}

#[test]
fn launch_failures_and_pre_intent_loss_do_not_replay() {
    let mut h = Harness::new("2026-07-13T08:00:00Z");
    let repo = h.repo("a");
    weekday(&repo);
    let mut engine = h.start();
    engine.deploy("a", &repo).unwrap();
    h.launcher.failure = Some(LaunchFailure::NotStarted);
    h.pass(&mut engine, "2026-07-13T09:00:00Z", Event::Wake);
    assert_eq!(h.launcher.calls.len(), 1);
    assert!(!h.history()[0].unresolved);
    let evidence = engine.store.events(h.launcher.calls[0].execution).unwrap();
    assert_eq!(
        evidence
            .iter()
            .map(|event| (event.sequence, event.kind.as_str()))
            .collect::<Vec<_>>(),
        [(1, "observation"), (2, "failed")]
    );
    drop(engine);
    let mut engine = h.start();
    h.pass(&mut engine, "2026-07-13T09:01:00Z", Event::Wake);
    assert_eq!(h.launcher.calls.len(), 1);

    let tick = time("2026-07-14T09:00:00Z").timestamp();
    let row = engine.store.routines().unwrap().pop().unwrap();
    engine
        .store
        .claim(
            store::RoutineId {
                source: "a",
                name: "journal",
            },
            row.generation,
            Trigger::Scheduled { tick, stale: false },
            tick,
        )
        .unwrap();
    drop(engine);
    h.clock.set("2026-07-14T09:01:00Z");
    let mut engine = h.start();
    assert!(!h.history()[1].unresolved);
    h.pass(&mut engine, "2026-07-14T09:01:00Z", Event::Wake);
    assert_eq!(h.launcher.calls.len(), 1);

    h.launcher.failure = Some(LaunchFailure::Uncertain);
    h.pass(&mut engine, "2026-07-15T09:00:00Z", Event::Wake);
    assert_eq!(h.launcher.calls.len(), 2);
    assert!(h.history()[2].unresolved);
    drop(engine);
    let mut engine = h.start();
    h.pass(&mut engine, "2026-07-16T09:00:00Z", Event::Wake);
    assert_eq!(h.launcher.calls.len(), 2);
    assert_history(
        &h,
        &[
            (Status::Failed, Some("2026-07-13T09:00:00Z")),
            (Status::Failed, Some("2026-07-14T09:00:00Z")),
            (Status::Failed, Some("2026-07-15T09:00:00Z")),
            (Status::SkippedOverlap, Some("2026-07-16T09:00:00Z")),
        ],
    );
}
