# Design index

**Agreed direction, not a running system.** Examples specify intended behaviour. Storage layouts, library choices beyond Rust, SQLite and MiniJinja, and integration mechanisms remain proposals until tested.

A routine schedules one PiVM session. The agent and its skills own the steps within that session. The scheduler owns timing, launch, monitoring and durable history. The user owns review and any deliberate rerun.

1. [Architecture](architecture.md) — one sleeping daemon and an on-demand CLI.
2. [Authoring and scheduling](authoring.md) — TOML, MiniJinja, deterministic dates and missed runs.
3. [Execution lifecycle](lifecycle.md) — outcomes, overlap, cancellation and restart rules.
4. [Persistence and launch boundaries](runner.md) — SQLite claims, local control and guest evidence.
5. [Session integrations](sessions.md) — PiVM, Herdr Desktop, Worktrunk and the Pi extension.
6. [CLI and operations](operations.md) — inspection, deployment, resource targets and retention.
7. [Native notifications](notifications.md) — attention, failure and delivery limitations.
8. [Decision records](decisions.md) — rationale and scope cuts.
9. [Implementation plan](plan.md) — dependencies, integration probes and acceptance tests.

Experiment: [Herdr Desktop launch and continuity](experiments/desktop.md) (warm launch, cold Desktop with warm Core, synthetic tab retention and PiVM handoffs observed).

Experiment: [scoped outcomes and headless lifecycle](experiments/outcomes.md).

Experiment: [one-shot Desktop wrapper and interactive runtime rebuild](experiments/desktop-wrapper.md) (two disposable assignments, no production activation).

Experiment: [live reconciliation and stop gates](experiments/reconciliation.md) (disposable Desktop and headless assignments).

No hosted availability: the Mac cannot run or notify while off. No workflow dependencies, historical backfill engine, automatic worktree management, global queue, web UI or remote notification service in the initial scope.
