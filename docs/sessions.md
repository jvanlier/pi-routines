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

Preflight resolves the authored absolute or `~/` directory to one existing UTF-8 directory, without choosing the repository root or a fallback. It rejects explicit slots, empty resource lists, every non-`none` group selection, and inherited `PI_ENABLE`. The wrapper checks its own environment before connecting too; an override injected by the Core host environment cannot receive the grant. `enable = ["none"]` emits exactly one `--enable none`; omission leaves normal defaults.

`interactive::runner::run` composes the production Mac adapter with the scheduler. There is no CLI or installed service for it. The embedding must supply a trusted, current `GuestScope` for the exact canonical cwd, including the verified PiVM instance, session directory and coverage of **every** effective host mount. If installed configuration or additional mounts cannot be verified without starting a VM, reject that launch; no default mount guessing or private configuration discovery is provided. State and sockets must not overlap any guest mount. Deployment and the host control CLI remain later steps.

One bounded worker serializes space resolution and Desktop allocation on an independent connection to the same SQLite database. It tries a non-activating app open only on confirmed Desktop absence, checks command readiness and makes no retry after `space.new` or `tab.new` was attempted. Failure before that boundary is a non-start; allocation timeout or reply loss is unresolved. A handed-off manual request means accepted by the worker, not confirmed Pi intake. The separate active monitor follows scope and keeps finalized tabs open.

The [authorized two-tab probe](experiments/desktop-wrapper.md) verified the earlier fixture path: prompt-free Core launch metadata, independent Pi-owned moves and replacement arms, one structured wait, disarm and offline recovery denial. The production recipe does **not** pass `--approve` or `--no-approve`; Pi and its user decide trust. The fixture's explicit approval and restricted options do not authorize a deployed routine. Cold production readiness, the production observer through a real handoff and native trust reporting are not live-verified.

### Candidate: one-shot host wrapper

Desktop starts the same binary in a fixed internal wrapper mode with only an opaque execution reference in argv. No Desktop `task`, pane send, prompt interpolation or guest control endpoint. The coordinator keeps the rendered bytes and reference in memory only, tied to the fresh durable intent. SQLite records redemption in the same execution row, checking the intent, starting status, digest and immutable exact terminal reference before returning any payload. A failed commit grants nothing. After commit, a lost or partial reply, failed `exec`, or restarted wrapper does not get another reply. On coordinator restart there is no pending reference to restore. Dropping it on timeout or uncertainty is safe even if no prompt reached Pi. Neither redemption nor tab allocation proves prompt intake.

The reference is visible in Core and is not authentication. The coordinator authenticates the original host child using macOS Unix peer credentials, executable and process identity, the matching Core terminal leader, and kernel-reported peer cwd. It disables native keep, suppresses the PiVM recovery relay and rechecks Core identity. The frame is encoded and bounded before allocation. The accepted socket is made blocking with a bounded write timeout **before** the durable redemption. The wrapper closes the socket and rechecks cwd before exec. There is no second database, generic command endpoint or guest-facing listener.

The owner approved residual SSH and guest argv exposure for nonsecret prompts only. Keep credentials and secrets out of prompts and raw prompts out of scheduler logs. The fixture proved that Core launch argv/task remain prompt-free, not that every descendant process or recording surface is private. Recovery from a closed test terminal was simulated by calling the old wrapper reference offline; no Core shutdown or actual native loss-recovery transition was tested. Skill invocation and long-prompt behavior through this wrapper remain unverified.

### Candidate: scoped rebuild evidence and readiness

The monitor correlates a successful Pi move tool with `session_start` on the same invocation, session and guest process, linked old/new files and a registered worktree of the original pinned Git repository. The scoped observer gates initial runtime attachment so a fast first move cannot outrun host verification. At rebuild it waits for durable publication of #8's replacement arm and current file reference before the normal continuation. Both gates are bounded. An intermediate settle is not a wait. Unvalidated replacement, handoff timeout or Core/terminal loss marks the assignment unresolved without replay. The guest check uses a non-starting connection to the verified Lima instance; it does not treat the journal or a fresh transcript as process proof.

Only an actual scoped Pi native status with `blocked`, `permission`, and the exact trust-dialog marker opens a trust wait; a pre-trust hook, absence, or generic permission state does not. The persisted startup deadline is suspended during that observed wait and extended when verified Pi activity or runtime startup shows it ended. There is no approval action. If native status is missing, the runner does not infer a wait; an unverified timeout preserves exclusion. The trust transitions were verified offline, not by opening a live trust dialog.

**Selectors, static inspection only:** PiVM stages slot configuration for the guest and forwards `PI_ENABLE` and Pi args, but the inspected CLI exposes no supported non-starting query for the effective guest slot and resource readiness. A slot config entry or resource-group name is not proof that its model/provider or resource prerequisites are available. To unblock them, a versioned read-only PiVM/Pi preflight would need to bind the exact canonical cwd and effective guest configuration to the requested slot/model/provider and every requested group's readiness, with an explicit reject rather than fallback. It must not start Pi or a VM, expose credentials, or change network policy. Until then, explicit slots and non-`none` groups fail before allocation.

## Worktrunk handoff

Launch in the configured directory, including `master` or `main`. The agent's existing skill creates/selects a task worktree with `wt switch --no-cd` and invokes `move_to_worktree`. The scheduler does not create, lock, move or prune worktrees. This does not protect shared files in a shared directory.

Keep the same execution across the move. Correlate the new session file and re-establish reporting after runtime replacement. Do not mistake the intermediate settled event for success, failure or a human question. Verify actual trust prompts, two simultaneous assignments starting in one checkout, restoration and headless support. If a move cannot be followed, report uncertainty rather than replaying the prompt.

## Scheduled-only outcome reporting

The [outcome protocol](outcomes.md) implements opt-in `routine_result(status, summary)`, the mounted-file receiver, and durable lifecycle decisions. The extension is not installed or auto-discovered. The scoped interactive monitor supplies independently correlated identity and lifecycle; a result journal alone does not. The normal Desktop run leaves a completed tab open and disarmed. Headless launch and broader cancellation/reconciliation remain downstream.

## Headless mode

Run non-interactive Pi through PiVM without Herdr. Require explicit success and a clean exit. Fail on a question or trust prompt rather than waiting indefinitely. Enforce the [startup and runtime limits](lifecycle.md). Do not require detachment from launchd: a daemon crash may interrupt headless work, but losing the launcher alone does not prove the guest stopped. Capture sanitized diagnostics and session references where available. Check `~/.pivm/vms/<name>/agent/sessions/` and `~/.pi/shell/pi` for safe inspection in the original VM. Verify restoration without replay before documenting it as supported.
