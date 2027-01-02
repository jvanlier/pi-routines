use std::{os::unix::fs::symlink, sync::Barrier, thread};

use chrono::DateTime;
use rusqlite::Connection;

use super::*;
use crate::{
    definition::{RoutineId, parse},
    render::prepare_manual,
    store::{self, Claim, EventKind, Evidence, Snapshot, Status, Trigger},
};

const PROMPT: &str = "--leading dash\n\"quotes\" and $HOME\n";

fn wrapper_fixture(db: &Path) -> (Store, PendingLaunch) {
    let mut store = Store::open(db).unwrap();
    let definition =
        parse(format!("+++\nschedule = '0 9 * * *'\ncwd = '~'\n+++\n{PROMPT}").as_bytes()).unwrap();
    store
        .deploy(
            Snapshot {
                alias: "test",
                repository: db.parent().unwrap(),
                revision: "synthetic",
                routines: &[store::Definition {
                    name: "routine".into(),
                    schedule: "0 9 * * *".into(),
                    timezone: definition.timezone.name().into(),
                    body: definition.markdown.clone(),
                }],
            },
            10,
        )
        .unwrap();
    let id = store::RoutineId {
        source: "test",
        name: "routine",
    };
    let Claim::Claimed(execution) = store
        .claim(id, 1, Trigger::Manual { reference_at: 20 }, 20)
        .unwrap()
    else {
        panic!("expected a fresh claim");
    };
    let prompt =
        prepare_manual(&definition, DateTime::from_timestamp(20, 0).unwrap(), None).unwrap();
    let pending = PendingLaunch::new(&Launch {
        execution,
        id: &RoutineId::new(id.source, id.name).unwrap(),
        definition: &definition,
        prompt: &prompt,
    })
    .unwrap();
    (store, pending)
}

// Model the child receiving a full grant, then execing. Do not start a process.
fn fake_exec(pending: &PendingLaunch, store: &mut Store, reference: &str) -> Option<String> {
    pending
        .redeem(store, reference, "t1")
        .unwrap()
        .map(str::to_owned)
}

fn terminal_ref(
    store: &mut Store,
    pending: &PendingLaunch,
    terminal: &str,
    sequence: i64,
) -> Result<(), store::Error> {
    store.record(
        pending.execution,
        Evidence {
            sequence,
            turn: None,
            at: 20,
            kind: EventKind::Terminal(terminal),
            detail: "synthetic Core terminal",
        },
    )
}

#[test]
fn wrapper_race_allows_only_one_exact_prompt_even_after_database_reopen() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("state.sqlite");
    let (mut store, pending) = wrapper_fixture(&db);
    let reference = pending.reference();
    assert_eq!(reference.len(), 32);
    assert!(reference.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(fake_exec(&pending, &mut store, reference).is_none()); // No intent.
    assert!(
        store
            .authorize_launch(pending.execution, &pending.digest, 20)
            .unwrap()
    );
    assert!(fake_exec(&pending, &mut store, reference).is_none()); // No terminal.
    terminal_ref(&mut store, &pending, "t1", 1).unwrap();
    assert!(terminal_ref(&mut store, &pending, "t2", 2).is_err());
    assert!(
        pending
            .redeem(&mut store, reference, "t2")
            .unwrap()
            .is_none()
    );
    assert!(fake_exec(&pending, &mut store, "wrong reference").is_none());
    drop(store);

    let barrier = Barrier::new(2);
    let deliveries = thread::scope(|scope| {
        let race = || {
            barrier.wait();
            let mut store = Store::open(&db).unwrap();
            fake_exec(&pending, &mut store, reference)
        };
        let first = scope.spawn(race);
        let second = scope.spawn(race);
        [first.join().unwrap(), second.join().unwrap()]
    });
    assert_eq!(
        deliveries.into_iter().flatten().collect::<Vec<_>>(),
        [PROMPT]
    );
    assert!(fake_exec(&pending, &mut Store::open(&db).unwrap(), reference).is_none());
}

#[test]
fn failed_commit_releases_no_data() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("state.sqlite");
    let (mut store, pending) = wrapper_fixture(&db);
    assert!(
        store
            .authorize_launch(pending.execution, &pending.digest, 20)
            .unwrap()
    );
    terminal_ref(&mut store, &pending, "t1", 1).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE fixture_failure (
        missing INTEGER REFERENCES executions(id) DEFERRABLE INITIALLY DEFERRED
    ); CREATE TRIGGER reject_redeem AFTER UPDATE OF wrapper_redeemed ON executions
        BEGIN INSERT INTO fixture_failure VALUES (-1); END;",
    )
    .unwrap();
    assert!(
        pending
            .redeem(&mut store, pending.reference(), "t1")
            .is_err()
    );
    let redeemed: bool = conn
        .query_row("SELECT wrapper_redeemed FROM executions", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(!redeemed);
}

