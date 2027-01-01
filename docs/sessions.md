# PiVM, Pi and Herdr Desktop

## Evidence from the planning machine

- PiVM's README, `bin/pivm` and `guest/session.sh` describe per-directory Lima VMs, persistent sessions, Pi argument forwarding and TTY handling. A worktree mount may expose the repository root. `--enable web` selects Pi resources; it does not imply PiVM's distinct `--open-web` network policy.
- `lib/herdr-relay.mjs` and `~/.pi/agent/extensions/herdr-agent-state.ts` expose working, blocked and idle signals. Idle can mean a question, a handoff or an ended turn. Desktop compatibility and reliable delivery through PiVM need testing.
- `herdr-app commands` lists `space.new`, `tab.new` with space, folder, name, argv, task and focus, and `pane.focus` by pane or terminal. `hc` manages persistent terminals. Command availability is not proof of successful integration.
- `~/.pi/agent/extensions/worktree-move/README.md` describes a turn-ending `move_to_worktree` tool followed by `/wt-move`, a session copy, runtime rebuild and continuation. The session ID survives; cwd and session file change. Returning to a worktree can leave multiple files with the same ID. Trust prompts may intervene.

## Interactive launch (default)

Use Herdr Desktop, never the legacy TUI. Start Desktop if absent and wait for readiness. Resolve a local space by configured name, default `Routines`, creating it if absent. Avoid duplicate creation when two launches race. Never use an arbitrary selected or remote space. Open a fresh tab named with the qualified routine ID and occurrence without stealing focus in the configured directory.

Start PiVM and deliver the rendered prompt exactly once. Probe `argv` versus Desktop `task`; do not use both. Test multiline text, quotes, leading dashes, long prompts, skill invocations and effective model/resource selection. Fail visibly rather than falling back from a requested but unavailable slot or resource. Never paste into an unidentified pane. Record stable terminal and session references. `open` focuses the known terminal via `pane.focus`; a closed or unknown target must never relaunch work.

### P9 status: preflight only; production launch parked

The local Rust preflight resolves the authored absolute or `~/` directory to one existing UTF-8 directory, without choosing the repository root or a fallback. It also checks the configured space name. Explicit slots and nonempty resource selections other than `["none"]` are rejected until availability can be verified; empty lists and any inherited `PI_ENABLE` are rejected too. A future adapter must verify the effective PiVM launcher environment, which need not be the scheduler's. The preflight does not start Desktop, resolve a space ID, create a tab, arm Pi or authorize delivery.

**Observed in earlier experiments:** [Desktop](experiments/desktop.md) returned tab/terminal IDs and reattached inert tabs without restarting their processes when Core stayed live. Both `argv` and `task` left the payload in Core launch argv. This does not establish safety if Core or a terminal is lost. Pi-owned moves kept the session ID and changed the session file, but the updated structured observer identified only startup and the initial turn, not the rebuilt runtime. [Outcome observations](outcomes.md#observed-in-a-disposable-pivm) proved scoped reporting and disarming in non-PTY RPC, not in an interactive Desktop tab through a move.

**Required before wiring a runner:**

1. Prove a one-shot delivery route that keeps the prompt out of Core launch argv/task and cannot replay it on terminal loss or restoration. Bind it to the durable intent; a lost create reply or missing reference must never authorize another submission.
2. Prove invocation-scoped terminal, live session and current file correlation before and after each Pi-owned move, including timely replacement-arm publication when the runtime is rebuilt. Independently distinguish handoff, trust and genuine input waits. Treat missing evidence as uncertainty, not a wait or completion. Do not scrape terminal output or search for the newest transcript.
3. Verify effective slot/resource readiness and recheck the resolved cwd before allocation. Verify safe local space creation under a race, separate named background tabs, and durable terminal/session evidence. In an authorized synthetic Mac trial, run two assignments in the same checkout, move each independently, answer one question and inspect a retained completed tab. Verify no duplicate delivery, focus theft or false wait and that manual continuation cannot affect timing, exclusion or outcomes after disarm.

These integration checks are blocked, not passed by the fake-launcher or outcome tests. No interactive PiVM launch or Desktop restart was attempted for this change. Do not substitute host Pi, the legacy TUI or replay via Core.

## Worktrunk handoff

Launch in the configured directory, including `master` or `main`. The agent's existing skill creates/selects a task worktree with `wt switch --no-cd` and invokes `move_to_worktree`. The scheduler does not create, lock, move or prune worktrees. This does not protect shared files in a shared directory.

Keep the same execution across the move. Correlate the new session file and re-establish reporting after runtime replacement. Do not mistake the intermediate settled event for success, failure or a human question. Verify actual trust prompts, two simultaneous assignments starting in one checkout, restoration and headless support. If a move cannot be followed, report uncertainty rather than replaying the prompt.

## Scheduled-only outcome reporting

The [outcome protocol](outcomes.md) implements opt-in `routine_result(status, summary)`, the mounted-file receiver, and durable lifecycle decisions. The extension is not installed or auto-discovered. A host monitor must supply independent evidence of the session, turns, questions and process lifecycle; reporting files cannot supply it. Wiring production launch, worktree moves and guest observation remains downstream work.

## Headless mode

Run non-interactive Pi through PiVM without Herdr. Require explicit success and a clean exit. Fail on a question or trust prompt rather than waiting indefinitely. Enforce the [startup and runtime limits](lifecycle.md). Do not require detachment from launchd: a daemon crash may interrupt headless work, but losing the launcher alone does not prove the guest stopped. Capture sanitized diagnostics and session references where available. Check `~/.pivm/vms/<name>/agent/sessions/` and `~/.pi/shell/pi` for safe inspection in the original VM. Verify restoration without replay before documenting it as supported.
