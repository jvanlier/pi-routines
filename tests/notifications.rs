use pi_routines::{
    definition::RoutineId,
    notifications::{Attempt, Event, Failure, Wait, decide, dispatch_pending},
    store::{
        Claim, Definition, Delivery, EventKind, Evidence, Notice, RoutineId as StoreId, Snapshot,
        Status, Store, Trigger,
    },
};

const ID: StoreId<'_> = StoreId {
    source: "fixture",
    name: "review",
};
const TICK: Trigger = Trigger::Scheduled {
    tick: 20,
    stale: false,
};

#[derive(Default)]
struct Sink {
    messages: Vec<String>,
    denied: bool,
}

impl Sink {
    fn send(&mut self, text: &str) -> Result<(), &'static str> {
        self.messages.push(text.into());
        if self.denied { Err("denied") } else { Ok(()) }
    }
}

struct Fixture {
    root: tempfile::TempDir,
    id: RoutineId,
    execution: i64,
}

impl Fixture {
    fn new() -> (Self, Store) {
        let root = tempfile::tempdir().unwrap();
        let mut store = Store::open(&root.path().join("test.db")).unwrap();
        store
            .deploy(
                Snapshot {
                    alias: ID.source,
                    repository: &root.path().join("synthetic.git"),
                    revision: "test",
                    routines: &[Definition {
                        name: ID.name.into(),
                        schedule: "0 9 * * *".into(),
                        timezone: "UTC".into(),
                        body: "synthetic private prompt".into(),
                    }],
                },
                10,
            )
            .unwrap();
        let Claim::Claimed(execution) = store.claim(ID, 1, TICK, 20).unwrap() else {
            panic!("expected a scheduled claim");
        };
        (
            Self {
                root,
                id: RoutineId::new(ID.source, ID.name).unwrap(),
                execution,
            },
            store,
        )
    }

    fn reopen(&self) -> Store {
        Store::open(&self.root.path().join("test.db")).unwrap()
    }

    fn current_wait(&self, store: &Store) -> Option<Wait> {
        Wait::current(
            &store.execution(self.execution).unwrap().unwrap(),
            &store.events(self.execution).unwrap(),
        )
    }

    fn transition(&self, store: &mut Store, sequence: i64, at: i64, to: Status, unresolved: bool) {
        store
            .record(
                self.execution,
                Evidence {
                    sequence,
                    at,
                    turn: None,
                    kind: EventKind::Transition { to, unresolved },
                    detail: "synthetic lifecycle transition",
                },
            )
            .unwrap();
    }

    fn emit(
        &self,
        store: &mut Store,
        sink: &mut Sink,
        event: Event,
        now: i64,
    ) -> Option<Attempt<&'static str>> {
        let alert = decide(&self.id, self.execution, event, now)?;
        Some(
            alert
                .attempt(
                    |execution, notice| Ok(store.begin_notice(execution, notice, now)?),
                    |text| sink.send(text),
                )
                .unwrap(),
        )
    }
}

#[test]
fn dispatch_recovers_failed_and_pending_attempts_without_redelivery() {
    let (fixture, mut writer) = Fixture::new();
    let mut store = fixture.reopen();
    let mut sink = Sink {
        denied: true,
        ..Sink::default()
    };
    fixture.transition(&mut writer, 1, 21, Status::Failed, false);
    dispatch_pending(&mut store, 21, || true, |text| sink.send(text)).unwrap();
    assert_eq!(
        store.delivery(fixture.execution, Notice::Failure).unwrap(),
        Some(Delivery::Failed)
    );
    assert_eq!(
        writer.execution(fixture.execution).unwrap().unwrap().status,
        Status::Failed
    );
    assert_eq!(
        writer.claim(ID, 1, TICK, 21).unwrap(),
        Claim::AlreadyHandled
    );

    let Claim::Claimed(next) = writer
        .claim(
            ID,
            1,
            Trigger::Scheduled {
                tick: 22,
                stale: false,
            },
            22,
        )
        .unwrap()
    else {
        panic!("expected a new scheduled execution");
    };
    writer
        .record(
            next,
            Evidence {
                sequence: 1,
                turn: None,
                at: 22,
                kind: EventKind::Transition {
                    to: Status::Failed,
                    unresolved: false,
                },
                detail: "headless runtime timed out",
            },
        )
        .unwrap();
    // Simulate process loss after committing permission to send, before persisting a result.
    assert!(writer.begin_notice(next, Notice::Failure, 22).unwrap());
    drop(store);
    drop(writer);
    let mut restarted = fixture.reopen();
    dispatch_pending(&mut restarted, 23, || true, |text| sink.send(text)).unwrap();
    assert_eq!(
        restarted.delivery(next, Notice::Failure).unwrap(),
        Some(Delivery::Attempted)
    );
    assert_eq!(sink.messages.len(), 1);
}

