use std::path::PathBuf;
use std::sync::Barrier;
use std::thread;

use super::*;

const ALPHA: RoutineId<'_> = RoutineId {
    source: "alpha",
    name: "sample",
};
const BETA: RoutineId<'_> = RoutineId {
    source: "beta",
    name: "sample",
};
const MANUAL: Trigger = Trigger::Manual { reference_at: 20 };
const TICK: Trigger = Trigger::Scheduled {
    tick: 20,
    stale: false,
};

struct Fixture {
    root: tempfile::TempDir,
    db: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("test.db");
        Self { root, db }
    }

    fn repo(&self, alias: &str) -> PathBuf {
        // Both identities have the same basename. Neither path exists.
        self.root.path().join(alias).join("same.git")
    }

    fn open(&self) -> Store {
        Store::open(&self.db).unwrap()
    }

    fn deploy(
        &self,
        store: &mut Store,
        alias: &str,
        rev: &str,
        routines: &[Definition],
        at: i64,
    ) -> Result<DeploymentChanges> {
        store.deploy(
            Snapshot {
                alias,
                repository: &self.repo(alias),
                revision: rev,
                routines,
            },
            at,
        )
    }

    fn seed(&self) -> Store {
        let mut store = self.open();
        self.deploy(&mut store, "alpha", "r1", &[definition("original")], 10)
            .unwrap();
        self.deploy(&mut store, "beta", "r2", &[definition("independent")], 10)
            .unwrap();
        store
    }
}

fn definition(body: &str) -> Definition {
    Definition {
        name: "sample".into(),
        body: body.into(),
        schedule: "0 9 * * *".into(),
        timezone: "UTC".into(),
    }
}

fn claimed(claim: Claim) -> i64 {
    let Claim::Claimed(id) = claim else {
        panic!("expected a claim, got {claim:?}")
    };
    id
}

fn transition(sequence: i64, to: Status, unresolved: bool) -> Evidence<'static> {
    Evidence {
        sequence,
        turn: Some(1),
        at: 24 + sequence,
        kind: EventKind::Transition { to, unresolved },
        detail: "synthetic transition",
    }
}

#[test]
fn retention_boundaries_keep_recovery_evidence_and_schedule_state() {
    let f = Fixture::new();
    let mut store = f.seed();
    const NOW: i64 = 10_000_000;
    const LOG: i64 = NOW - 30 * 86_400;
    const HISTORY: i64 = NOW - 90 * 86_400;
    store
        .0
        .execute_batch("INSERT INTO checkpoints VALUES ('alpha', 'sample', 20);")
        .unwrap();
    let before = store.routines().unwrap();
    for (name, status, unresolved, finalized, scope) in [
        ("expired", 4, false, Some(HISTORY - 1), None),
        ("boundary", 4, false, Some(HISTORY), None),
        ("waiting", 2, false, None, None),
        ("unresolved", 5, true, Some(HISTORY - 1), None),
        (
            "needs-disarm",
            4,
            false,
            Some(HISTORY - 1),
            Some("synthetic scope"),
        ),
        ("recent-resolution", 5, false, Some(HISTORY - 1), None),
        ("blocker", 4, false, Some(HISTORY - 1), None),
        ("recent-skip", 7, false, Some(HISTORY), None),
    ] {
        store.0.execute(
            "INSERT INTO executions (source, name, revision, definition, schedule, timezone, reference_at,
                claimed_at, status, unresolved, intent_at, prompt_digest, finalized_at, dispatch_scope)
             VALUES ('alpha', ?1, 'r1', 'synthetic', '* * * * *', 'UTC', 20, 20, ?2, ?3, 20, 'digest', ?4, ?5)",
            params![name, status, unresolved, finalized, scope],
        ).unwrap();
    }
    store
        .0
        .execute(
            "INSERT INTO events VALUES
         (1, 1, NULL, ?1, 'observation', NULL, 'expires with history'),
         (2, 1, NULL, ?2, 'observation', NULL, 'expires as log'),
         (2, 2, NULL, ?3, 'observation', NULL, 'keep at boundary'),
         (2, 3, NULL, ?2, 'working', NULL, 'keep duration evidence'),
         (3, 1, NULL, ?1, 'waiting', NULL, 'keep current wait episode'),
         (4, 1, NULL, ?1, 'observation', NULL, 'keep unresolved evidence'),
         (5, 1, NULL, ?1, 'observation', NULL, 'keep disarm evidence'),
         (6, 1, NULL, ?3, 'resolved', 'uid:1', 'keep recent resolution audit')",
            params![HISTORY - 1, LOG - 1, LOG],
        )
        .unwrap();
    store
        .0
        .execute("UPDATE executions SET blocked_by = 7 WHERE id = 8", [])
        .unwrap();
    assert!(store.begin_notice(3, Notice::Wait(1), HISTORY).unwrap());

    let preview = store.cleanup(NOW, false).unwrap();
    assert_eq!((preview.executions, preview.events), (1, 1));
    assert!(store.execution(1).unwrap().is_some());
    assert_eq!(store.events(2).unwrap().len(), 3);
    let cleanup = store.cleanup(NOW, true).unwrap();
    assert_eq!((cleanup.executions, cleanup.events), (1, 1));
    assert!(store.execution(1).unwrap().is_none());
    assert!(store.events(1).unwrap().is_empty());
    assert_eq!(
        store
            .events(2)
            .unwrap()
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        [2, 3]
    );
    for id in 3..=6 {
        assert_eq!(store.events(id).unwrap().len(), 1);
    }
    assert!(
        store
            .pending_notices(NOW - 86_400)
            .unwrap()
            .iter()
            .any(|notice| notice.execution == 3 && matches!(notice.notice, Notice::Reminder(1)))
    );
    assert!(store.execution(7).unwrap().is_some());
    assert_eq!(store.execution(8).unwrap().unwrap().blocked_by, Some(7));
    assert_eq!(store.routines().unwrap(), before);
}

