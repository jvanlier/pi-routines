# Architecture decisions

## Independent configuration sources

Keep the scheduler and actual routines in separate Git repositories. One daemon can run multiple sources without duplicating binaries, services or database servers. Explicit per-source activation avoids filesystem watchers and accidental deployment of local edits. Aliases namespace IDs; they are not security boundaries.

## 1. Replace Airflow with one native Rust daemon

Airflow 3 originally offered Python DAGs, history, scheduling and a learning opportunity. Learning Airflow is no longer a project goal. The Mac shares memory with local language models, speech processing and large development stacks. The 2–4 GiB container budget was an estimate, not a measured cost. Even apart from RAM, PostgreSQL, Compose, multiple services and a container-to-host spool add operational work without solving PiVM session monitoring.

Use Rust, embedded SQLite and launchd. Accept responsibility for calendar tests, durable identity and recovery. Prefer a sleeping daemon over repeated launchd invocations because interactive sessions already need continuous supervision. Measure the result rather than inferring performance from language choice.

## 2. One routine, one file, one session

TOML frontmatter plus Markdown keeps configuration and prompt together. The local editor recognizes both TOML and YAML frontmatter; choose explicit TOML types. MiniJinja provides familiar syntax without Python. Existing skills handle multi-step work and approval. Do not build a workflow DSL, dependency graph or separate prompt registry.

## 3. Freshness over replay

Use the scheduled instant for prompts even when execution is late. Consider the latest occurrence only. A deliberate manual date override covers occasional historical work. Skip overlapping ticks rather than maintaining a queue. Different routines can run together. Worktrunk handles repository isolation where available; it does not prevent contention in shared directories. Accept potential bursts after wake and measure them.

## 4. Track assignments, not terminal lifetimes

Use an already-running Herdr Desktop by default, or run headless explicitly. A closed Desktop stays closed; an interactive occurrence records a non-start without falling back to headless. Neither idle nor exit zero establishes success. Combine scheduled-only structured Pi reports with independent lifecycle evidence. Human input keeps work unfinished. Keep completed tabs open. Prefer a missed assignment over duplicating unknown side effects. PiVM remains the sandbox.

## 5. Local control and alerts

Start with CLI management and native macOS notifications. A dashboard and remote alerts do not justify another service, credentials or app approval for one local user. Accept that alerts cannot arrive when the Mac is off. Revisit only with a concrete unmet need.