#[test]
fn dispatch_revalidates_current_wait_between_selection_and_claim() {
    let (fixture, mut writer) = Fixture::new();
    let mut reader = fixture.reopen();
    assert!(
        writer
            .authorize_launch(fixture.execution, "synthetic-digest", 21)
            .unwrap()
    );
    fixture.transition(&mut writer, 1, 100, Status::Working, false);
    writer
        .record(
            fixture.execution,
            Evidence {
                sequence: 2,
                turn: None,
                at: 101,
                kind: EventKind::Observation("synthetic-handoff"),
                detail: "not a wait",
            },
        )
        .unwrap();
    let mut sink = Sink::default();
    dispatch_pending(&mut reader, 101, || true, |text| sink.send(text)).unwrap();
    assert!(sink.messages.is_empty());

    fixture.transition(&mut writer, 3, 110, Status::Waiting, false);
    assert_eq!(
        dispatch_pending(&mut reader, 110, || true, |text| sink.send(text)).unwrap(),
        Some(110 + 28_800)
    );
    dispatch_pending(&mut reader, 110 + 28_799, || true, |text| sink.send(text)).unwrap();
    assert_eq!(sink.messages.len(), 1);
    assert_eq!(
        reader
            .delivery(fixture.execution, Notice::Reminder(3))
            .unwrap(),
        None
    );

    let wake = 110 + 28_800;
    let mut checked = false;
    dispatch_pending(
        &mut reader,
        wake,
        || {
            // A lifecycle writer ends the selected wait and starts a new episode
            // while the dispatcher is between its read and the attempt transaction.
            fixture.transition(&mut writer, 4, wake, Status::Working, false);
            fixture.transition(&mut writer, 5, wake, Status::Waiting, false);
            checked = true;
            true
        },
        |text| sink.send(text),
    )
    .unwrap();
    assert!(checked);
    assert_eq!(sink.messages.len(), 1);
    assert_eq!(
        reader
            .delivery(fixture.execution, Notice::Reminder(3))
            .unwrap(),
        None
    );

    dispatch_pending(&mut reader, wake, || true, |text| sink.send(text)).unwrap();
    drop(reader);
    let mut restarted = fixture.reopen();
    dispatch_pending(
        &mut restarted,
        wake + 28_800,
        || true,
        |text| sink.send(text),
    )
    .unwrap();
    dispatch_pending(
        &mut restarted,
        wake + 28_801,
        || true,
        |text| sink.send(text),
    )
    .unwrap();
    assert_eq!(sink.messages.len(), 3);
    assert!(sink.messages[2].ends_with("still needs input"));
    assert_eq!(
        restarted
            .delivery(fixture.execution, Notice::Reminder(5))
            .unwrap(),
        Some(Delivery::Delivered)
    );
}

