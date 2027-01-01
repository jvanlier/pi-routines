# P9: Desktop host wrapper and interactive handoff

**Result:** Both the original wrapper probe and the actual scheduler adapter completed a two-assignment trial in disposable fixtures on an already-running Desktop. The scheduler-path trial used invocation-only approval and restricted fixture tools; it does not qualify arbitrary checkouts or the production trust path. There was no Desktop restart, Core shutdown, service registration or production activation.

## Earlier fixture observed on the Mac

Herdr Desktop 0.1.21, Core 0.1.23, PiVM supervisor `fac8aa9ed1c1`, guest Pi 1.12.0 and Worktrunk 0.85.1. The owner approved `--no-handoffs`, invocation-only `--approve`, normal PiVM maintenance, the standard login mount, and residual process-argument exposure for synthetic/nonsecret prompts. The controller checked an unused VM identity and matching installed base inputs before launch. The two targets were pre-created in the disposable repository with Worktrunk hooks disabled; Pi, not the controller, invoked the installed `move_to_worktree` tool and changed each runtime's cwd. The test did not inspect private routine sources or capture terminal screens.

| Check                   | Evidence                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
|-------------------------|--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| Direct local allocation | A new explicit local space held two named background tabs. Scope-filtered Core results and the before/after selection comparison showed no focus change. The installed Desktop/Core add a fixed login-shell trampoline around structured argv. It held only the wrapper binary, fixed mode and opaque reference, with no `task` or prompt.                                                                                                                                                                                                                                     |
| One-shot host grant     | The controller recorded terminal allocation and disabled Core keep before granting. Kernel Unix peer credentials tied each child to the same executable and its exact Core terminal leader. Both existing execution rows each recorded one release. Each Pi observer matched one initial prompt by digest, including literal punctuation, in the same initial cwd. The private host test ledger was not visible from the disposable guest.                                                                                                                                     |
| Independent moves       | Both had distinct terminal/session/guest process identities. Each Pi-owned move emitted a pending move and a scoped `resume` with the old session-file link, unchanged Pi session ID, and a different current file and cwd. A separate non-starting guest inspection corroborated both process IDs and their separate new cwd. This was not a concurrent cold Desktop restart.                                                                                                                                                                                                 |
| #8 and waits            | The fixture observer gated `session_start` until the same assignment's replacement arm was committed and published. Each next turn attached to the replacement. Neither transient settle created a wait. One assignment succeeded; the other opened one `needs_attention` wait, received one distinct answer, then succeeded. No trust interaction was needed; the fixture did not exercise a production trust-wait UI or arbitrary prose-question detection.                                                                                                                  |
| Finalization            | Both tabs stayed live after completion. A distinct manual follow-up updated the finished fixture's session file without changing durable outcome inputs, timing or the final state. The scope was disarmed.                                                                                                                                                                                                                                                                                                                                                                    |
| Recovery                | After exact-tab closure, Core reported both finished with keep disabled and the original guest processes were absent or zombie. Invoking each old reference offline without a listener failed before exec. Offline fakes also change the Core generation or terminal creation identity after allocation: no create or grant proceeds on the stale identity. The added generation check uses Core ID, PID and kernel process start time; its installed status schema was checked read-only after the live trial. No actual Core shutdown or native loss recovery was attempted. |

An earlier controller start rejected an inherited `PI_ENABLE` before allocation without inspecting its value. A separate first pair redeemed their grants, but no observer or Pi session appeared. A no-prompt diagnostic reproduced a probe-extension load error. Those grants stayed spent; the tabs were closed without resubmitting. A fresh unused fixture with different assignment markers exercised the corrected observer as reported above. Only the known test tabs and anchor were closed; both exact disposable VMs were confirmed stopped. Synthetic files and private ledgers were retained locally.

## Scheduler-path fixture: verified on warm Desktop

The authorized trial ran `--run-verified-disposable` once with `PI_ENABLE` unset, using code at `af88d6f7b91333820739d65eb2312fe48e6af4ab`. It exercised the real `InteractiveLauncher` and scheduler manual events through the opt-in `scheduler_desktop_probe`, not the earlier direct driver. Check-only first verified a fresh `prepare.sh` fixture, matching installed PiVM/base and move-tool fingerprints, and one unused VM identity. Desktop 0.1.21 and Core 0.1.23 were already running; Lima was 2.3.2 and the PiVM supervisor fingerprint was `fac8aa9ed1c1`. The two targets were pre-created from the same commit, with hooks disabled.

