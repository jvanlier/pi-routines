use std::{
    env, fs,
    io::Write,
    os::unix::{
        fs::{MetadataExt, PermissionsExt, symlink},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use pi_routines::{
    control::Daemon,
    scheduler::{Launch, LaunchFailure, Launcher},
    store::{EventKind, Evidence, Execution, Store},
};

const AT: &str = "2026-07-15T20:00";
const BODY: &str = "+++\nschedule = '0 0 29 2 *'\ntimezone = 'Europe/Amsterdam'\ncwd = '/synthetic'\n+++\nSynthetic private prompt {{ scheduled_at }}\n";

struct Fake {
    state: PathBuf,
}

impl Launcher for Fake {
    fn launch(&mut self, launch: Launch<'_>) -> Result<(), LaunchFailure> {
        let mut dispatches = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.state.join("synthetic-dispatches"))
            .unwrap();
        writeln!(dispatches, "{} {}", launch.id, launch.execution).unwrap();
        if launch.id.source() == "right" {
            return Err(LaunchFailure::Uncertain);
        }
        let mut store = Store::open(&self.state.join("routines.db")).unwrap();
        let row = store.execution(launch.execution).unwrap().unwrap();
        store
            .record(
                launch.execution,
                Evidence {
                    sequence: 1,
                    turn: None,
                    at: row.claimed_at,
                    kind: EventKind::Terminal("synthetic-terminal"),
                    detail: "synthetic observation",
                },
            )
            .unwrap();
        Ok(())
    }

    fn dispatch_is_fenced(&self) -> bool {
        true
    }

    fn focus(&mut self, _store: &Store, row: &Execution) -> anyhow::Result<()> {
        anyhow::ensure!(
            row.terminal_ref.as_deref() == Some("synthetic-terminal"),
            "not the fixture terminal"
        );
        anyhow::ensure!(
            !self.state.join("synthetic-closed").exists(),
            "original terminal is closed"
        );
        fs::write(self.state.join("synthetic-focused"), row.id.to_string())?;
        Ok(())
    }
}

// Spawn this test in a disposable process; no synthetic adapter is available
// from the production binary. Terminating it leaves a realistic stale socket.
#[test]
#[ignore]
fn fake_daemon_child() {
    let state = PathBuf::from(env::var_os("PI_ROUTINES_STATE_DIR").unwrap());
    Daemon::open(&state).unwrap().run(Fake { state }).unwrap();
}

struct Worker(Child);

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(command: &mut Command, state: &Path) -> Worker {
    let worker = Worker(
        command
            .env("PI_ROUTINES_STATE_DIR", state)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if cli(state, &["status"]).status.success() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "fixture daemon did not become ready"
        );
        thread::sleep(Duration::from_millis(20));
    }
    worker
}

fn fake(state: &Path) -> Worker {
    start(
        Command::new(env::current_exe().unwrap()).args([
            "--ignored",
            "--exact",
            "fake_daemon_child",
        ]),
        state,
    )
}

fn cli(state: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pi-routines"))
        .env("PI_ROUTINES_STATE_DIR", state)
        .args(args)
        .output()
        .unwrap()
}

fn expect(state: &Path, args: &[&str], success: bool, text: &str) -> String {
    let result = cli(state, args);
    let output = String::from_utf8_lossy(&result.stdout);
    let error = String::from_utf8_lossy(&result.stderr);
    assert_eq!(
        result.status.success(),
        success,
        "{args:?}: {output}{error}"
    );
    let combined = format!("{output}{error}");
    assert!(
        combined.contains(text),
        "{args:?}: {combined:?} missing {text:?}"
    );
    combined
}

fn git(repo: &Path, args: &[&str]) -> String {
    let result = Command::new("git")
        .env_clear()
        .env("PATH", env::var_os("PATH").unwrap())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "-c",
            "user.name=Synthetic",
            "-c",
            "user.email=synthetic@example.invalid",
            "-C",
        ])
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(result.status.success(), "git {args:?}: {:?}", result.stderr);
    String::from_utf8(result.stdout).unwrap().trim().into()
}

fn commit(repo: &Path) -> String {
    git(repo, &["add", "--all"]);
    git(repo, &["commit", "-qm", "Synthetic routine snapshot"]);
    git(repo, &["rev-parse", "HEAD"])
}

