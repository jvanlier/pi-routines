# Execution lifecycle

Track one assignment, not the lifetime of a terminal. The assignment survives user interaction and worktree moves. Once finalized, later conversation cannot change its result, timing or notifications.

```mermaid
stateDiagram-v2
    [*] --> Skipped: stale or overlapping tick
    [*] --> Starting: durable claim
    Starting --> Working: initial turn starts
    Starting --> Waiting: interactive trust prompt
    Starting --> Failed: confirmed non-start or confirmed timeout cleanup
    Starting --> Unresolved: launch or cleanup uncertain
    Waiting --> Unresolved: agent liveness unknown
    Working --> Unresolved: liveness or timeout cleanup uncertain
    Unresolved --> Failed: absence verified and resolved
    Working --> Waiting: interactive question or missing outcome
    Waiting --> Working: user responds
    Working --> Succeeded: explicit success and clean completion
    Working --> Failed: failure or unexpected loss
    Waiting --> Failed: session lost
    Starting --> Stopping: cancel
    Working --> Stopping: cancel
    Waiting --> Stopping: cancel
    Stopping --> Cancelled: confirmed
    Stopping --> Unresolved: stop unconfirmed
```

## Outcome rules

- Require an explicit report correlated to this execution and turn. Success remains provisional until a clean turn end; headless also requires clean process exit. A late error, conflicting evidence or abort defeats success. A tool report is not proof of business correctness.
- An interactive question or settled turn without an outcome means unfinished work. First exclude transient handoffs such as `/wt-move`. Notify on entry to a genuine wait. Resume on user input. No default hard waiting timeout.
- Headless questions, missing outcomes, invalid reports, nonzero exits or crashes fail. Unexpected interactive session loss before finalization fails too. Do not close finished tabs automatically.
- Exclude the same qualified `source:name` whenever status is starting, working, waiting or stopping **or** the unresolved flag is set, including failed outcomes. `Unresolved` in the diagram denotes failed with that flag. Never clear it just because a PID disappeared or a timeout elapsed. Skip a conflicting scheduled tick permanently; reject a manual request with the active execution ID. Other routines are independent. There is no backlog to drain.

## Time and recovery

Store UTC schedule, claim, first work, transition and final timestamps. Display local offsets. Distinguish lateness, startup, active spans, waiting and total elapsed time. Label observation gaps unknown, not CPU or active time. Freshness is a launch rule, not an execution timeout. Allow ten minutes from claim to first work. A recognized interactive trust prompt enters waiting and suspends the startup budget; resume the remaining budget if setup continues. Headless trust or TTY prompts fail immediately. Headless work has a four-hour default elapsed limit from first work, overridable with `timeout`. Persist deadline instants and check on wake. On timeout fail and notify, attempt cleanup, and keep exclusion until confirmed stopped. No separate soft deadline setting initially. The Desktop adapter suspends startup only after a scoped native Pi status identifies a visible trust dialog; it does not infer a wait from startup silence, a pre-trust hook, or generic permission status. Loss or unconfirmed timeout is unresolved.

| Event                                                 | Required response                                                                                                                                                                                                                                       |
|-------------------------------------------------------|---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| Restart before external launch                        | Reconcile durable claims first. Only a proven non-start can be reconsidered while still eligible. No automatic retry loop.                                                                                                                              |
| Crash between launch intent and recording identifiers | Inspect existing evidence; never guess that no agent started. Fail visibly and block conflicting launches while liveness is unresolved.                                                                                                                 |
| Daemon restart during work                            | Reattach to a proven live session or consume durable final evidence. A headless child may die with the daemon under launchd. Verify actual guest termination, record interruption and notify; if uncertain, mark unresolved. Never resubmit the prompt. |
| Sleep or reboot                                       | Reconcile interrupted work separately from missed schedules. A transcript alone does not establish liveness. Unrecoverable assignments fail and notify after login.                                                                                     |
| Cancel                                                | Prevent a pending start, interrupt interactive work without closing the tab, or terminate headless work. Confirm the actual agent stopped, not just the launcher.                                                                                       |
| Stop unconfirmed                                      | Alert and retain unresolved evidence and same-routine exclusion until reconciled. Do not report cancellation as confirmed.                                                                                                                              |
| Manual continuation after completion                  | No effect on history or exclusion. A deliberate new run is a separate assignment.                                                                                                                                                                       |

`resolve ID` inspects host and guest evidence. Refuse if the agent is live. Require verified termination or explicit owner confirmation of independent verification when automated checks are inconclusive. Record actor, timestamp and evidence, then clear only the unresolved flag in a transaction. Preserve failure history and skipped ticks. Never launch from `resolve`.

### Adapter behavior

- On startup the scheduler reconciles before dispatch. A claim with no launch intent or no fenced external invocation is a proven non-start; even it is not replayed. A legacy intent, lost create reply, uncorrelated guest, or unreachable VM does not establish absence. The notifier consumes the resulting durable failure events.
- Desktop recovery requires the original Core generation, terminal creation identity and wrapper process. It resumes the persisted frame and outcome cursors without resubmitting input. Normal outcome/cursor commits are atomic. An interrupted runtime replacement that leaves inconsistent bindings fails closed. A committed final result is never changed; restart repairs a missed disarm. If the original guest is gone, an uncommitted settle frame cannot establish when it settled relative to the loss.
- Headless recovery can monitor a proven surviving guest and still enforce its deadlines or cancel it. It cannot recover RPC pipes or an unrecorded launcher exit code. Even a sealed success report followed by verified guest exit is not success without the previously committed clean-exit evidence.
- Cancelling a queued start is atomic with the dispatch fence. After that fence, the control response is `Stopping`; read the durable assignment status for the confirmed or unresolved result. Desktop uses an assignment-scoped abort request. It checks the observer acknowledgement against the original guest identity and Core's Pi status without closing the tab. A dialog that does not respond to abort, or a status that cannot corroborate the acknowledgement, leaves the stop unresolved. Headless checks actual guest absence after bounded host cleanup and may send `TERM` through a guest pidfd. It never signals a numeric PID directly or stops the VM. If startup/trust has not yet exposed a verifiable guest, the Desktop request prevents a delayed observed runtime from taking initial input, but the stop remains unconfirmed.
- P12 owns the private control socket and CLI. The scheduler requires the embedding to supply the authenticated local actor and a bounded, sanitized explanation for any independent owner verification.