- **Launch and focus:** The two manual assignments overlapped from the same `main` cwd, sharing one newly started disposable VM. Each got its own background tab in one explicit local workspace and recorded one SQLite redemption. Core launch metadata contained only the fixed wrapper invocation and reference, with no task. The sampled focus selection stayed unchanged without selecting either tab. Counting digest matches in only the two exact, already-correlated synthetic session files per assignment showed one initial input in each copy of the logical session, not a second delivery. No transcript content was retained in the report or used to select the session files.
- **Guest scope:** A separate non-starting Lima check on that exact instance confirmed the four expected guest mountpoints (fixture, VM agent, VM config and shared login), no handoff mount, and that the private host database path was not visible. The supervisor reported `noHandoffs: true`. No login or private source contents were inspected.
- **Rebuild and wait:** Distinct Pi processes and session IDs persisted through independent Pi-owned moves to the two target cwd paths. Each replacement frame linked both previous/parent file fields to the original file and recorded a different current file. The monitor acknowledged both replacements and attached the new #8 bindings. There was no transient handoff wait. Only `move-b` recorded a structured `needs_attention` wait; a single authorized `Blue` answer went to its exact terminal after the durable settle, and the receiver recorded `Resume`. Both assignments reached explicit success and clean settle. No trust wait was recorded or approval interaction performed; the sampled scoped status showed no unexpected permission or auth block.
- **Retention and cleanup:** Both completed tabs stayed live with keep disabled and with old and current bindings disarmed. The monitor stopped reporting both assignments. No post-completion user input was sent in this trial. Closed only the two matched disposable tab IDs, verified the original guest Pi processes absent or zombie, and stopped only the derived fixture VM. Final status, timing and outcome inputs did not change across cleanup. Desktop and Core process identities stayed unchanged. The fixture and private evidence remain local.

**Not covered by this trial:** Cold Desktop readiness, unapproved native trust dialogs, Core shutdown or native loss recovery, long-prompt or skill intake, Pi creating a worktree, and selector readiness. The run did not deploy or authorize any real routine. The earlier post-completion manual-continuation and offline recovery checks above are separate evidence.

### Runbook for a new authorized fixture

Check mode starts neither Desktop nor PiVM. It verifies the known fixture, installed tool/base fingerprints, unused VM identity and the expected four `--no-handoffs` mount mappings. The live example independently verifies the same guest mountpoints and exclusion of `.handoffs` using the scoped non-starting connection.

Offline preparation and verification from the repository root (use the installed pinned Rust toolchain):

```sh
cargo build --locked --features desktop-fixtures --example scheduler_desktop_probe
fixture=$(sh experiments/desktop/prepare.sh)
for branch in move-a move-b; do
  env -i PATH=/usr/bin:/bin HOME="$fixture/git-home" GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 \
    /usr/bin/git -C "$fixture/main" -c core.hooksPath=/dev/null worktree add -b "$branch" "$fixture/$branch"
done
target/debug/examples/scheduler_desktop_probe --check-verified-disposable "$fixture" \
  "$(command -v node)" "$(command -v herdr-app)" "$(command -v hc)" \
  "$(command -v pivm)" "$(command -v limactl)"
```

Only after separate authorization to run this **exact** trial on the already-running logged-in Desktop, replace `--check-verified-disposable` with `--run-verified-disposable` and prefix that same command with `env -u PI_ENABLE`. The authorization must cover the two synthetic prompts (including inference and residual SSH/guest argv exposure), invocation-only `--approve`, `--no-handoffs`, the standard shared login mount and normal PiVM maintenance. The fixture driver cannot start or restart Desktop. It prints only scoped assignment status and the exact fixture terminal if it needs the single `Blue` answer. Do not approve a live trust popup, restart Core/Desktop, or use `hc send` to deliver or repeat either assignment. Verify finalization/disarm and close only the returned disposable test tabs, then stop only the proven fixture VM. Never rerun a used or ambiguous fixture. This recipe pre-creates the targets offline; it does not claim verification of Pi creating them, long prompts or skill invocation.

## Native trust: separate, not run

### Existing login: blocked by PiVM staging

For installed PiVM supervisor `fac8aa9ed1c1`, the account name is not the reason a same-login trial is blocked. The launcher unconditionally calls `stageConfig` with its real host home before starting the guest session. Staging reads the host Pi settings and prepares the guest agent directory and config share from host resources, including eligible extensions, context, model and MCP configuration. There is no supported per-invocation source selector or no-host-config mode in this launcher. `--no-handoffs` excludes handoff mounts, not configuration staging; `pivm shell` uses the same staging path and is not an isolated bootstrap.

