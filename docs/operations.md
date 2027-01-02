# CLI and operations

The scheduler repository contains no live routines. A **source** is a user-chosen alias for one local Git repository containing `routines/*.md`. The daemon does not discover repositories or read a list of sources from its host runner configuration.

## Independent deployments

```sh
pi-routines validate ~/projects/home-routines/main
pi-routines render ~/projects/home-routines/main/routines/journal.md --at 2026-07-15T20:00
pi-routines deploy home ~/projects/home-routines/main
pi-routines deploy studio ~/projects/studio-routines/main
pi-routines list
pi-routines run home:journal --at 2026-07-15T20:00
pi-routines history studio:journal
```

1. `deploy SOURCE PATH` accepts a local Git checkout, including a linked worktree. Use the explicit alias, never the directory basename. Two repositories may have identical directory names. Resolve the canonical Git common directory and pin the local `refs/heads/main` commit. No pull, implicit branch switching or checkout changes. Review and update the local branch first.
2. Read only regular `routines/*.md` blobs from that commit, not the index or working tree. Reject symlinks, invalid definitions, duplicate IDs and an absent routines directory. Report the source, revision and failing file. An invalid or inaccessible source cannot disable the last good deployment or affect other sources.
3. Validate the whole source before applying it. In one SQLite transaction replace only that alias's snapshot and update its schedule checkpoints. Persist source identity and commit. Reject accidental alias reuse for another repository or registering one repository twice. A repeat deployment of the same commit is a no-op. Serialize competing deployments of the same source.
4. Report added, changed and removed IDs. Recompute affected deadlines immediately. Removing a routine stops future scheduling; reject removal or rename of an active or unresolved ID until settled. Changes to an existing ID do not mutate its running assignment. A rename creates a new ID.
5. Normal scheduling uses deployed snapshots, not the local repositories. Restart without either checkout mounted must preserve both schedules. A missing configured execution `cwd` is a launch failure, never permission to use another directory. No credentials, paths or templates are copied into another source repo.

## CLI reference

All commands use `pi-routines`. Always qualify routine IDs, even when only one source is deployed. Numeric execution IDs are unique across the daemon.

| Command                          | Purpose                                                                         |
|----------------------------------|---------------------------------------------------------------------------------|
| `list`                           | Show deployed IDs, source revisions, schedules and next ticks                   |
| `status`                         | Show daemon health, active, waiting, unresolved and recent failed assignments   |
| `validate PATH`                  | Check local routine files offline; report problems and exit nonzero             |
| `render FILE [--at TIME]`        | Preview a local Markdown file offline without launching                         |
| `deploy SOURCE PATH`             | Activate one committed source as described above                                |
| `run home:journal [--at TIME]`   | Start one deployed assignment and return its execution ID                       |
| `history [home:journal]`         | Compare scheduled and actual times, outcomes, skips and durations               |
| `logs 142`                       | Show sanitized events and references, not transcripts                           |
| `open 142`                       | Focus an existing Herdr terminal only                                           |
| `cancel 142`                     | Interrupt and distinguish confirmed from unresolved stops                       |
| `resolve 142 [--confirm-absent]` | Audit and clear an inactive unresolved assignment, never rerun it               |
| `daemon`                         | Run in the foreground under launchd or for diagnosis                            |
| `launch-agent LABEL`             | Prepare private stderr and print a user LaunchAgent plist; do not register it   |
| `maintenance pause [--offline]`  | Durably inhibit new launches and deploys; `--offline` requires a stopped daemon |
| `maintenance inspect`            | Inspect a stopped original or restored ledger                                   |
| `maintenance cleanup [--apply]`  | Preview or apply retention to a paused, stopped original ledger                 |
| `maintenance backup FILE`        | Back up a paused, stopped original ledger with no unsettled headless work       |
| `maintenance restore FILE`       | Verify and migrate a backup into fresh quarantined state                        |
| `maintenance resume`             | Unpause the stopped original ledger; does not start the daemon                  |

`validate` checks a local `.md` file or the working copy's `routines/` directory under the given checkout root. `render` also works offline and prints the prompt; treat its output as sensitive. `launch-agent` and all maintenance commands except plain `maintenance pause` work offline. The other control commands require the daemon. `history` shows the latest 100 matching assignments, including skips; `logs` shows the last 200 sanitized events and references, never transcript contents. Timestamps use the assignment timezone. Working and waiting spans are elapsed between durable transitions, not CPU time; a span without a trustworthy closing transition is unknown.