fn repo(root: &Path, side: &str) -> (PathBuf, String) {
    let repo = root.join(side).join("same");
    fs::create_dir_all(repo.join("routines")).unwrap();
    git(&repo, &["init", "-qb", "main"]);
    fs::write(repo.join("routines/journal.md"), BODY).unwrap();
    let revision = commit(&repo);
    (repo, revision)
}

#[test]
fn backup_before_launch_restores_only_to_quarantine() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let state = root.path().join("state");
    let backup_dir = root.path().join("backup");
    let restored = root.path().join("restored");
    for directory in [&backup_dir, &restored] {
        fs::create_dir(directory).unwrap();
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let backup_path = backup_dir.join("snapshot.sqlite");
    let backup = backup_path.to_str().unwrap();
    let (repo, revision) = repo(root.path(), "original");
    let worker = fake(&state);
    expect(
        &state,
        &["deploy", "left", repo.to_str().unwrap()],
        true,
        &revision,
    );
    expect(
        &state,
        &["maintenance", "backup", backup],
        false,
        "already owns",
    );
    expect(&state, &["maintenance", "pause"], true, "paused durably");
    expect(&state, &["run", "left:journal"], false, "paused");
    drop(worker);
    expect(
        &state,
        &["maintenance", "backup", backup],
        true,
        "standalone SQLite backup",
    );
    assert_eq!(
        fs::metadata(&backup_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let original_backup = fs::read(&backup_path).unwrap();
    let agent = ["launch-agent", "org.example.synthetic"];
    expect(&state, &agent, true, "<plist");
    let log_path = state.join("launchd.stderr.log");
    let log = fs::OpenOptions::new().write(true).open(&log_path).unwrap();
    log.set_times(fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH))
        .unwrap();
    drop(log);
    let unrelated = state.join("synthetic-session.jsonl");
    fs::write(&unrelated, "not managed by retention").unwrap();
    expect(
        &state,
        &["maintenance", "cleanup"],
        true,
        "1 launchd stderr files",
    );
    assert!(log_path.is_file());
    expect(
        &state,
        &["maintenance", "cleanup", "--apply"],
        true,
        "1 launchd stderr files",
    );
    assert!(!log_path.exists());
    expect(&state, &agent, true, "<plist");
    assert_eq!(fs::metadata(&log_path).unwrap().mode() & 0o777, 0o600);
    assert!(unrelated.is_file());
    expect(
        &state,
        &["maintenance", "backup", backup],
        false,
        "without overwriting",
    );
    assert_eq!(fs::read(&backup_path).unwrap(), original_backup);
    assert_eq!(fs::read_dir(&backup_dir).unwrap().count(), 1);

    let database = state.join("routines.db");
    rusqlite::Connection::open(&database)
        .unwrap()
        .execute_batch("DROP TABLE maintenance; PRAGMA user_version=5;")
        .unwrap();
    let pre_upgrade = fs::read(&database).unwrap();
    let legacy_backup = backup_dir.join("legacy.sqlite");
    expect(
        &state,
        &["maintenance", "backup", legacy_backup.to_str().unwrap()],
        true,
        "standalone SQLite backup",
    );
    assert_eq!(fs::read(&database).unwrap(), pre_upgrade);
    let worker = fake(&state);
    expect(&state, &["status"], true, "Ledger mode: paused");
    expect(&state, &["run", "left:journal"], false, "paused");
    drop(worker);
    expect(&state, &["maintenance", "resume"], true, "unpaused");
    expect(
        &state,
        &["maintenance", "pause", "--offline"],
        true,
        "paused durably",
    );
    expect(
        &state,
        &["maintenance", "inspect"],
        true,
        "Ledger mode: paused",
    );
    expect(&state, &["maintenance", "resume"], true, "unpaused");
    let worker = fake(&state);
    expect(&state, &["run", "left:journal"], true, "Execution 1");
    drop(worker);

    expect(
        &state,
        &["maintenance", "restore", backup],
        false,
        "fresh private state",
    );
    expect(
        &restored,
        &["maintenance", "restore", backup],
        true,
        "in quarantine",
    );
    expect(&restored, &["maintenance", "inspect"], true, &revision);
    expect(
        &restored,
        &["maintenance", "inspect"],
        true,
        "No active, waiting or unresolved",
    );
    expect(
        &restored,
        &["maintenance", "resume"],
        false,
        "original ledger paused",
    );
    let quarantined = Daemon::open(&restored).unwrap().run(Fake {
        state: restored.clone(),
    });
    assert!(quarantined.unwrap_err().to_string().contains("quarantined"));
    assert!(!restored.join("control.sock").exists());
    assert!(!restored.join("synthetic-dispatches").exists());

    let worker = fake(&state);
    expect(
        &state,
        &["logs", "1"],
        true,
        "restart: launch remains unconfirmed",
    );
    expect(
        &state,
        &["run", "left:journal"],
        false,
        "Blocked by execution 1",
    );
    assert_eq!(
        fs::read_to_string(state.join("synthetic-dispatches")).unwrap(),
        "left:journal 1\n"
    );
    drop(worker);
    let path = root.path().to_owned();
    root.close().unwrap();
    assert!(!path.exists());
}

#[test]
fn maintenance_refuses_backup_and_resume_while_headless_is_unsettled() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let state = root.path().join("state");
    let (repo, _) = repo(root.path(), "headless");
    fs::write(
        repo.join("routines/journal.md"),
        BODY.replace(
            "cwd = '/synthetic'",
            "cwd = '/synthetic'\ninteractive = false",
        ),
    )
    .unwrap();
    let revision = commit(&repo);
    let worker = fake(&state);
    expect(
        &state,
        &["deploy", "left", repo.to_str().unwrap()],
        true,
        &revision,
    );
    expect(&state, &["run", "left:journal"], true, "Execution 1");
    expect(&state, &["maintenance", "pause"], true, "paused durably");
    drop(worker);
    let backup = root.path().join("not-created.sqlite");
    expect(
        &state,
        &["maintenance", "backup", backup.to_str().unwrap()],
        false,
        "headless execution 1 is active or unresolved",
    );
    expect(
        &state,
        &["maintenance", "resume"],
        false,
        "headless execution 1 is active or unresolved",
    );
    assert!(!backup.exists());
}