#[test]
fn restore_migrates_an_older_copy_without_modifying_the_input() {
    use super::maintenance::Mode;

    let f = Fixture::new();
    f.seed();
    let conn = Connection::open(&f.db).unwrap();
    conn.execute_batch("DROP TABLE maintenance; PRAGMA user_version = 5;")
        .unwrap();
    drop(conn);
    let original = std::fs::read(&f.db).unwrap();
    let output = f.root.path().join("restored.db");
    Store::restore_into(&f.db, &output).unwrap();
    assert_eq!(std::fs::read(&f.db).unwrap(), original);
    let (staged, _) = Store::open_for_maintenance(&output, false).unwrap();
    assert!(staged.mode().unwrap() == Mode::Quarantined);
    assert_eq!(staged.routines().unwrap().len(), 2);
}

#[test]
fn deploy_is_qualified_atomic_and_idempotent_after_restart() {
    let f = Fixture::new();
    let mut store = f.seed();
    let original = store.routines().unwrap();
    for (alias, repo, expected) in [
        ("alpha", "beta", Error::AliasConflict),
        ("other", "beta", Error::RepositoryConflict),
    ] {
        let err = store
            .deploy(
                Snapshot {
                    alias,
                    repository: &f.repo(repo),
                    revision: "other",
                    routines: &[],
                },
                20,
            )
            .unwrap_err();
        assert_eq!(
            std::mem::discriminant(&err),
            std::mem::discriminant(&expected)
        );
    }
    assert!(matches!(
        f.deploy(
            &mut store,
            "alpha",
            "invalid",
            &[definition("one"), definition("two")],
            20
        ),
        Err(Error::Invalid(_))
    ));
    assert_eq!(
        f.deploy(&mut store, "alpha", "r1", &[definition("original")], 40)
            .unwrap(),
        DeploymentChanges::default()
    );
    assert_eq!(store.routines().unwrap(), original);
    let manual = claimed(store.claim(ALPHA, 1, MANUAL, 20).unwrap());
    // Deployment edits one row before encountering a blocked removal. Neither edit survives.
    let mut extra = definition("extra");
    extra.name = "new".into();
    assert!(
        matches!(f.deploy(&mut store, "alpha", "r3", &[extra], 25), Err(Error::RemovalBlocked { execution, .. }) if execution == manual)
    );
    assert_eq!(store.routines().unwrap(), original);
    let changes = f
        .deploy(&mut store, "alpha", "r3", &[definition("edited")], 25)
        .unwrap();
    assert_eq!(changes.changed, ["sample"]);
    drop(store);

    // No checkout has ever existed. Recover both the current snapshots and the pinned run.
    let mut store = f.open();
    let deployed = store.routines().unwrap();
    assert_eq!(deployed[0].revision, "r3");
    assert_eq!(deployed[0].definition.body, "edited");
    assert_eq!(deployed[0].activated_at, 10);
    assert_eq!(deployed[1], original[1]);
    assert!(matches!(
        store.claim(ALPHA, 1, TICK, 25),
        Err(Error::SnapshotChanged)
    ));
    let pinned = store.execution(manual).unwrap().unwrap();
    assert_eq!(pinned.revision, "r1");
    assert_eq!(pinned.definition, original[0].definition);
    assert_eq!(store.unsettled().unwrap(), [pinned]);
}

