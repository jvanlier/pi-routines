# Architecture

One logged-in macOS user, one native Rust executable. A user LaunchAgent supervises `pi-routines daemon`. Short-lived CLI invocations use the same binary. No container runtime, database server, HTTP listener or permanent UI. Existing PiVM and Herdr processes are separate from the scheduler.

```mermaid
flowchart TB
    L[launchd] --> D
    C[CLI] <-->|local control| D
    G[Config repo A] -->|deploy home| C
    F[Config repo B] -->|deploy studio| C
    subgraph D[pi-routines daemon]
        S[Schedule and render] --> R[Launch and monitor]
    end
    D <--> DB[(SQLite)]
    R --> H[Herdr Desktop]
    H --> I[Interactive PiVM]
    R --> B[Headless PiVM]
    I -->|session evidence| R
    B -->|session evidence| R
    R --> N[macOS notifications]
```

## Event loop

1. Acquire single-instance ownership, open the private database, validate deployed definitions and reconcile unfinished assignments **before** new launches.
2. For each routine, calculate the latest eligible tick in its timezone. Check freshness, previous handling and overlap. Render the prompt and record durable launch intent before invoking anything externally.
3. Sleep until the next schedule, deadline, reminder or external event. Accept CLI actions and session events while other assignments are active. Do not synchronously wait for a terminal to exit.
4. Bound timer waits to 60 seconds and recheck wall time against cached deadlines. Reconcile after wake, login, clock jumps or restart. No filesystem scans or database polls on idle ticks. Verify actual macOS sleep timing; add wake signalling only if bounded timers miss the target.
5. On `deploy`, validate one config repository's complete committed snapshot, activate it atomically in SQLite and recompute timers immediately. Leave all other sources untouched. Continue using the last good deployment on rejection. No file watcher or Git access during normal scheduling. See [deployment](operations.md).

Each routine is identified by `source:name`. Different routines may launch together, including after wake. There is no global capacity limit, repository lock or queue. Stagger heavy routines when authoring them. A second occurrence of the **same** active or unresolved routine is recorded as skipped, not delayed.

P7 implements the scheduler core as a library loop with an injected launcher. It waits on control events or cached deadlines, samples wall time after waking, and reads Git only for explicit deployments. Startup recovery settles pre-intent loss and preserves the last known state and exclusion of possibly started work for a future evidence-based reconciler. Startup or scheduled state errors stop the loop rather than dispatching from untrusted state; a rejected control request does not stop it. The controlled clock is private to the test harness. P9 adds an opt-in Mac launcher and lifecycle monitor on independent connections to the same database. The launch worker serializes Desktop creates, not model work. Installation, the control CLI, broader recovery and real macOS sleep/wake verification remain later milestones.

## Boundaries

- Use an established timezone-aware cron implementation, not a hand-written calendar. Pin tests to the selected dialect and DST rules. MiniJinja renders data, never commands.
- The daemon owns execution state. Prefer a user-private Unix socket for local CLI requests, not a network service. Validation and static previews should work offline.
- Launch agents only inside PiVM. Direct host integration removes the container handoff but not the need for scoped guest reporting and independent process monitoring.
- SQLite is authoritative for schedule decisions and history. Full conversations remain in Pi. See [persistence](runner.md) and [recovery](lifecycle.md).