#[test]
fn first_dispatch_does_not_flood_old_history_or_send_two_wait_alerts() {
    let (fixture, mut store) = Fixture::new();
    let now = 100_000;
    store
        .claim(
            ID,
            1,
            Trigger::Scheduled {
                tick: 21,
                stale: false,
            },
            21,
        )
        .unwrap();
    fixture.transition(&mut store, 1, 22, Status::Failed, false);
    let Claim::Claimed(waiting) = store
        .claim(
            ID,
            1,
            Trigger::Scheduled {
                tick: 23,
                stale: false,
            },
            23,
        )
        .unwrap()
    else {
        panic!("expected a fresh execution");
    };
    assert!(
        store
            .authorize_launch(waiting, "synthetic-digest", 24)
            .unwrap()
    );
    store
        .record(
            waiting,
            Evidence {
                sequence: 1,
                turn: None,
                at: 25,
                kind: EventKind::Transition {
                    to: Status::Waiting,
                    unresolved: false,
                },
                detail: "synthetic attention",
            },
        )
        .unwrap();

    let mut sink = Sink::default();
    let mut restarted = fixture.reopen();
    dispatch_pending(&mut restarted, now, || true, |text| sink.send(text)).unwrap();
    dispatch_pending(&mut restarted, now + 1, || true, |text| sink.send(text)).unwrap();
    assert_eq!(
        sink.messages,
        [format!("fixture:review · #{waiting} — needs input")]
    );
    assert_eq!(
        restarted
            .delivery(fixture.execution, Notice::Failure)
            .unwrap(),
        None
    );
    assert_eq!(
        restarted
            .delivery(fixture.execution, Notice::Overlap)
            .unwrap(),
        None
    );
    dispatch_pending(
        &mut restarted,
        now + 28_800,
        || true,
        |text| sink.send(text),
    )
    .unwrap();
    assert_eq!(sink.messages.len(), 2);
    assert!(sink.messages[1].ends_with("still needs input"));
}

#[test]
fn dispatch_scopes_overlap_to_the_blocking_assignment_across_sources() {
    let (fixture, mut store) = Fixture::new();
    let other = StoreId {
        source: "other",
        name: ID.name,
    };
    store
        .deploy(
            Snapshot {
                alias: other.source,
                repository: &fixture.root.path().join("other.git"),
                revision: "synthetic",
                routines: &[store
                    .execution(fixture.execution)
                    .unwrap()
                    .unwrap()
                    .definition],
            },
            10,
        )
        .unwrap();
    let Claim::Claimed(other_execution) = store.claim(other, 1, TICK, 20).unwrap() else {
        panic!("same stem in another source has an independent assignment");
    };
    for id in [ID, other] {
        assert!(matches!(
            store
                .claim(
                    id,
                    1,
                    Trigger::Scheduled {
                        tick: 21,
                        stale: true
                    },
                    21
                )
                .unwrap(),
            Claim::SkippedStale(_)
        ));
        for tick in [22, 23] {
            assert!(matches!(
                store
                    .claim(id, 1, Trigger::Scheduled { tick, stale: false }, tick)
                    .unwrap(),
                Claim::SkippedOverlap { .. }
            ));
        }
    }
    let mut sink = Sink::default();
    dispatch_pending(&mut store, 23, || true, |text| sink.send(text)).unwrap();
    let mut restarted = fixture.reopen();
    dispatch_pending(&mut restarted, 99, || true, |text| sink.send(text)).unwrap();
    assert_eq!(
        sink.messages,
        [
            format!(
                "fixture:review · #{} — skipped an overlapping tick",
                fixture.execution
            ),
            format!("other:review · #{other_execution} — skipped an overlapping tick"),
        ]
    );
}

#[test]
fn alerts_on_each_failure_category() {
    let id = RoutineId::new(ID.source, ID.name).unwrap();
    for (failure, reason) in [
        (Failure::Terminal, "execution failed"),
        (Failure::Interrupted, "execution interrupted"),
        (Failure::StartupTimeout, "startup timed out"),
        (Failure::HeadlessTimeout, "headless execution timed out"),
        (Failure::UncertainStop, "stop could not be confirmed"),
    ] {
        let mut sink = Sink::default();
        let alert = decide(&id, 42, Event::Failure(failure), 20).unwrap();
        assert_eq!(
            alert
                .attempt(|_, _| Ok(true), |text| sink.send(text))
                .unwrap(),
            Attempt::Delivered
        );
        assert_eq!(sink.messages, [format!("fixture:review · #42 — {reason}")]);
    }
}