#[test]
fn checkpoint_survives_manual_runs_schedule_edits_and_removed_history() {
    let f = Fixture::new();
    let mut store = f.seed();
    assert_eq!(
        store
            .claim(
                ALPHA,
                1,
                Trigger::Scheduled {
                    tick: 10,
                    stale: false
                },
                20
            )
            .unwrap(),
        Claim::BeforeActivation
    );
    let manual = claimed(store.claim(ALPHA, 1, MANUAL, 20).unwrap());
    assert_eq!(store.routines().unwrap()[0].checkpoint, None);
    let Claim::SkippedOverlap {
        execution,
        blocked_by,
    } = store.claim(ALPHA, 1, TICK, 20).unwrap()
    else {
        panic!("expected overlap")
    };
    assert_eq!(blocked_by, manual);
    assert_eq!(
        store.execution(execution).unwrap().unwrap().blocked_by,
        Some(manual)
    );
    assert!(!store.authorize_launch(execution, "digest", 20).unwrap());
    let beta = claimed(store.claim(BETA, 1, TICK, 20).unwrap());
    assert_ne!(beta, manual);
    store
        .record(manual, transition(1, Status::Failed, false))
        .unwrap();
    assert_eq!(
        store.claim(ALPHA, 1, TICK, 30).unwrap(),
        Claim::AlreadyHandled
    );
    let second = claimed(store.claim(ALPHA, 1, MANUAL, 30).unwrap());
    assert_ne!(second, manual);
    assert_eq!(store.routines().unwrap()[0].checkpoint, Some(20));
    store
        .record(second, transition(1, Status::Failed, false))
        .unwrap();
    let Claim::SkippedStale(stale) = store
        .claim(
            ALPHA,
            1,
            Trigger::Scheduled {
                tick: 30,
                stale: true,
            },
            40,
        )
        .unwrap()
    else {
        panic!("expected stale skip")
    };
    assert_eq!(
        store.execution(stale).unwrap().unwrap().status,
        Status::SkippedStale
    );

    let mut changed = definition("original");
    changed.timezone = "Etc/GMT+1".into();
    f.deploy(&mut store, "alpha", "r4", &[changed], 50).unwrap();
    assert_eq!(store.routines().unwrap()[0].activated_at, 50);
    assert_eq!(
        store
            .claim(
                ALPHA,
                2,
                Trigger::Scheduled {
                    tick: 49,
                    stale: false
                },
                52
            )
            .unwrap(),
        Claim::BeforeActivation
    );
    assert_eq!(
        f.deploy(&mut store, "alpha", "empty", &[], 60)
            .unwrap()
            .removed,
        ["sample"]
    );
    assert!(matches!(
        store.claim(ALPHA, 3, MANUAL, 60),
        Err(Error::NotDeployed)
    ));
    store
        .0
        .execute("DELETE FROM executions WHERE source = 'alpha'", [])
        .unwrap();
    // Re-add after a backwards clock step; the high-water mark cannot go backwards.
    f.deploy(&mut store, "alpha", "r1", &[definition("original")], 15)
        .unwrap();
    drop(store);
    let mut store = f.open();
    assert_eq!(store.routines().unwrap()[0].checkpoint, Some(30));
    assert_eq!(
        store.claim(ALPHA, 4, TICK, 25).unwrap(),
        Claim::AlreadyHandled
    );
    assert_eq!(
        store.claim(BETA, 1, TICK, 25).unwrap(),
        Claim::AlreadyHandled
    );
}

