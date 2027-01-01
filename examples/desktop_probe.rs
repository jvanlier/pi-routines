//! Opt-in P9 fixture driver. Do not pass real routines or checkouts.

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() -> anyhow::Result<()> {
    mac::run()
}

#[cfg(target_os = "macos")]
mod mac {
    use anyhow::{Context, Result, ensure};
    use chrono::DateTime;
    use pi_routines::{
        definition::{RoutineId, validate_file},
        interactive::{
            PendingLaunch,
            desktop::{Allocation, Desktop},
            preflight,
            wrapper::{self, FixtureRecipe, Rendezvous},
        },
        render::prepare_manual,
        scheduler::Launch,
        store::{
            self, Claim, EventKind, Evidence, Status, Store, Trigger,
            outcomes::{Applied, Channel, Observation, Signal},
        },
    };
    use serde::Deserialize;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::{
        env, fs,
        path::{Path, PathBuf},
        thread,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    struct Assignment {
        id: i64,
        pending: PendingLaunch,
        rendezvous: Option<Rendezvous>,
        allocation: Allocation,
        channel: Channel,
        observer: PathBuf,
        goal: PathBuf,
        frame: u32,
        sequence: i64,
        session: Option<String>,
        file: Option<PathBuf>,
        pid: Option<u32>,
        move_requested: bool,
        attached: bool,
        initial: u32,
        continuation: u32,
        moved: bool,
        done: bool,
    }

    #[derive(Deserialize)]
    struct Frame {
        sequence: u32,
        execution: i64,
        pid: u32,
        session: String,
        file: PathBuf,
        cwd: PathBuf,
        kind: String,
        reason: Option<String>,
        previous: Option<PathBuf>,
        parent: Option<PathBuf>,
        turn: Option<u32>,
        clean: Option<bool>,
        moving: Option<bool>,
    }

    pub fn run() -> Result<()> {
        let args: Vec<_> = env::args().skip(1).collect();
        if let [mode, reference] = args.as_slice() {
            ensure!(mode == wrapper::MODE, "unexpected wrapper command");
            // Avoid debug-printing any host/guest launch data from the wrapper.
            return wrapper::run(reference)
                .map_err(|_| anyhow::anyhow!("desktop probe wrapper denied or failed"));
        }
        let [
            fixture,
            ledger,
            app,
            core_socket,
            pivm,
            worktree_extension,
            sessions,
            space,
        ] = args.as_slice()
        else {
            anyhow::bail!(
                "usage: desktop_probe DISPOSABLE_FIXTURE PRIVATE_LEDGER HERDR_APP CORE_SOCKET PIVM MOVE_EXTENSION DISPOSABLE_SESSION_ROOT SPACE_NAME"
            );
        };
        let fixture = Path::new(fixture).canonicalize()?;
        let suffix = fixture
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("pi-routines-desktop."))
            .context("expected prepare.sh fixture")?;
        let ledger = Path::new(ledger).canonicalize()?;
        ensure!(
            fixture.parent() == Some(Path::new("/private/tmp"))
                && !ledger.starts_with(&fixture)
                && space == &format!("routines-{suffix}"),
            "fixture or host ledger is out of scope"
        );
        let cwd = fixture.join("main");
        ensure!(
            fs::read_to_string(cwd.join("README.md"))?
                .starts_with(&format!("Synthetic Desktop fixture {suffix}.")),
            "invalid synthetic marker"
        );
        let pivm = Path::new(pivm).canonicalize()?;
        let worktree_extension = Path::new(worktree_extension).canonicalize()?;
        let sessions = Path::new(sessions);
        ensure!(
            sessions.is_absolute() && sessions.ends_with("agent/sessions"),
            "expected exact disposable PiVM session scope"
        );
        let state = ledger.join("probe.sqlite");
        // Never allow rerunning against the same probe ledger.
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&state)?;
        let mut store = Store::open(&state)?;
        let app = Path::new(app).canonicalize()?;
        let bundle = app
            .ancestors()
            .nth(3)
            .context("expected Herdr app bundle")?;
        let mut desktop = Desktop::ready(&app, Path::new(core_socket), bundle)?;
        let mut assignments = Vec::new();
        for branch in ["move-a", "move-b"] {
            let goal = fixture.join(branch).canonicalize()?;
            ensure!(goal == fixture.join(branch), "move target changed");
            let text = format!(
                "--synthetic {suffix}-{branch}\nLiteral \"quotes\" and $HOME.\nIf working in the fixture's main checkout, call only move_to_worktree with worktree {branch}.\nAfter the Pi-owned move to {branch}, call routine_result with success and a short synthetic summary. For {branch} only, if it is move-b, first ask me red or blue and call routine_result needs_attention; after my answer call routine_result success. Do not use any other tools."
            );
            // Store only the fixture definition; prompts in this test are not
            // read from user sources or printed by the coordinator.
            let body = format!(
                "+++\nschedule = '0 9 * * *'\ncwd = '{}'\nspace = '{}'\n+++\n{text}",
                cwd.display(),
                space
            );
            let file = ledger.join(format!("{branch}.md"));
            fs::write(&file, &body)?;
            let definition = validate_file(&file)?;
            let check = preflight(&definition, None, env::var_os("PI_ENABLE").as_deref())?;
            let prompt = prepare_manual(
                &definition,
                DateTime::from_timestamp(now(), 0).unwrap(),
                None,
            )?;
            let source = store::RoutineId {
                source: branch,
                name: "handoff",
            };
            store.deploy(
                store::Snapshot {
                    alias: branch,
                    repository: &goal,
                    revision: "synthetic",
                    routines: &[store::Definition {
                        name: source.name.into(),
                        schedule: definition.schedule.to_string(),
                        timezone: definition.timezone.name().into(),
                        body,
                    }],
                },
                now(),
            )?;
            let Claim::Claimed(id) = store.claim(
                source,
                1,
                Trigger::Manual {
                    reference_at: now(),
                },
                now(),
            )?
            else {
                anyhow::bail!("probe assignment already exists");
            };
            let digest = format!("{:x}", Sha256::digest(prompt.prompt.as_bytes()));
            ensure!(
                store.authorize_launch(id, &format!("sha256:{digest}"), now())?,
                "probe intent not committed"
            );
            let channel = store.arm_outcomes(id, &fixture)?;
            let observer = fixture.join(format!("observer-{branch}"));
            fs::create_dir(&observer)?;
            let script = observer.join("observe.ts");
            let loader = serde_json::to_string(&channel.extension())?;
            fs::write(
                &script,
                format!(
                    "import outcomes from {loader};\n{}",
                    include_str!("../experiments/desktop/observe.ts")
                ),
            )?;
            fs::write(
                observer.join("scope.json"),
                json!({"execution": id,"digest":digest}).to_string(),
            )?;
            let pending = PendingLaunch::new(&Launch {
                execution: id,
                id: &RoutineId::new(source.source, source.name)?,
                definition: &definition,
                prompt: &prompt,
            })?;
            let home = PathBuf::from(env::var_os("HOME").context("fixture home unavailable")?);
            let rendezvous = Rendezvous::fixture(
                &pending,
                &[fixture.clone(), home],
                FixtureRecipe {
                    cwd: cwd.clone(),
                    pivm: pivm.clone(),
                    extensions: vec![observer.join("observe.ts"), worktree_extension.clone()],
                    selectors: check.selectors().clone(),
                },
            )?;
            let argv = rendezvous.argv(&pending)?;
            let allocation = desktop.allocate(
                check.space(),
                &format!("{branch}:handoff #{id}"),
                check.cwd(),
                &argv,
            )?;
            fs::write(ledger.join(format!("{branch}.tab.json")), json!({"space":allocation.space,"tab":allocation.tab,"terminal":allocation.terminal}).to_string())?;
            assignments.push(Assignment {
                id,
                pending,
                rendezvous: Some(rendezvous),
                allocation,
                channel,
                observer,
                goal,
                frame: 1,
                sequence: 1,
                session: None,
                file: None,
                pid: None,
                move_requested: false,
                attached: false,
                initial: 0,
                continuation: 0,
                moved: false,
                done: false,
            });
        }
        for work in &mut assignments {
            let rendezvous = work.rendezvous.take().context("missing fresh rendezvous")?;
            let argv = rendezvous.argv(&work.pending)?;
            let terminal = desktop.terminal(&work.allocation.terminal)?;
            ensure!(
                terminal.matches_wrapper(&cwd, &argv),
                "Core wrapper does not match allocation"
            );
            let kept_off = desktop.disable_recovery(&work.allocation.terminal)?;
            ensure!(
                kept_off.created_ms == terminal.created_ms && kept_off.pid == terminal.pid,
                "terminal changed while disabling recovery"
            );
            store.record(
                work.id,
                Evidence {
                    sequence: 1,
                    turn: None,
                    at: now(),
                    kind: EventKind::Terminal(&terminal.address),
                    detail: "verified scoped Desktop allocation",
                },
            )?;
            store.record(
                work.id,
                Evidence {
                    sequence: 2,
                    turn: None,
                    at: now(),
                    kind: EventKind::Process(&format!(
                        "core-leader:{}:{}",
                        terminal.pid, terminal.created_ms
                    )),
                    detail: "original Core terminal leader",
                },
            )?;
            rendezvous.release(&work.pending, &mut store, &desktop, &kept_off)?;
        }
        eprintln!("Two one-shot grants released; monitoring only scoped fixture records.");
        let deadline = Instant::now() + Duration::from_secs(240);
        while Instant::now() < deadline {
            for work in &mut assignments {
                while !work.done && work.read(&mut store, &cwd, sessions)? {}
            }
            if assignments.iter().all(|work| work.done) {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(25));
        }
        anyhow::bail!("fixture observation timed out; do not retry either submission")
    }

    impl Assignment {
        fn save_session_reference(&self, store: &mut Store, file: &Path) -> Result<()> {
            let sequence = store
                .events(self.id)?
                .last()
                .map_or(1, |event| event.sequence + 1);
            let file = file.to_str().context("unsupported fixture session path")?;
            store.record(
                self.id,
                Evidence {
                    sequence,
                    turn: None,
                    at: now(),
                    kind: EventKind::Session(file),
                    detail: "scoped Pi runtime session file",
                },
            )?;
            Ok(())
        }

        fn signal(&mut self, store: &mut Store, signal: Signal) -> Result<()> {
            let applied = store.record_outcome(
                self.id,
                &self.channel,
                Observation {
                    sequence: self.sequence,
                    at: now(),
                    session: self.session.as_deref(),
                    signal,
                },
            )?;
            ensure!(
                applied == Applied::Recorded,
                "probe outcome receiver did not record event"
            );
            self.sequence += 1;
            Ok(())
        }

        fn read(&mut self, store: &mut Store, start: &Path, sessions: &Path) -> Result<bool> {
            let next = self.observer.join(format!("{}.json", self.frame));
            let metadata = match fs::symlink_metadata(&next) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(error.into()),
            };
            ensure!(
                metadata.is_file() && metadata.len() <= 4096,
                "invalid probe frame"
            );
            let bytes = fs::read(&next)?;
            if !bytes.ends_with(b"\n") {
                return Ok(false);
            }
            let frame: Frame = serde_json::from_slice(&bytes)
                .map_err(|_| anyhow::anyhow!("malformed probe frame"))?;
            ensure!(
                frame.sequence == self.frame
                    && frame.execution == self.id
                    && frame.pid > 1
                    && frame.file.starts_with(sessions)
                    && !frame
                        .file
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir)),
                "out-of-scope probe frame"
            );
            self.frame += 1;
            if frame.kind == "attach" && self.session.is_none() {
                ensure!(
                    frame.reason.as_deref() == Some("startup") && frame.cwd == start,
                    "unexpected initial runtime"
                );
                self.session = Some(frame.session);
                self.save_session_reference(store, &frame.file)?;
                self.file = Some(frame.file);
                self.pid = Some(frame.pid);
                return Ok(true);
            }
            ensure!(
                self.session.as_deref() == Some(&frame.session) && self.pid == Some(frame.pid),
                "probe runtime identity changed"
            );
            if frame.kind == "attach" {
                ensure!(
                    self.attached
                        && self.move_requested
                        && !self.moved
                        && frame.reason.as_deref() == Some("resume")
                        && frame.previous == self.file
                        && frame.parent == self.file
                        && Some(&frame.file) != self.file.as_ref()
                        && frame.cwd == self.goal,
                    "unverified worktree replacement"
                );
                self.signal(store, Signal::Handoff)?;
                self.channel = store.replace_outcomes(self.id, &self.channel)?;
                self.save_session_reference(store, &frame.file)?;
                fs::write(self.observer.join("replacement-published"), b"")?;
                self.file = Some(frame.file);
                self.attached = false;
                self.moved = true;
                eprintln!(
                    "Assignment {}: same session through runtime rebuild; replacement published",
                    self.id
                );
                return Ok(true);
            }
            ensure!(
                self.file.as_ref() == Some(&frame.file)
                    && frame.cwd == if self.moved { &self.goal } else { start },
                "stale probe file or cwd"
            );
            match frame.kind.as_str() {
                "initial-input" => {
                    self.initial += 1;
                    ensure!(self.initial == 1 && !self.moved, "duplicate initial input");
                }
                "continuation" => {
                    self.continuation += 1;
                    ensure!(
                        self.continuation == 1 && self.moved,
                        "unexpected continuation"
                    );
                }
                "other-input" => {
                    ensure!(
                        store
                            .execution(self.id)?
                            .is_some_and(|run| run.status == Status::Waiting),
                        "unexpected fixture input"
                    );
                    self.signal(store, Signal::Resume)?;
                }
                "turn-start" => {
                    if !self.attached {
                        self.signal(store, Signal::Attached)?;
                        self.attached = true;
                    }
                    self.signal(
                        store,
                        Signal::Start(frame.turn.context("missing probe turn")?),
                    )?;
                }
                "turn-end" => self.signal(
                    store,
                    Signal::End {
                        turn: frame.turn.context("missing probe turn")?,
                        clean: frame.clean == Some(true),
                    },
                )?,
                "move-requested" => {
                    ensure!(
                        !self.move_requested && !self.moved,
                        "unexpected second move"
                    );
                    self.move_requested = true;
                }
                "settled" if frame.moving == Some(true) && self.move_requested && !self.moved => {
                    ensure!(frame.clean == Some(true), "move aborted")
                }
                "settled" => {
                    self.signal(
                        store,
                        Signal::Settled {
                            clean: frame.clean == Some(true),
                        },
                    )?;
                    let status = store
                        .execution(self.id)?
                        .context("probe execution missing")?
                        .status;
                    eprintln!("Assignment {}: {status:?}", self.id);
                    ensure!(status != Status::Failed, "probe outcome failed");
                    if status == Status::Succeeded {
                        ensure!(
                            self.initial == 1 && self.continuation == 1,
                            "unproven prompt intake and continuation"
                        );
                        fs::write(self.observer.join("finished"), b"")?;
                        self.done = true;
                    }
                }
                "question" => self.signal(store, Signal::Question)?,
                "resume" => self.signal(store, Signal::Resume)?,
                _ => anyhow::bail!("unexpected probe lifecycle event"),
            }
            Ok(true)
        }
    }

    fn now() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("wall time after epoch")
            .as_secs() as i64
    }
}