Pi's `--agent-dir` can select synthetic agent settings inside the guest, and its discovery flags can limit what Pi loads. Those arguments are processed *after* PiVM has staged host files and the guest entrypoint has installed links. They do not prove host staging was skipped. `defaultProjectTrust` is agent-directory-only; a checkout `.pi/settings.json` cannot force the native dialog. An offline test of the installed settings filter using literal synthetic inputs confirmed that `ask`, `always`, and `never` survive staging unchanged. No personal settings, sources, inputs, or handoffs were inspected, and no session or prompt was started.

That blocks the original deterministic `ask`, synthetic-only recipe on the existing login. If ordinary staging is already authorized and the observer must not inspect personal settings, a different observation-only probe could ask whether Pi's actual default prompts at all. Pi supports a prompt-free interactive CLI start (no initial message, resume, redirected stdin, or terminal input). That is not the scheduler's launch contract: the scheduler wrapper supplies an initial prompt. It also is not, on its own, a no-inference boundary for startup code. A separate probe would have to prove that discovery and startup hooks cannot submit work, including any explicit PiVM extensions and settings-driven resources, and that observation and cleanup address only the disposable tab and VM. `--offline` is not a turn lock. No such installed end-to-end recipe was verified, and no further deliberate dialog test is planned under the unattended-trust preference.

### Isolated-login runbook

This is an observation-only test. Do not use the already approved two-assignment trial as authorization. It needs a separately authorized **already-running Desktop** in a dedicated macOS login named `pi-routines-fixture` with actual home `/Users/pi-routines-fixture`, an already prepared PiVM base built only from synthetic configuration, and an empty disposable shared mount. Do not set `HOME` to impersonate that login, copy a personal base/credentials, install tools, or edit the owner's settings. If the isolated login and base are not already available, stop. The preflight rejects the normal login before reading its Pi config, requires just the fixture settings `{"defaultProjectTrust":"ask"}`, and rejects other staged config, shared contents and ancestor context files. The fresh fixture's synthetic `.pi/skills` causes Pi to ask about trust.

Use the same build and fresh fixture preparation above, in the dedicated login. After separate consent for this exact fixture, run its check-only mode first:

```sh
target/debug/examples/scheduler_desktop_probe --check-native-trust-disposable "$fixture" \
  "$(command -v node)" "$(command -v herdr-app)" "$(command -v hc)" \
  "$(command -v pivm)" "$(command -v limactl)"
```

Only after that check passes, with consent covering the single nonsecret synthetic invocation, native popup observation, disposable mounts and exact-ID cleanup, run the same command with `--run-native-trust-disposable` and prefix it with `env -u PI_ENABLE`. This uses production PiVM options: `--no-handoffs`, neither trust override, and no fixture `--approve`. The wrapper rejects a different Core login home. The example sends one synthetic scheduler event and never answers the dialog. Pass evidence is the original fixture terminal's native permission event entering `Waiting`, no attached session or first work, and a suspended persisted startup budget. The driver reports the exact terminal and stops its monitor without inventing an outcome. If work starts, a different wait appears, or the scope is ambiguous, stop and do not retry.

Close without selecting any dialog option. With `ledger` and `terminal` set to the private ledger path and exact terminal printed by this invocation, use only those saved IDs:

```sh
test "$(/usr/bin/id -un)" = pi-routines-fixture || exit 1
/usr/bin/pgrep -u "$(/usr/bin/id -u)" -x Herdr >/dev/null || exit 1
scope="$ledger/verified-scope.json"
space=$(jq -er '"routines-scheduler-" + .suffix' "$scope")
tab=$(herdr-app ls | jq -er --arg space "$space" --arg terminal "$terminal" '
  [(.spaces // .)[] | select(.name==$space and .machine==null) | .tabs[]
    | select((.terminals | map(.terminal))==[$terminal]) | .id]
  | if length==1 then .[0] else error("no unique disposable tab") end')
herdr-app do tab.close "$(jq -nc --arg id "$tab" '{id:$id,confirmed:true}')"
(cd "$(jq -er .cwd "$scope")" && env -u PI_ENABLE -u GIT_DIR -u GIT_WORK_TREE -u GIT_COMMON_DIR \
  GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 pivm stop)
LIMA_HOME=$(jq -er .lima_home "$scope") limactl list --json "$(jq -er .instance "$scope")" \
  | jq -e 'select(.status=="Stopped") | {status}'
```