#[test]
fn manual_and_scheduled_writers_race_without_duplicate_claim_or_intent() {
    for _ in 0..8 {
        let f = Fixture::new();
        let mut store = f.seed();
        let barrier = Barrier::new(5);
        let [a, b, c, d, beta] = thread::scope(|scope| {
            [
                (ALPHA, MANUAL),
                (ALPHA, MANUAL),
                (ALPHA, TICK),
                (ALPHA, TICK),
                (BETA, TICK),
            ]
            .map(|(id, trigger)| {
                let mut contender = f.open();
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    contender.claim(id, 1, trigger, 20).unwrap()
                })
            })
            .map(|handle| handle.join().unwrap())
        });
        let beta = claimed(beta);
        assert_eq!(store.execution(beta).unwrap().unwrap().tick, Some(20));
        let results = [a, b, c, d];
        let [id] = results
            .iter()
            .filter_map(|claim| match claim {
                Claim::Claimed(id) => Some(*id),
                _ => None,
            })
            .collect::<Vec<_>>()[..]
        else {
            panic!("expected exactly one claim: {results:?}")
        };
        assert!(results.contains(&Claim::AlreadyHandled));
        for claim in results {
            match claim {
                Claim::Blocked(blocked_by) | Claim::SkippedOverlap { blocked_by, .. } => {
                    assert_eq!(blocked_by, id)
                }
                Claim::Claimed(_) | Claim::AlreadyHandled => (),
                _ => panic!("unexpected claim: {claim:?}"),
            }
        }
        assert_eq!(store.routines().unwrap()[0].checkpoint, Some(20));
        let barrier = Barrier::new(2);
        let authorizations = thread::scope(|scope| {
            let mut other = f.open();
            let task = scope.spawn(|| {
                barrier.wait();
                store.authorize_launch(id, "fixture-digest", 21).unwrap()
            });
            barrier.wait();
            usize::from(other.authorize_launch(id, "fixture-digest", 21).unwrap())
                + usize::from(task.join().unwrap())
        });
        assert_eq!(authorizations, 1);
        drop(store);
        let mut store = f.open();
        assert_eq!(store.execution(id).unwrap().unwrap().intent_at, Some(21));
        assert!(!store.authorize_launch(id, "fixture-digest", 22).unwrap());
        assert_eq!(
            store.claim(ALPHA, 1, TICK, 22).unwrap(),
            Claim::AlreadyHandled
        );
    }
}

#[test]
fn removal_and_claim_serialize() {
    let f = Fixture::new();
    let mut store = f.seed();
    let mut other = f.open();
    let barrier = Barrier::new(2);
    let (claim, deploy) = thread::scope(|scope| {
        let worker = scope.spawn(|| {
            barrier.wait();
            other.claim(ALPHA, 1, MANUAL, 25)
        });
        barrier.wait();
        let deploy = f.deploy(&mut store, "alpha", "empty", &[], 25);
        (worker.join().unwrap(), deploy)
    });
    match (claim, deploy) {
        (Ok(Claim::Claimed(id)), Err(Error::RemovalBlocked { execution, .. })) => {
            assert_eq!(execution, id)
        }
        (Err(Error::NotDeployed), Ok(changes)) => assert_eq!(changes.removed, ["sample"]),
        outcome => panic!("removal and claim did not serialize: {outcome:?}"),
    }
}

fn assert_busy<T: std::fmt::Debug>(result: Result<T>) {
    assert!(
        matches!(result, Err(Error::Sql(rusqlite::Error::SqliteFailure(code, _))) if code.code == rusqlite::ErrorCode::DatabaseBusy),
        "expected busy commit: {result:?}"
    );
}