#[test]
fn only_first_overlap_per_blocker_and_ordinary_events_are_silent() {
    let (fixture, mut store) = Fixture::new();
    let mut sink = Sink::default();
    for event in [
        Event::Started,
        Event::Succeeded,
        Event::SkippedStale,
        Event::Cancelled,
        Event::WorktreeHandoff,
    ] {
        assert_eq!(fixture.emit(&mut store, &mut sink, event, 20), None);
    }
    for (tick, expected) in [(21, Attempt::Delivered), (22, Attempt::Duplicate)] {
        let Claim::SkippedOverlap {
            execution,
            blocked_by,
        } = store
            .claim(ID, 1, Trigger::Scheduled { tick, stale: false }, tick)
            .unwrap()
        else {
            panic!("expected a skipped overlap");
        };
        let alert = decide(&fixture.id, execution, Event::Overlap { blocked_by }, tick).unwrap();
        assert_eq!(alert.execution(), fixture.execution);
        assert_eq!(
            alert
                .attempt(
                    |id, notice| Ok(store.begin_notice(id, notice, tick)?),
                    |text| sink.send(text)
                )
                .unwrap(),
            expected
        );
    }
    assert_eq!(
        sink.messages,
        [format!(
            "fixture:review · #{} — skipped an overlapping tick",
            fixture.execution
        )]
    );
}

#[test]
fn reminder_is_once_per_current_wait_episode_after_eight_hours() {
    let (fixture, mut store) = Fixture::new();
    let mut sink = Sink::default();
    let mut now = 100;
    assert!(
        store
            .authorize_launch(fixture.execution, "synthetic-digest", 21)
            .unwrap()
    );
    fixture.transition(&mut store, 1, now, Status::Waiting, false);
    let wait = fixture.current_wait(&store).unwrap();
    assert_eq!(
        fixture.emit(&mut store, &mut sink, Event::WaitEntered(wait), now),
        Some(Attempt::Delivered)
    );
    assert_eq!(
        fixture.emit(&mut store, &mut sink, Event::WaitEntered(wait), now),
        Some(Attempt::Duplicate)
    );
    now += 8 * 60 * 60 - 1;
    assert_eq!(
        fixture.emit(&mut store, &mut sink, Event::CheckReminder(Some(wait)), now),
        None
    );
    now += 1;
    assert_eq!(
        fixture.emit(&mut store, &mut sink, Event::CheckReminder(Some(wait)), now),
        Some(Attempt::Delivered)
    );
    drop(store);
    let mut store = fixture.reopen();
    now += 60;
    assert_eq!(
        fixture.emit(&mut store, &mut sink, Event::CheckReminder(Some(wait)), now),
        Some(Attempt::Duplicate)
    );
    // Resume: no current episode, even though the old timer is due.
    fixture.transition(&mut store, 2, now, Status::Working, false);
    let resumed = fixture.current_wait(&store);
    assert_eq!(
        fixture.emit(&mut store, &mut sink, Event::CheckReminder(resumed), now),
        None
    );
    fixture.transition(&mut store, 3, now, Status::Waiting, false);
    let next = fixture.current_wait(&store).unwrap();
    assert_eq!(
        fixture.emit(&mut store, &mut sink, Event::WaitEntered(next), now),
        Some(Attempt::Delivered)
    );
    assert_eq!(
        fixture.emit(&mut store, &mut sink, Event::CheckReminder(Some(next)), now),
        None
    );
    // Wake after the deadline: send only for this still-current episode.
    now += 9 * 60 * 60;
    assert_eq!(
        fixture.emit(&mut store, &mut sink, Event::CheckReminder(Some(next)), now),
        Some(Attempt::Delivered)
    );
    assert_eq!(sink.messages.len(), 4);
    assert!(sink.messages[1].ends_with("still needs input"));
    fixture.transition(&mut store, 4, now, Status::Failed, false);
    assert!(fixture.current_wait(&store).is_none());
}