#[cfg(target_os = "macos")]
#[test]
fn core_identity_change_closes_the_socket_without_releasing_data() {
    use std::{io::Read, os::unix::net::UnixStream};

    use super::{
        desktop::Terminal,
        wrapper::{FixtureRecipe, Rendezvous},
    };

    let outside = tempfile::tempdir().unwrap();
    let (mut store, pending) = wrapper_fixture(&outside.path().join("probe.sqlite"));
    assert!(
        store
            .authorize_launch(pending.execution, &pending.digest, 20)
            .unwrap()
    );
    store
        .record(
            pending.execution,
            Evidence {
                sequence: 1,
                turn: None,
                at: 20,
                kind: EventKind::Terminal("t1"),
                detail: "synthetic Core terminal",
            },
        )
        .unwrap();

    let fixture = tempfile::Builder::new()
        .prefix("pi-routines-desktop.")
        .tempdir_in("/private/tmp")
        .unwrap();
    let cwd = fixture.path().join("main");
    fs::create_dir(&cwd).unwrap();
    let suffix = fixture
        .path()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .split_once('.')
        .unwrap()
        .1;
    fs::write(
        cwd.join("README.md"),
        format!("Synthetic Desktop fixture {suffix}."),
    )
    .unwrap();
    let pivm = outside.path().canonicalize().unwrap().join("pivm");
    fs::write(&pivm, "not an executable").unwrap();
    let rendezvous = Rendezvous::fixture(
        &pending,
        &[fixture.path().into()],
        FixtureRecipe {
            cwd: cwd.clone(),
            pivm,
            extensions: vec![],
            selectors: Selectors {
                slot: None,
                enable: Some(vec!["none".into()]),
            },
        },
    )
    .unwrap();
    let argv = rendezvous.argv(&pending).unwrap();
    let socket = Path::new("/private/tmp")
        .join(format!("pr-{}", pending.reference()))
        .join("socket");
    let mut peer = UnixStream::connect(&socket).unwrap();
    let terminal = |created_ms| Terminal {
        address: "t1".into(),
        pid: std::process::id() as i32,
        created_ms,
        keep: false,
        state: "live".into(),
        cwd: cwd.clone(),
        argv: argv.to_vec(),
        first_message: None,
        status: None,
    };
    let error = rendezvous
        .release_with(&pending, &mut store, &terminal(1), || Ok(terminal(2)))
        .err()
        .unwrap();
    assert_eq!(error.to_string(), "terminal changed before release");
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    assert!(UnixStream::connect(socket).is_err());
}

#[test]
fn lost_reply_does_not_restore_grant() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("state.sqlite");
    let (mut store, pending) = wrapper_fixture(&db);
    assert!(
        store
            .authorize_launch(pending.execution, &pending.digest, 20)
            .unwrap()
    );
    terminal_ref(&mut store, &pending, "t1", 1).unwrap();
    assert!(
        pending
            .redeem(&mut store, pending.reference(), "t1")
            .unwrap()
            .is_some()
    );
    drop(store); // Discard the grant without invoking even the fake child exec.
    let mut store = Store::open(&db).unwrap();
    assert!(fake_exec(&pending, &mut store, pending.reference()).is_none());
    let run = store.execution(pending.execution).unwrap().unwrap();
    assert_eq!(run.status, Status::Starting);
    assert_eq!(run.terminal_ref.as_deref(), Some("t1"));
}

#[test]
fn wrapper_refuses_a_mismatched_digest_and_stopped_assignment() {
    for (digest_matches, stopping) in [(false, false), (true, true)] {
        let root = tempfile::tempdir().unwrap();
        let (mut store, pending) = wrapper_fixture(&root.path().join("state.sqlite"));
        let digest = if digest_matches {
            &pending.digest
        } else {
            "sha256:different"
        };
        assert!(
            store
                .authorize_launch(pending.execution, digest, 20)
                .unwrap()
        );
        terminal_ref(&mut store, &pending, "t1", 1).unwrap();
        if stopping {
            #[cfg(target_os = "macos")]
            {
                assert!(
                    store
                        .reserve_dispatch(pending.execution, "synthetic scope")
                        .unwrap()
                );
                assert_eq!(
                    store.cancel(pending.execution, 21, true).unwrap(),
                    crate::store::Cancellation::Stopping
                );
            }
            #[cfg(not(target_os = "macos"))]
            store
                .record(
                    pending.execution,
                    Evidence {
                        sequence: 2,
                        turn: None,
                        at: 21,
                        detail: "synthetic cancellation",
                        kind: EventKind::Transition {
                            to: Status::Stopping,
                            unresolved: false,
                        },
                    },
                )
                .unwrap();
        }
        assert!(fake_exec(&pending, &mut store, pending.reference()).is_none());
    }
}