#[test]
fn commit_failure_rolls_back_deploy_claim_intent_and_evidence() {
    let f = Fixture::new();
    let mut writer = f.seed();
    let mut reader = Connection::open(&f.db).unwrap();
    writer.0.busy_timeout(Duration::ZERO).unwrap();
    let before = writer.routines().unwrap();
    let read = reader.transaction().unwrap();
    // Rollback-journal SQLite lets the writer update pages, but not commit
    // while a read transaction holds a shared lock.
    read.query_row("SELECT count(*) FROM sources", [], |_| Ok(()))
        .unwrap();
    assert_busy(f.deploy(
        &mut writer,
        "alpha",
        "failed-update",
        &[definition("not deployed")],
        20,
    ));
    assert_busy(f.deploy(
        &mut writer,
        "new",
        "failed-registration",
        &[definition("not registered")],
        20,
    ));
    assert_busy(writer.claim(ALPHA, 1, TICK, 20));
    drop(read);
    drop(writer);

    let mut writer = f.open();
    writer.0.busy_timeout(Duration::ZERO).unwrap();
    assert_eq!(writer.routines().unwrap(), before);
    assert!(writer.unsettled().unwrap().is_empty());
    // The failed first registration did not reserve the canonical identity.
    writer
        .deploy(
            Snapshot {
                alias: "another",
                repository: &f.repo("new"),
                revision: "r1",
                routines: &[],
            },
            20,
        )
        .unwrap();
    let id = claimed(writer.claim(ALPHA, 1, TICK, 20).unwrap());
    let read = reader.transaction().unwrap();
    read.query_row("SELECT count(*) FROM executions", [], |_| Ok(()))
        .unwrap();
    assert_busy(writer.authorize_launch(id, "digest", 21));
    assert_busy(writer.record(id, transition(1, Status::Failed, false)));
    assert_busy(writer.begin_notice(id, Notice::Failure, 21));
    drop(read);
    drop(writer);
    let mut store = f.open();
    let execution = store.execution(id).unwrap().unwrap();
    assert_eq!(execution.status, Status::Starting);
    assert!(!execution.unresolved);
    assert_eq!(execution.intent_at, None);
    assert!(store.events(id).unwrap().is_empty());
    assert_eq!(store.delivery(id, Notice::Failure).unwrap(), None);
    assert!(store.begin_notice(id, Notice::Failure, 22).unwrap());
    assert!(store.authorize_launch(id, "digest", 22).unwrap());
}

