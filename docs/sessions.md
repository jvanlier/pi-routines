# PiVM, Pi and Herdr Desktop

## Evidence from the planning machine

- PiVM's README, `bin/pivm` and `guest/session.sh` describe per-directory Lima VMs, persistent sessions, Pi argument forwarding and TTY handling. A worktree mount may expose the repository root. `--enable web` selects Pi resources; it does not imply PiVM's distinct `--open-web` network policy.
- `lib/herdr-relay.mjs` and `~/.pi/agent/extensions/herdr-agent-state.ts` expose working, blocked and idle signals. Idle can mean a question, a handoff or an ended turn. Desktop compatibility and reliable delivery through PiVM need testing.
- `herdr-app commands` lists `space.new`, `tab.new` with space, folder, name, argv, task and focus, and `pane.focus` by pane or terminal. `hc` manages persistent terminals. Command availability is not proof of successful integration.
- `~/.pi/agent/extensions/worktree-move/README.md` describes a turn-ending `move_to_worktree` tool followed by `/wt-move`, a session copy, runtime rebuild and continuation. The session ID survives; cwd and session file change. Returning to a worktree can leave multiple files with the same ID. Trust prompts may intervene.

## Interactive launch (default)

Use Herdr Desktop, never the legacy TUI. Start Desktop if absent and wait for readiness. Resolve a local space by configured name, default `Routines`, creating it if absent. Avoid duplicate creation when two launches race. Never use an arbitrary selected or remote space. Open a fresh tab named with the qualified routine ID and occurrence without stealing focus in the configured directory.

Start PiVM and deliver the rendered prompt exactly once. Probe `argv` versus Desktop `task`; do not use both. Test multiline text, quotes, leading dashes, long prompts, skill invocations and effective model/resource selection. Fail visibly rather than falling back from a requested but unavailable slot or resource. Never paste into an unidentified pane. Record stable terminal and session references. `open` focuses the known terminal via `pane.focus`; a closed or unknown target must never relaunch work.

## Worktrunk handoff

Launch in the configured directory, including `master` or `main`. The agent's existing skill creates/selects a task worktree with `wt switch --no-cd` and invokes `move_to_worktree`. The scheduler does not create, lock, move or prune worktrees. This does not protect shared files in a shared directory.

Keep the same execution across the move. Correlate the new session file and re-establish reporting after runtime replacement. Do not mistake the intermediate settled event for success, failure or a human question. Verify actual trust prompts, two simultaneous assignments starting in one checkout, restoration and headless support. If a move cannot be followed, report uncertainty rather than replaying the prompt.

## Scheduled-only outcome reporting

Proposed Pi extension: `routine_result(status, summary)` with `success`, `failure` or `needs_attention`. `needs_attention` means interactive waiting or immediate headless failure. Scope reports to execution and turn. Observe starts, ends, questions, API errors, aborts and process loss independently. Apply the [outcome rules](lifecycle.md); disarm on finalization, including after manual continuation or restore. Ordinary Pi sessions must remain unchanged.

Prove an opt-in packaging path and narrow guest-to-host channel. The existing relay may not support arbitrary messages. Do not grant guest access to the SQLite database or user control socket. Record what can survive a daemon restart before promising recovery.

## Headless mode

Run non-interactive Pi through PiVM without Herdr. Require explicit success and a clean exit. Fail on a question or trust prompt rather than waiting indefinitely. Enforce the [startup and runtime limits](lifecycle.md). Do not require detachment from launchd: a daemon crash may interrupt headless work, but losing the launcher alone does not prove the guest stopped. Capture sanitized diagnostics and session references where available. Check `~/.pivm/vms/<name>/agent/sessions/` and `~/.pi/shell/pi` for safe inspection in the original VM. Verify restoration without replay before documenting it as supported.
