# PiVM, Pi and Herdr Desktop

## Evidence from the planning machine

- PiVM's README, `bin/pivm` and `guest/session.sh` describe per-directory Lima VMs, persistent sessions, Pi argument forwarding and TTY handling. A worktree mount may expose the repository root. `--enable web` selects Pi resources; it does not imply PiVM's distinct `--open-web` network policy.
- `lib/herdr-relay.mjs` and `~/.pi/agent/extensions/herdr-agent-state.ts` expose working, blocked and idle signals. Idle can mean a question, a handoff or an ended turn. Desktop compatibility and reliable delivery through PiVM need testing.
- `herdr-app commands` lists `space.new`, `tab.new` with space, folder, name, argv, task and focus, and `pane.focus` by pane or terminal. `hc` manages persistent terminals. Command availability is not proof of successful integration.
- `~/.pi/agent/extensions/worktree-move/README.md` describes a turn-ending `move_to_worktree` tool followed by `/wt-move`, a session copy, runtime rebuild and continuation. The session ID survives; cwd and session file change. Returning to a worktree can leave multiple files with the same ID. Trust prompts may intervene.

## Interactive launch (default)

Use Herdr Desktop, never the legacy TUI. Start Desktop if absent and wait for readiness. Resolve a local space by configured name, default `Routines`, creating it if absent. Avoid duplicate creation when two launches race. Never use an arbitrary selected or remote space. Open a fresh tab named with the qualified routine ID and occurrence without stealing focus in the configured directory.

Start PiVM through the host wrapper and deliver the rendered prompt at most once. Do not pass it in Desktop `argv` or `task`, which both exposed the payload in Core launch argv in the [original experiment](experiments/desktop.md). Test multiline text, quotes, leading dashes, long prompts, skill invocations and effective model/resource selection. Fail visibly rather than falling back from a requested but unavailable slot or resource. Never paste into an unidentified pane. Record stable terminal and session references. `open` focuses the known terminal via `pane.focus`; a closed or unknown target must never relaunch work.

### P9 status: production launch parked

The local Rust preflight resolves the authored absolute or `~/` directory to one existing UTF-8 directory, without choosing the repository root or a fallback. It also checks the configured space name. Explicit slots and nonempty resource selections other than `["none"]` are rejected until availability can be verified; empty lists and any inherited `PI_ENABLE` are rejected too. A future adapter must verify the effective PiVM launcher environment, which need not be the scheduler's. The preflight does not start Desktop, resolve a space ID, create a tab, arm Pi or authorize delivery.

The [authorized two-tab probe](experiments/desktop-wrapper.md) verified prompt-free Core launch metadata, the authenticated wrapper, independent Pi-owned moves and replacement arms, one structured wait, disarm and offline recovery denial. The route is available only in the opt-in disposable fixture driver. Its explicit approval, restricted tools and bounded observer are not authorization for deployed routines.

Before wiring production, require a trusted project and launch authorization policy that does not reuse the synthetic `--approve` grant, verify host and guest mount boundaries and effective selectors before allocation, and wire Desktop readiness and local space coordination into the scheduler without blocking its event loop. A monitor must verify supported lifecycle evidence through moves, trust pauses, cancellation and observation loss, and retain exclusion when it cannot. Lost create replies, missing references and ambiguous stops must never authorize a repeat. Do not substitute host Pi, the legacy TUI or replay via Core.

### Candidate: one-shot host wrapper

Desktop starts the same binary in a fixed internal wrapper mode with only an opaque execution reference in argv. No Desktop `task`, pane send, prompt interpolation or guest control endpoint. The coordinator keeps the rendered bytes and reference in memory only, tied to the fresh durable intent. SQLite records redemption in the same execution row, checking the intent, starting status and digest before returning any payload. A failed commit grants nothing. After commit, a lost or partial reply, failed `exec`, or restarted wrapper does not get another reply. On coordinator restart there is no pending reference to restore. Dropping it on timeout or uncertainty is safe even if no prompt reached Pi. Neither redemption nor tab allocation proves prompt intake.

The reference is visible in Core and is not authentication. The fixture authenticates the original host child using macOS Unix peer credentials, executable identity and the exact returned Core terminal leader. It disables native keep, suppresses the PiVM recovery relay and rechecks Core identity before release. It allows only a bounded reply, closes the socket before exec, and rechecks cwd. The socket and database must remain outside *all* guest mounts, including the repository parent. Share P12's eventual host control infrastructure without adding a second database, CLI, generic command endpoint or guest-facing listener.

The owner approved residual SSH and guest argv exposure for nonsecret prompts only. Keep credentials and secrets out of prompts and raw prompts out of scheduler logs. The fixture proved that Core launch argv/task remain prompt-free, not that every descendant process or recording surface is private. Recovery from a closed test terminal was simulated by calling the old wrapper reference offline; no Core shutdown or actual native loss-recovery transition was tested. Skill invocation and long-prompt behavior through this wrapper remain unverified.

### Candidate: scoped rebuild evidence and readiness

The fixture's scoped observer links a successful move tool to `session_start` with `previousSessionFile`, the same session ID and process, and the changed file and cwd. Its bounded gate waits for publication of #8's replacement binding before the continuation. `ready.json` alone carries only the session ID; it cannot establish file/cwd or lifecycle evidence. A production observer must also reject reloads, forks, unrelated resumes and stale or missing records, and must distinguish trust pauses and observed input waits without relying on an idle indicator or searching transcripts.

**Selectors, static inspection only:** PiVM stages slot configuration for the guest and forwards `PI_ENABLE` and Pi args, but the inspected CLI exposes no supported non-starting query for the effective guest slot and resource readiness. A slot config entry or resource-group name is not proof that its model/provider or resource prerequisites are available. Keep explicit slots and non-`none` groups rejected before allocation unless a versioned, scoped readiness interface proves the effective selection without launching Pi or changing network policy. Do not probe a real config or boot a VM to guess.

## Worktrunk handoff

Launch in the configured directory, including `master` or `main`. The agent's existing skill creates/selects a task worktree with `wt switch --no-cd` and invokes `move_to_worktree`. The scheduler does not create, lock, move or prune worktrees. This does not protect shared files in a shared directory.

Keep the same execution across the move. Correlate the new session file and re-establish reporting after runtime replacement. Do not mistake the intermediate settled event for success, failure or a human question. Verify actual trust prompts, two simultaneous assignments starting in one checkout, restoration and headless support. If a move cannot be followed, report uncertainty rather than replaying the prompt.

## Scheduled-only outcome reporting

The [outcome protocol](outcomes.md) implements opt-in `routine_result(status, summary)`, the mounted-file receiver, and durable lifecycle decisions. The extension is not installed or auto-discovered. A host monitor must supply independent evidence of the session, turns, questions and process lifecycle; reporting files cannot supply it. Wiring production launch, worktree moves and guest observation remains downstream work.

## Headless mode

Run non-interactive Pi through PiVM without Herdr. Require explicit success and a clean exit. Fail on a question or trust prompt rather than waiting indefinitely. Enforce the [startup and runtime limits](lifecycle.md). Do not require detachment from launchd: a daemon crash may interrupt headless work, but losing the launcher alone does not prove the guest stopped. Capture sanitized diagnostics and session references where available. Check `~/.pivm/vms/<name>/agent/sessions/` and `~/.pi/shell/pi` for safe inspection in the original VM. Verify restoration without replay before documenting it as supported.