#[test]
fn restart_preserves_evidence_exclusion_and_notification_keys() {
    let f = Fixture::new();
    let mut store = f.seed();
    let id = claimed(store.claim(ALPHA, 1, MANUAL, 20).unwrap());
    assert!(matches!(
        store.record(id, transition(1, Status::Working, false)),
        Err(Error::InvalidTransition)
    ));
    assert!(matches!(
        store.record(id, transition(1, Status::Failed, true)),
        Err(Error::InvalidTransition)
    ));
    assert!(store.authorize_launch(id, "digest", 21).unwrap());
    for (sequence, kind) in [
        (1, EventKind::Terminal("tab-1")),
        (2, EventKind::Process("process-1")),
        (3, EventKind::Session("session-1")),
    ] {
        store
            .record(
                id,
                Evidence {
                    sequence,
                    turn: None,
                    at: 22,
                    kind,
                    detail: "observed",
                },
            )
            .unwrap();
    }
    assert!(matches!(
        store.record(id, transition(3, Status::Waiting, false)),
        Err(Error::EvidenceSequence { expected: 4 })
    ));
    store
        .record(id, transition(4, Status::Waiting, false))
        .unwrap();
    assert!(!store.begin_notice(id, Notice::Wait(1), 28).unwrap());
    assert!(store.begin_notice(id, Notice::Wait(4), 28).unwrap());
    assert!(store.finish_notice(id, Notice::Wait(4), true).unwrap());
    assert!(store.begin_notice(id, Notice::Reminder(4), 29).unwrap());
    store
        .record(id, transition(5, Status::Stopping, false))
        .unwrap();
    assert!(matches!(
        store.record(id, transition(6, Status::Failed, false)),
        Err(Error::InvalidTransition)
    ));
    store
        .record(id, transition(6, Status::Failed, true))
        .unwrap();
    assert!(store.begin_notice(id, Notice::Failure, 30).unwrap());
    assert!(store.finish_notice(id, Notice::Failure, false).unwrap());
    drop(store);

    let mut store = f.open();
    let execution = store.execution(id).unwrap().unwrap();
    assert_eq!(execution.status, Status::Failed);
    assert!(execution.unresolved);
    assert_eq!(execution.finalized_at, Some(30));
    assert_eq!(execution.prompt_digest.as_deref(), Some("digest"));
    assert_eq!(execution.terminal_ref.as_deref(), Some("tab-1"));
    assert_eq!(execution.process_ref.as_deref(), Some("process-1"));
    assert_eq!(execution.session_ref.as_deref(), Some("session-1"));
    assert_eq!(store.unsettled().unwrap(), [execution]);
    assert_eq!(
        store.claim(ALPHA, 1, MANUAL, 30).unwrap(),
        Claim::Blocked(id)
    );
    assert!(
        matches!(store.claim(ALPHA, 1, TICK, 30).unwrap(), Claim::SkippedOverlap { blocked_by, .. } if blocked_by == id)
    );
    claimed(store.claim(BETA, 1, TICK, 30).unwrap());
    assert!(
        matches!(f.deploy(&mut store, "alpha", "r3", &[], 30), Err(Error::RemovalBlocked { execution, .. }) if execution == id)
    );
    assert!(!store.authorize_launch(id, "digest", 30).unwrap());
    assert!(!store.begin_notice(id, Notice::Wait(4), 30).unwrap());
    assert!(!store.begin_notice(id, Notice::Reminder(4), 30).unwrap());
    assert_eq!(
        store.delivery(id, Notice::Wait(4)).unwrap(),
        Some(Delivery::Delivered)
    );
    assert_eq!(
        store.delivery(id, Notice::Reminder(4)).unwrap(),
        Some(Delivery::Attempted)
    );
    assert_eq!(store.delivery(id, Notice::Reminder(1)).unwrap(), None);
    assert_eq!(
        store.delivery(id, Notice::Failure).unwrap(),
        Some(Delivery::Failed)
    );
    assert!(!store.finish_notice(id, Notice::Failure, true).unwrap());
    assert!(store.begin_notice(id, Notice::Overlap, 30).unwrap());
    assert!(!store.begin_notice(id, Notice::Overlap, 31).unwrap());
    assert!(matches!(
        store.record(id, transition(7, Status::Succeeded, false)),
        Err(Error::InvalidTransition)
    ));
    store
        .record(
            id,
            Evidence {
                sequence: 7,
                turn: None,
                at: 31,
                kind: EventKind::Session("recovered-session"),
                detail: "synthetic recovery reference",
            },
        )
        .unwrap();
    store
        .record(
            id,
            Evidence {
                sequence: 8,
                turn: None,
                at: 32,
                kind: EventKind::Resolution { actor: "owner" },
                detail: "synthetic confirmed absence",
            },
        )
        .unwrap();
    let history = store.events(id).unwrap();
    assert_eq!(
        history
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        [1, 2, 3, 4, 5, 6, 7, 8]
    );
    assert_eq!(history[5].kind, "failed_unresolved");
    assert_eq!(history[5].turn, Some(1));
    assert_eq!(history[7].value.as_deref(), Some("owner"));
    let resolved = store.execution(id).unwrap().unwrap();
    assert_eq!(resolved.status, Status::Failed);
    assert!(!resolved.unresolved);
    assert_eq!(resolved.finalized_at, Some(30));
    assert_eq!(resolved.session_ref.as_deref(), Some("recovered-session"));
    assert!(matches!(
        store.record(
            id,
            Evidence {
                sequence: 9,
                turn: Some(2),
                at: 33,
                kind: EventKind::Observation("late"),
                detail: "after resolution",
            }
        ),
        Err(Error::InvalidTransition)
    ));
    assert_eq!(
        store.claim(ALPHA, 1, TICK, 33).unwrap(),
        Claim::AlreadyHandled
    );
    assert_ne!(claimed(store.claim(ALPHA, 1, MANUAL, 33).unwrap()), id);
}

