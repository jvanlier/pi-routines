# CLI and operations

Target interface, not a working release. The scheduler repository contains no live routines. A **source** is a user-chosen alias for one local Git repository containing `routines/*.md`. No global configuration file or automatic repository discovery is required.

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

| Command                        | Purpose                                                                       |
|--------------------------------|-------------------------------------------------------------------------------|
| `list`                         | Show deployed IDs, source revisions, schedules and next ticks                 |
| `status`                       | Show daemon health, active, waiting, unresolved and recent failed assignments |
| `validate PATH`                | Check local routine files offline; report problems and exit nonzero           |
| `render FILE [--at TIME]`      | Preview a local Markdown file offline without launching                       |
| `deploy SOURCE PATH`           | Activate one committed source as described above                              |
| `run home:journal [--at TIME]` | Start one deployed assignment and return its execution ID                     |
| `history [home:journal]`       | Compare scheduled and actual times, outcomes, skips and durations             |
| `logs 142`                     | Show sanitized events and references, not transcripts                         |
| `open 142`                     | Focus an existing Herdr terminal only                                         |
| `cancel 142`                   | Interrupt and distinguish confirmed from unresolved stops                     |
| `resolve 142`                  | Audit and clear an inactive unresolved assignment, never rerun it             |
| `daemon`                       | Run in the foreground under launchd or for diagnosis                          |

## Operation and resources

Use a user LaunchAgent in the logged-in GUI session. Verify executable paths, environment, notification permissions, Desktop availability and PiVM startup under launchd. Do not wake the Mac. For missing runs check source revision, activation, timezone, staleness and overlap. Inspect session evidence before resolving or retrying anything. See [recovery](lifecycle.md).

Target one idle scheduler process, under 25 MB memory and under 0.1% average idle CPU, no idle network traffic or periodic parsing loop. Measure RSS and physical footprint, wakeups, startup, idle and simultaneous starts after wake separately from retained Herdr tabs and VMs. Do not shut down shared VMs automatically.

Keep operational logs 30 days and history 90 days. Dry-run cleanup first. Never purge active assignments, unresolved evidence, deployed snapshots, necessary checkpoints or pending reminders. Before schema changes inhibit new launches, ensure no headless work remains, stop the daemon and take a consistent SQLite backup. Test restoration. Reconcile surviving sessions and launches newer than restored state before scheduling resumes.