#[test]
fn launch_agent_renders_escaped_paths_and_prepares_private_stderr() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let state = root.path().join("state & <private>");
    fs::create_dir(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
    expect(
        &state,
        &["launch-agent", "org.example.synthetic"],
        false,
        "private",
    );
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let link = root.path().join("redirected");
    symlink(&state, &link).unwrap();
    expect(
        &link,
        &["launch-agent", "org.example.synthetic"],
        false,
        "not a symlink",
    );
    expect(&state, &["launch-agent", "bad/label"], false, "reverse-DNS");
    assert_eq!(fs::read_dir(&state).unwrap().count(), 0);
    let plist = expect(
        &state,
        &["launch-agent", "org.example.synthetic"],
        true,
        "state &amp; &lt;private&gt;",
    );
    assert!(plist.contains("<string>daemon</string>"));
    assert!(plist.contains("<key>LimitLoadToSessionType</key><string>Aqua</string>"));
    assert!(plist.contains("<key>Umask</key><integer>63</integer>"));
    assert!(!plist.contains("KeepAlive"));
    let log = state.join("launchd.stderr.log");
    let metadata = fs::symlink_metadata(&log).unwrap();
    assert!(metadata.is_file());
    assert_eq!(metadata.mode() & 0o777, 0o600);
    assert_eq!(metadata.len(), 0);
    assert_eq!(fs::read_dir(&state).unwrap().count(), 1);
    let path = root.path().to_owned();
    root.close().unwrap();
    assert!(!path.exists());
}

#[test]
fn launch_agent_preserves_private_stderr_and_rejects_unsafe_entries() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let state = root.path().join("state");
    fs::create_dir(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let agent = ["launch-agent", "org.example.synthetic"];
    let log = state.join("launchd.stderr.log");
    let output = expect(&state, &agent, true, "<plist");
    fs::write(&log, "existing diagnostics").unwrap();
    let metadata = fs::metadata(&log).unwrap();
    assert_eq!(expect(&state, &agent, true, "<plist"), output);
    let after = fs::metadata(&log).unwrap();
    assert_eq!(after.ino(), metadata.ino());
    assert_eq!(after.modified().unwrap(), metadata.modified().unwrap());

    fs::set_permissions(&log, fs::Permissions::from_mode(0o644)).unwrap();
    expect(&state, &agent, false, "private owner-only");
    assert_eq!(fs::metadata(&log).unwrap().mode() & 0o777, 0o644);
    fs::set_permissions(&log, fs::Permissions::from_mode(0o600)).unwrap();
    let other = root.path().join("other");
    fs::hard_link(&log, &other).unwrap();
    expect(&state, &agent, false, "private owner-only");
    fs::remove_file(&log).unwrap();
    symlink(&other, &log).unwrap();
    expect(&state, &agent, false, "private owner-only");
    assert_eq!(fs::read_link(&log).unwrap(), other);
    assert_eq!(fs::read(&other).unwrap(), b"existing diagnostics");
}