#[test]
fn dispatcher_classifies_durable_failure_evidence() {
    for (detail, unresolved, expected) in [
        ("restart: no launch intent", false, "execution interrupted"),
        ("Pi runtime attachment timed out", true, "startup timed out"),
        (
            "interactive worktree handoff timed out",
            true,
            "worktree handoff timed out",
        ),
        (
            "headless runtime timed out",
            true,
            "headless execution timed out",
        ),
        (
            "launcher could not confirm non-start",
            true,
            "launch could not be confirmed",
        ),
        (
            "synthetic termination could not be confirmed",
            true,
            "stop could not be confirmed",
        ),
        ("synthetic \"private detail\"", false, "execution failed"),
    ] {
        let (fixture, mut store) = Fixture::new();
        if unresolved {
            assert!(
                store
                    .authorize_launch(fixture.execution, "synthetic-digest", 21)
                    .unwrap()
            );
        }
        store
            .record(
                fixture.execution,
                Evidence {
                    sequence: 1,
                    turn: None,
                    at: 22,
                    kind: EventKind::Transition {
                        to: Status::Failed,
                        unresolved,
                    },
                    detail,
                },
            )
            .unwrap();
        let mut sink = Sink::default();
        dispatch_pending(&mut store, 22, || true, |text| sink.send(text)).unwrap();
        assert_eq!(
            sink.messages,
            [format!(
                "fixture:review · #{} — {expected}",
                fixture.execution
            )]
        );
    }
}

#[test]
fn finalized_desktop_non_start_alerts_and_denied_delivery_does_not_retry() {
    let (fixture, mut store) = Fixture::new();
    store
        .record(
            fixture.execution,
            Evidence {
                sequence: 1,
                turn: None,
                at: 21,
                kind: EventKind::Transition {
                    to: Status::Failed,
                    unresolved: false,
                },
                detail: "Herdr Desktop is not running; open it before a future run",
            },
        )
        .unwrap();
    let execution = store.execution(fixture.execution).unwrap().unwrap();
    assert!(execution.terminal_ref.is_none() && execution.session_ref.is_none());
    let mut events = store.events(execution.id).unwrap();
    let failure = Failure::from_finalized(&execution, &events[0]).unwrap();
    let mut sink = Sink {
        denied: true,
        ..Sink::default()
    };
    assert_eq!(
        fixture.emit(&mut store, &mut sink, Event::Failure(failure), 21),
        Some(Attempt::DeliveryFailed("denied"))
    );
    assert_eq!(
        sink.messages,
        [format!(
            "fixture:review · #{} — Herdr Desktop is not running; open it before a future run",
            execution.id
        )]
    );
    drop(store);
    let mut store = fixture.reopen();
    assert_eq!(
        fixture.emit(&mut store, &mut sink, Event::Failure(failure), 22),
        Some(Attempt::Duplicate)
    );
    // Without a finish callback, a consumed attempt is still durable across restart.
    assert_eq!(
        store.delivery(execution.id, Notice::Failure).unwrap(),
        Some(Delivery::Attempted)
    );
    assert_eq!(store.execution(execution.id).unwrap(), Some(execution));
    assert_eq!(store.claim(ID, 1, TICK, 22).unwrap(), Claim::AlreadyHandled);
    assert_eq!(sink.messages.len(), 1);

    // Quotes, multiline text and prompt-like data in failure evidence never reach the sink.
    let execution = store.execution(fixture.execution).unwrap().unwrap();
    events[0].detail = "\"quoted secret\"\nsecond line".into();
    let failure = Failure::from_finalized(&execution, &events[0]).unwrap();
    let alert = decide(&fixture.id, execution.id, Event::Failure(failure), 22).unwrap();
    assert_eq!(
        alert.text(),
        format!("fixture:review · #{} — execution failed", execution.id)
    );
    assert!(RoutineId::new("\"quoted\"\nsource", ID.name).is_err());
    let long_id = RoutineId::new(&"a".repeat(500), &"b".repeat(500)).unwrap();
    let bounded = decide(&long_id, 42, Event::Failure(failure), 22).unwrap();
    assert_eq!(
        bounded.text(),
        format!(
            "{}...:{}... · #42 — execution failed",
            "a".repeat(45),
            "b".repeat(45)
        )
    );
}