fn fixture(cwd: &str, extra: &str) -> Definition {
    parse(format!("+++\nschedule = '0 9 * * *'\ncwd = '{cwd}'\n{extra}\n+++\nSynthetic").as_bytes())
        .unwrap()
}

#[test]
fn resolves_home_relative_paths_to_the_requested_directory() {
    let home = tempfile::tempdir().unwrap();
    let main = home.path().join("checkout/main");
    fs::create_dir_all(&main).unwrap();
    symlink("checkout/main", home.path().join("linked main")).unwrap();
    for cwd in ["~/linked main", "~//linked main"] {
        let definition = fixture(cwd, "space = 'Fixture Space'\nenable = ['none']");
        let checked = preflight(&definition, Some(home.path()), None).unwrap();
        assert_eq!(checked.cwd(), fs::canonicalize(&main).unwrap());
        assert_eq!(checked.space(), "Fixture Space");
        assert_eq!(
            checked.selectors().enable.as_deref(),
            Some(["none".to_owned()].as_slice())
        );
    }

    let definition = fixture("~", "");
    let checked = preflight(&definition, Some(home.path()), None).unwrap();
    assert_eq!(checked.cwd(), fs::canonicalize(home.path()).unwrap());
    assert!(checked.selectors().enable.is_none());
}

#[test]
fn rejects_unusable_paths_and_space() {
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("file"), "not a directory").unwrap();
    symlink("missing", home.path().join("broken")).unwrap();
    for cwd in ["checkout/main", "~other", "~/file", "~/broken", "~/missing"] {
        let error = preflight(&fixture(cwd, ""), Some(home.path()), None).unwrap_err();
        assert!(error.to_string().starts_with("cwd:"));
    }
    let definition = fixture("~", "");
    assert!(preflight(&definition, None, None).is_err());
    assert!(preflight(&definition, Some(Path::new("relative")), None).is_err());

    for extra in ["space = ' '", r#"space = "bad\nname""#] {
        let error = preflight(&fixture("~", extra), Some(home.path()), None).unwrap_err();
        assert!(error.to_string().starts_with("space:"));
    }
}

#[test]
fn validates_selector_syntax_and_rejects_inherited_resource_overrides() {
    let home = tempfile::tempdir().unwrap();
    let authored = fixture("~", "slot = 'strong'\nenable = ['browser', 'web']");
    let checked = preflight(&authored, Some(home.path()), None).unwrap();
    assert_eq!(checked.selectors().slot.as_deref(), Some("strong"));
    assert_eq!(checked.selectors().enable, authored.enable);

    for slot in [
        "",
        "named",
        " strong",
        "--approve",
        "@file",
        "strong --approve",
    ] {
        let definition = fixture("~", &format!("slot = '{slot}'"));
        let error = preflight(&definition, Some(home.path()), None).unwrap_err();
        assert!(error.to_string().starts_with("slot:"));
    }

    for enable in [
        "[]",
        "['unknown']",
        "['none', 'web']",
        "['none', 'none']",
        "['web', 'web']",
        "['web,browser']",
        "['web browser']",
        "['--approve']",
        "['@file']",
        r#"["web\n--approve"]"#,
    ] {
        let definition = fixture("~", &format!("enable = {enable}"));
        let error = preflight(&definition, Some(home.path()), None).unwrap_err();
        assert!(error.to_string().starts_with("enable:"));
    }
    for extra in ["", "enable = ['none']", "enable = ['web']"] {
        let definition = fixture("~", extra);
        for value in ["", "web", "none"] {
            let error =
                preflight(&definition, Some(home.path()), Some(OsStr::new(value))).unwrap_err();
            assert!(error.to_string().contains("PI_ENABLE"));
        }
    }
    assert!(
        preflight(
            &fixture("~", "interactive = false"),
            Some(home.path()),
            None
        )
        .is_err()
    );
}