`run` reports the new execution ID when the launcher accepts the handoff; acceptance does not confirm that Pi received the prompt. `cancel` can confirm a stop, report it as pending, or report unresolved evidence. Inspect `status`, `history` and `logs` before taking further action. If a reply is lost, the action may already have taken effect; do not retry blindly. `resolve` refuses live assignments. Use `--confirm-absent` only after independently checking that the original assignment is inactive when the daemon's probe is inconclusive. The daemon records the local peer UID, timestamp and attestation. Resolution only clears exclusion; it does not rerun or reschedule the assignment.

## Foreground daemon setup

On macOS, `pi-routines daemon` uses the absolute `PI_ROUTINES_STATE_DIR` when set, otherwise `~/.local/share/pi-routines`. Use the same state directory for the daemon and CLI. Create it with mode `0700`. Keep it and its backups entirely outside all guest mounts, including any workspace or home directory mounted by PiVM. The daemon holds an exclusive ledger lock and listens on an owner-only Unix socket in this directory; there is no HTTP or guest control endpoint. Choose a short enough path for a Unix socket on macOS.

Create an owner-only (`0600`) `runner.json` in the state directory. It contains absolute `desktop_bundle` (the `.app` bundle), `core_socket` (the already-running profile's Core socket) and `pivm` paths, plus a `scopes` object. The object keys are exact, canonical host execution directories. Each value is one [`GuestScope`](../src/interactive/runner.rs):

- `workspace`, `mount_covers`, `session_root`: canonical host workspace, every host path shared with the guest (or a canonical ancestor of each mount), and the host session subtree.
- `guest_workspace`, `guest_session_root`, `guest_mounts`, `excluded_handoff_mount`: corresponding guest paths, the required guest mountpoints, and the path that must not be mounted for no-handoffs mode.
- `limactl`, `lima_home`, `instance`: the executable, Lima state directory and exact instance used by that setup.
- `git_common`: canonical Git common directory for same-repository worktree moves, or `null` when not applicable. Set `repository_trust_scope_verified` to `false`; this CLI does not grant unattended repository trust.

Verify the effective PiVM mount plan and instance before writing this file or changing an installed runner. The daemon does not infer a mount plan, start Desktop for `open`, or fall back to another working directory or mode. An empty scope map permits inspection and deployment but cannot start assignments; do not run it against a deployed ledger as a dry run, because eligible ticks can still be consumed. No service is registered by the CLI.

## Opt-in LaunchAgent

1. Build with the pinned Rust toolchain (`cargo build --release --locked --offline` with the locked crates cached). Copy the executable to a stable, owner-controlled absolute path outside guest mounts. Do not point the plist or the Desktop wrapper at an ephemeral checkout or build directory. Export an absolute `PI_ROUTINES_STATE_DIR` and set up `runner.json` as above. Keep the executable, state, plist, logs and backups outside every effective guest mount. The runner checks state against configured scopes, not against mounts omitted from the plan.
2. In the logged-in account, set `BIN` to the installed absolute executable path, `LABEL` to a unique reverse-DNS label, and `PLIST` to a new absolute file path in a private directory **outside** `~/Library/LaunchAgents`. Render and lint without registering anything:

   ```sh
   (umask 077; set -C; "$BIN" launch-agent "$LABEL" > "$PLIST")
   plutil -lint "$PLIST"
   ```

   Inspect the plist privately. It selects the Aqua session, uses literal paths (no shell expansion), sets `HOME` to the generating account's home, uses the state directory as its working directory and pins a system-only `PATH`. It starts on explicit bootstrap (`RunAtLoad`), but neither installs a login item nor enables `KeepAlive`. launchd does not read your shell profiles; configure native tool paths explicitly in `runner.json` and verify their launchd environment.

   `launch-agent` creates `launchd.stderr.log` at `0600` if absent: launchd can create it at `0644` before applying `Umask`. The command does not touch an existing private log. It rejects symlinks, hard links, non-regular files, foreign ownership and modes other than `0600`. If upgrading from a version that left `0644`, stop the job and preserve the log privately; change its mode only after verifying it is your own single-link regular file, or move the verified file aside to a private archive. Use owner-controlled paths without ACLs granting other users access. Do not copy diagnostics, the plist or the runner plan into a public report.
3. **Live steps: only with separate owner authorization**, in that account's logged-in GUI session and with disposable state until qualified. Confirm the label is not already registered before bootstrapping. Do not use `sudo`, `launchctl enable`, a system domain or automatic login startup.

   ```sh
   domain="gui/$(id -u)"
   if "$BIN" launch-agent "$LABEL" | cmp -s "$PLIST" -; then
       launchctl bootstrap "$domain" "$PLIST" &&
           launchctl print "$domain/$LABEL" &&
           stat -f '%Sp %l %Su' "$PI_ROUTINES_STATE_DIR/launchd.stderr.log" &&
           "$BIN" status &&
           "$BIN" list
   else
       printf '%s\n' 'Cannot prepare stderr or the plist no longer matches; do not bootstrap.' >&2
   fi
   ```

   Run the preparation and comparison before **every** bootstrap, including after retention deleted the log. Verify stderr is `-rw-------` with one link and owned by the account. Do not use `launchctl kickstart` (it bypasses preparation), or run cleanup concurrently with bootstrap. If the plist no longer matches, render and inspect a new one instead of bootstrapping stale paths. `status` answering over the owner-only socket means startup reconciliation has reached the control loop. Check the ledger mode, unresolved rows and intended fixture revisions before allowing any launches. A registered job or a PID alone is not readiness. If status cannot connect, check the exact label, executable and state permissions, private stderr, socket path length, HOME and GUI/Core/notification availability. For missing runs check the deployed revision, timezone, activation, staleness, overlap and `history`/`logs`. Inspect session evidence before resolving or retrying anything; see [recovery](lifecycle.md).
4. Before stopping, pause and verify headless work as below. Then `launchctl bootout "$domain/$LABEL"` for the exact authorized job. Verify the label is no longer registered and the CLI no longer connects; a stale socket can remain after a forced stop and is replaced on a successful restart. For a foreground daemon use its own terminal to stop it. Do not stop shared VMs, close retained Pi tabs or kill other jobs as part of this procedure.

## Maintenance and recovery

1. `pi-routines maintenance pause`, then `pi-routines status`. The acknowledgement covers new manual and scheduled claims and deploys, not an already claimed handoff. The pause survives restart and does not advance due ticks. If the daemon is already stopped and the ledger uses the current schema, use `maintenance pause --offline` instead of starting it just to pause. Let headless assignments drain or use `cancel` and confirm absence independently in the exact PiVM instance. Do not infer guest termination from a missing host process. Resolve unresolved headless executions only with evidence, then boot out the exact LaunchAgent label (or stop a foreground daemon). Offline commands take the same exclusive ledger lock as the daemon; backup and resume also reject any active or unresolved headless row. Paused startup can still observe existing work, including pending Desktop reminders.
2. Use `maintenance cleanup` to preview counts, then `maintenance cleanup --apply` if correct. Retention uses strict cutoffs: older than 30 × 24 hours for settled operational events and expired launchd stderr (file modification time); older than 90 × 24 hours for settled history (finalization time, extended by newer evidence). Execution history keeps lifecycle transitions and resolution audits for as long as the row remains. Cleanup preserves active and unresolved assignments, incomplete outcome disarms, deployed definitions, schedule checkpoints and current wait/reminder deduplication. It does not scan or remove guest journals, Pi sessions, unrelated files or backups. The SQLite deletion does not securely erase old pages or copies. Archive stderr privately first if it is needed for an investigation.
3. Take `maintenance backup /absolute/private-backup-dir/snapshot.sqlite` before applying schema changes. Use the already-installed maintenance-capable binary. For the schema-5 daemon (which has no pause), coordinate shutdown and unload the job, verify no headless work survives, then run `maintenance backup` with the new binary **without** starting the new daemon. It can back up a stopped schema-5 ledger without migrating it. The first startup that upgrades a pre-pause ledger enters paused mode before dispatch. The backup directory must already be private and separate from state. Backup writes a standalone, consistent snapshot without replacing anything; do not copy a live `routines.db` or ignore sidecars. The backup contains deployed templates, path mappings and evidence, not `runner.json`, guest journals or transcripts. After an interrupted backup or restore, treat `.snapshot-*` files as incomplete staging artifacts. With maintenance stopped, inspect the exact artifact privately and remove only that abandoned staging name; never use a wildcard or assume a final link is usable until a restore check passes.
4. With the new binary and `PI_ROUTINES_STATE_DIR` pointing at a **fresh** private directory, run `maintenance restore /absolute/private-backup-dir/snapshot.sqlite` and `maintenance inspect`. Restore runs migrations on the staged copy and checks integrity and foreign keys before publication. Compare revisions and unsettled rows against the original's `maintenance inspect` and review any newer launches with the original ledger and actual session/guest evidence. Restored state is quarantined: it cannot launch, rearm old bindings, replay notifications or be resumed, even if an old backup was taken before newer launches. Never copy it over the original database or strip quarantine. If the original is missing or unusable, keep launches off; there is no automatic production cutover from a stale or unproven timeline. Preserve both ledgers and reconcile missing claims, checkpoints, and surviving sessions with the owner before establishing new active state.
5. For a verified upgrade, keep the same authoritative original ledger. Start the new binary against it while still paused to apply migrations and reconcile; inspect the original assignments, including any started after the tested backup. If ready, stop it again, run `maintenance resume` against the original, then start it explicitly, using prepare, compare and bootstrap above for a LaunchAgent. Startup still reconciles before scheduling. Skipped maintenance time follows the ordinary freshness and overlap rules, not a bulk backfill. If the upgrade fails, keep scheduling paused and preserve the original and backup; do not downgrade a migrated schema by replacing its binary, or roll back the ledger without accounting for all intervening work.

## Verification and remaining live gates

Offline coverage: the controlled-clock scheduler verifies a changed deadline replaces the live wait immediately after successful deploy and a rejected commit leaves the old revision and deadline intact. Synthetic CLI tests check private paths and plist rendering, pause/restart and a due tick on the first upgrade, backup made before a later launch, quarantined restore, reconciliation from the newer original without resubmission, and exact fixture directory removal. SQLite tests exercise an older schema, strict retention boundaries and preservation of protected evidence. These checks do not qualify launchd, notification delivery or sleep/wake.

### Coordinated sleep/wake check (not run)

Arrange a new, owner-authorized window with the operator present. Do not arm a fixture before that window or leave one running afterward. Use the stock bootstrap above with a unique disposable label and private temporary root short enough for the control socket. Use an empty scope map, an inert PiVM path and a synthetic routine with a deliberately missing `cwd`. Do not enable startup, reboot or log out.

1. Deploy one date-specific UTC fixture tick about two minutes ahead, with `max_lateness = "2m"`. Record the exact tick, revision, root, label and daemon PID. Confirm readiness and empty history. Tell the operator the UTC tick and exact `launchctl bootout "$domain/$LABEL"` abort command. Run a foreground supervisor with an absolute cleanup deadline of tick plus 150 seconds.
2. Only the operator puts the Mac to sleep before the tick and wakes it 15–30 seconds after the tick. Do not query or signal the scheduler during the observation window. Check the power log for sleep across the tick and a full wake (not DarkWake). After 65 seconds from full wake, inspect durable evidence: require one fresh claim for that exact tick within 60 seconds of full wake, no prior DarkWake claim, no external dispatch and no duplicate after one supervised restart. Report the tick, full-wake and claim times and latency. Unclear power timestamps or a wake past freshness do not pass.
3. On completion, abort or timeout, pause if responsive, boot out only the recorded label, verify its PID and socket listener are gone, and remove only the recorded disposable root and verified fixture-owned artifacts. Leave Pi sessions, shared VMs and private configuration untouched.

Other live gates are actual PiVM/Desktop readiness from launchd and visible notification delivery and sender authorization. Run those separately with isolated fixtures and explicit authorization.

**Not measured in this change:** on an authorized Mac, measure the release daemon by PID without running PiVM work during the baseline. Record the cold and warm time from explicit start to a successful `status`, RSS and physical footprint, CPU time delta divided by elapsed sample time, wakeup count/rate and idle network activity over a stated window covering several 60-second guards. Compare against one idle scheduler process, under 25 MB memory, under 0.1% average idle CPU, no idle network traffic and no periodic parse loop. Report startup and wakeups separately (no numeric design limits), then measure simultaneous starts after wake separately from retained Herdr tabs and VMs. Do not substitute estimates or synthetic timings for live measurements.