#[test]
fn commands_isolate_deployments_and_never_replay() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let state = root.path().join("state");
    let (left, first_left) = repo(root.path(), "left");
    let (right, right_revision) = repo(root.path(), "right");
    let file = left.join("routines/journal.md");
    let local = file.to_str().unwrap();
    let a = left.to_str().unwrap();
    let b = right.to_str().unwrap();
    expect(&state, &["status"], false, "daemon unavailable");
    expect(&state, &["validate", a], true, "Validated 1 routine");
    expect(
        &state,
        &["render", local, "--at", AT],
        true,
        "Synthetic private prompt 2026-07-15T20:00:00+02:00",
    );
    assert!(!state.exists());

    let worker = fake(&state);
    assert!(
        Daemon::open(&state)
            .err()
            .unwrap()
            .to_string()
            .contains("scheduler already owns")
    );
    assert_eq!(
        fs::metadata(&state).unwrap().permissions().mode() & 0o777,
        0o700
    );
    for private in ["control.sock", "routines.db", "routines.db.scheduler-lock"] {
        assert_eq!(
            fs::metadata(state.join(private))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    let mut invalid = UnixStream::connect(state.join("control.sock")).unwrap();
    invalid
        .write_all(b"{\"command\":\"status\",\"guest\":true}\n")
        .unwrap();
    let invalid_reply: serde_json::Value = serde_json::from_reader(invalid).unwrap();
    assert_eq!(invalid_reply["ok"], false);
    assert!(
        invalid_reply["text"]
            .as_str()
            .unwrap()
            .contains("invalid control message")
    );

    fs::write(&file, "uncommitted and invalid").unwrap();
    expect(&state, &["validate", a], false, "journal.md");
    let deployment = expect(&state, &["deploy", "left", a], true, &first_left);
    assert!(deployment.contains("added: left:journal"));
    expect(&state, &["deploy", "right", b], true, &right_revision);
    expect(&state, &["deploy", "left", b], false, "alias is bound");
    expect(
        &state,
        &["deploy", "duplicate", a],
        false,
        "already registered",
    );
    expect(
        &state,
        &["deploy", "left", a],
        true,
        "added: none\nchanged: none\nremoved: none",
    );
    let before = expect(&state, &["list"], true, "left:journal");
    assert!(before.contains("next=") && before.contains("right:journal"));
    let invalid_revision = commit(&left);
    let failed = expect(&state, &["deploy", "left", a], false, &invalid_revision);
    assert!(failed.contains("routines/journal.md"));
    assert_eq!(expect(&state, &["list"], true, &first_left), before);

    expect(&state, &["run", "journal"], false, "source:name");
    expect(&state, &["run", "left:unknown"], false, "not deployed");
    expect(
        &state,
        &["run", "left:journal", "--at", "bad"],
        false,
        "--at",
    );
    expect(
        &state,
        &["run", "left:journal", "--at", AT],
        true,
        "Execution 1: accepted",
    );
    expect(
        &state,
        &["run", "left:journal"],
        false,
        "Blocked by execution 1",
    );
    expect(
        &state,
        &["run", "right:journal", "--at", AT],
        false,
        "Execution 2: launch unresolved",
    );
    assert_eq!(expect(&state, &["list"], true, "left:journal"), before);
    let history = expect(
        &state,
        &["history", "left:journal"],
        true,
        "manual-reference=2026-07-15T20:00:00+02:00",
    );
    assert!(!history.contains("right:journal") && !history.contains("Synthetic private prompt"));
    let history = expect(
        &state,
        &["history"],
        true,
        "right:journal Failed (unresolved)",
    );
    assert!(
        history.contains("claimed=")
            && history.contains("ledger-elapsed=")
            && history.contains("left:journal Starting")
    );
    expect(
        &state,
        &["status"],
        true,
        "right:journal Failed (unresolved)",
    );
    expect(&state, &["logs", "1"], true, "synthetic-terminal");
    expect(&state, &["logs", "999"], false, "execution not found");
    expect(&state, &["open", "999"], false, "execution not found");
    expect(
        &state,
        &["open", "2"],
        false,
        "no existing Desktop terminal",
    );
    assert!(!state.join("synthetic-focused").exists());
    expect(
        &state,
        &["open", "1"],
        true,
        "focused existing Desktop terminal",
    );
    assert_eq!(
        fs::read_to_string(state.join("synthetic-focused")).unwrap(),
        "1"
    );
    fs::write(state.join("synthetic-closed"), "").unwrap();
    expect(&state, &["open", "1"], false, "original terminal is closed");
    expect(
        &state,
        &["resolve", "1", "--confirm-absent"],
        false,
        "not an inactive unresolved",
    );
    expect(&state, &["cancel", "2"], false, "stop unconfirmed");
    expect(
        &state,
        &["resolve", "2"],
        false,
        "independent owner verification required",
    );
    expect(
        &state,
        &["resolve", "2", "--confirm-absent"],
        true,
        "nothing rerun",
    );
    let audit = expect(&state, &["logs", "2"], true, "resolved \"uid:");
    assert!(audit.contains("owner confirmed independent verification"));
    assert!(!audit.contains("Synthetic private prompt"));
    expect(
        &state,
        &["resolve", "2", "--confirm-absent"],
        false,
        "not an inactive unresolved",
    );

    fs::remove_file(&file).unwrap();
    fs::write(left.join("routines/replacement.md"), BODY).unwrap();
    commit(&left);
    expect(
        &state,
        &["deploy", "left", a],
        false,
        "execution 1 is active or unresolved",
    );
    assert_eq!(expect(&state, &["list"], true, &first_left), before);
    expect(&state, &["cancel", "1"], true, "cancellation confirmed");
    expect(
        &state,
        &["cancel", "1"],
        true,
        "already finished (Cancelled)",
    );
    fs::write(&file, format!("{BODY}Changed fixture\n")).unwrap();
    let second_left = commit(&left);
    let changed = expect(&state, &["deploy", "left", a], true, &second_left);
    assert!(
        changed.contains("changed: left:journal") && changed.contains("added: left:replacement")
    );
    fs::remove_file(left.join("routines/replacement.md")).unwrap();
    let final_left = commit(&left);
    expect(
        &state,
        &["deploy", "left", a],
        true,
        "removed: left:replacement",
    );
    assert!(expect(&state, &["list"], true, &right_revision).contains(&final_left));
    expect(
        &state,
        &["run", "left:journal"],
        true,
        "Execution 3: accepted",
    );
    let dispatches = state.join("synthetic-dispatches");
    assert_eq!(
        fs::read_to_string(&dispatches).unwrap(),
        "left:journal 1\nright:journal 2\nleft:journal 3\n"
    );

    drop(worker);
    fs::remove_dir_all(&left).unwrap();
    fs::remove_dir_all(&right).unwrap();
    expect(&state, &["list"], false, "daemon unavailable");
    let _worker = fake(&state);
    let restarted = expect(&state, &["list"], true, &final_left);
    assert!(restarted.contains(&right_revision));
    expect(
        &state,
        &["status"],
        true,
        "left:journal Failed (unresolved)",
    );
    expect(
        &state,
        &["run", "left:journal"],
        false,
        "Blocked by execution 3",
    );
    assert_eq!(fs::read_to_string(dispatches).unwrap().lines().count(), 3);
}

#[cfg(target_os = "macos")]
#[test]
fn daemon_command_starts_without_touching_live_adapters() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let state = root.path().canonicalize().unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    expect(&state, &["daemon"], false, "private runner.json");
    // The pinned basename passes initialization but must not be executed.
    let stub = state.join("pivm");
    fs::write(&stub, "#!/bin/sh\ntouch \"$0.was-run\"\nexit 1\n").unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o700)).unwrap();
    let config = state.join("runner.json");
    fs::write(
        &config,
        serde_json::json!({
            "desktop_bundle": state.join("Missing.app"),
            "core_socket": state.join("missing.sock"),
            "pivm": stub,
            "scopes": {},
        })
        .to_string(),
    )
    .unwrap();
    expect(
        &state,
        &["daemon"],
        false,
        "private owner-only regular file",
    );
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let _worker = start(
        Command::new(env!("CARGO_BIN_EXE_pi-routines")).arg("daemon"),
        &state,
    );
    expect(&state, &["daemon"], false, "scheduler already owns");
    expect(&state, &["list"], true, "No deployed routines");
    assert!(!state.join("pivm.was-run").exists());
}