#[test]
fn migration_version_survives_reopen_and_future_schema_is_rejected() {
    let f = Fixture::new();
    drop(f.open());
    let conn = Connection::open(&f.db).unwrap();
    let version = conn
        .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
        .unwrap();
    assert_eq!(version, MIGRATIONS.len() as i64);
    drop(f.open());
    let future = version + 1;
    conn.pragma_update(None, "user_version", future).unwrap();
    assert!(matches!(Store::open(&f.db), Err(Error::SchemaVersion(found)) if found == future));
}

#[test]
fn both_version_three_histories_upgrade_without_losing_evidence() {
    let context = RenderContext {
        scheduled_at: "2026-07-13T09:00:00.123456789+02:00".into(),
        scheduled_date: "2026-07-13".into(),
        scheduled_week: "2026-W29".into(),
        previous_scheduled_at: "2026-07-13T09:00:00+02:00".into(),
        timezone: "Europe/Amsterdam".into(),
    };
    for desktop_draft in [false, true] {
        let f = Fixture::new();
        let conn = Connection::open(&f.db).unwrap();
        for sql in &MIGRATIONS[..2] {
            conn.execute_batch(sql).unwrap();
        }
        let original_v3 = if desktop_draft { 3 } else { 2 };
        conn.execute_batch(MIGRATIONS[original_v3]).unwrap();
        conn.pragma_update(None, "user_version", 3).unwrap();
        conn.execute_batch("INSERT INTO sources VALUES ('fixture', X'2f66', 'revision', 1);
            INSERT INTO executions (source, name, revision, definition, schedule, timezone, reference_at, claimed_at, status, intent_at, prompt_digest, terminal_ref)
            VALUES ('fixture', 'journal', 'revision', 'synthetic', '* * * * *', 'UTC', 120, 123, 0, 123, 'digest', 'terminal');").unwrap();
        if desktop_draft {
            conn.execute("UPDATE executions SET wrapper_redeemed = 1", [])
                .unwrap();
        } else {
            conn.execute(
                "UPDATE executions SET render_context = ?1",
                [serde_json::to_string(&context).unwrap()],
            )
            .unwrap();
        }
        drop(conn);

        let mut store = f.open();
        let row = store.execution(1).unwrap().unwrap();
        assert_eq!(
            row.render_context.as_ref(),
            (!desktop_draft).then_some(&context)
        );
        assert_eq!(row.prompt_digest.as_deref(), Some("digest"));
        assert_eq!(row.terminal_ref.as_deref(), Some("terminal"));
        assert_eq!(
            store.redeem_wrapper(1, "digest", "terminal").unwrap(),
            !desktop_draft
        );
        drop(store);
        let mut reopened = f.open();
        assert!(!reopened.redeem_wrapper(1, "digest", "terminal").unwrap());
        let version = reopened
            .0
            .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .unwrap();
        assert_eq!(version, MIGRATIONS.len() as i64);
    }
}

#[test]
fn legacy_intent_migrates_without_inventing_render_context() {
    let f = Fixture::new();
    let conn = Connection::open(&f.db).unwrap();
    conn.execute_batch(include_str!("001.sql")).unwrap();
    conn.execute_batch(include_str!("002.sql")).unwrap();
    conn.pragma_update(None, "user_version", 2).unwrap();
    conn.execute_batch("INSERT INTO sources VALUES ('fixture', X'2f66', 'revision', 1);
        INSERT INTO executions (source, name, revision, definition, schedule, timezone, reference_at, claimed_at, status, intent_at, prompt_digest)
        VALUES ('fixture', 'journal', 'revision', 'synthetic', '* * * * *', 'UTC', 120, 123, 0, 123, 'legacy-digest');").unwrap();
    drop(conn);

    let mut store = f.open();
    let row = store.execution(1).unwrap().unwrap();
    assert_eq!(row.reference_at, 120);
    assert_eq!(row.prompt_digest.as_deref(), Some("legacy-digest"));
    assert_eq!(row.render_context, None);
    assert!(
        !store
            .authorize_launch(1, "replacement-digest", 124)
            .unwrap()
    );
}