Stop on any ambiguous scope, command reply, tab identity or VM identity; never guess or rerun the assignment. Leave the existing Core and Desktop running. Actual acceptance/resume from native trust is **not** authorized by this recipe; it would need separate consent. No native-trust mode was run in the current change.

## Cold Desktop: read-only prerequisite check, live start blocked

Use a separately authorized disposable macOS login/profile with no unrelated terminals and an already-running, empty warm Core. Desktop must already be absent; never quit it to arrange the trial. A starting point for the read-only gate in that login is:

```sh
test "$(/usr/bin/id -un)" = pi-routines-fixture || exit 1
uid=$(/usr/bin/id -u)
if /usr/bin/pgrep -u "$uid" -x Herdr >/dev/null; then
  printf '%s\n' 'Blocked: Desktop is already running; do not quit it.' >&2
  exit 1
else
  test "$?" -eq 1 || exit 1
fi
/usr/bin/pgrep -u "$uid" -x herdr-core || exit 1
```

A PID alone is **not** authorization to open the app. Before any live attempt, prove the exact existing Core socket and generation through an observation-only interface that cannot bootstrap Core, and prove that the configured Desktop build has an attach-only launch mode that cannot start, update or restart Core if the pinned server disappears. No such cold-launch control has been established. Read-only inspection of Desktop 0.1.21's embedded help found command clients but no attach-only launch option. Core 0.1.23's embedded guide describes Desktop startup via a one-shot launchd job, with a direct-child fallback. Neither reattachment to healthy Core nor background `open` guarantees that no Core will be started or replaced. Until that guarantee is established, stop after preflight: do not invoke the GUI binary, `open`, any Core management command, or a terminal create. Do not use a normal login or manipulate unrelated tabs to pass the gate.

If a supported attach-only mode is established and separately authorized, pin Core identity, use that mode with `/usr/bin/open -g -j -a /Applications/Herdr.app`, then check Desktop command readiness and unchanged Core identity without allocating a tab or invoking PiVM. Stop on any changed or indeterminate identity; do not restart either process. This qualification was not run. The cold prohibition is a qualification gate, not a warm-only production guard: the current adapter still has its conditional Desktop-open path. Replacing the cold requirement with an enforced warm-only constraint would need a separate scope decision.

## Earlier fixture reproduction boundary

`cargo build --locked --features desktop-fixtures --example desktop_probe` builds the opt-in driver; it does not run anything. Default builds do not expose the fixture approval API or accept a fixture approval recipe. The driver requires a fresh [prepared Desktop fixture](desktop.md#prepare-no-rust-or-app-required), two disposable Worktrunk targets (`move-a` and `move-b`), a private host ledger outside every guest mount, absolute local Herdr/Core/PiVM executables, the installed move extension and the verified disposable VM's expected session directory. The dedicated space name is derived from the fixture suffix (see the example's usage). Before running, verify the installed version, mount scope, exact unused VM identity, matching base and fixture worktree paths, and obtain owner authorization for the exact setup and inference. Do not copy prompts or logs into the repository. Never rerun with an existing ledger or reuse a reference. If startup evidence is missing, close only known synthetic tabs and investigate without replaying the assignment.

The fixture restricts tools and discovery and loads its observer explicitly. Its bounded `session_start` gate demonstrates that Pi allows the host to arm a rebuilt runtime before its continuation, not before project resources load. The observer is separate from the #8 outcome writer, but both run in the same trusted fixture guest; the filesystem is not authentication against a malicious guest. The fixture's `--approve` applies across both runtimes in the same process and was authorized only for this disposable trial. The warm trial exercised the flag and same-repository handoff with synthetic code; it did not exercise the later [host-owned repository opt-in](../sessions.md#p9-status-production-launch-parked). That opt-in verifies the approved repository and rejects out-of-scope routes known to the host. A launch check or post-move observation does not constrain Pi's process-wide override if another command or extension changes runtimes outside the verified route. The [adapter](../sessions.md#p9-status-production-launch-parked) now implements cold readiness, a serialized worker, a verified-scope requirement, and runtime monitoring. Cold startup and native trust observation were verified offline; the separate warm scheduler-path trial above exercised the launch and handoff adapter live with fixture-only approval. Offline coverage includes a delayed reader on a small nonblocking socket buffer, exact terminal redemption and Core-generation denial, an ambiguous create reply, and the persisted trust budget. The production resolver's mount inventory and native trust reporting still require acceptance verification before deployment. Do not use the test driver as a launch service.
