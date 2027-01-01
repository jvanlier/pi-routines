# Project handoff

Personal, design-only project until implementation is requested. Read the [design](docs/README.md), [decisions](docs/decisions.md) and [plan](docs/plan.md). Record observed evidence separately from proposed behaviour. Do not install dependencies, enable routines, change PiVM or register services during planning.

Use Worktrunk task worktrees, SSH and draft PRs. Prefer `just` and `prek`. Use crates.io, pin the Rust toolchain and commit `Cargo.lock` when implementing.

This repository contains the scheduler, documentation and synthetic fixtures only. Keep real config repositories, machine-specific source paths, prompts, credentials, runtime state and transcripts out of it. Never inspect or deploy private sources as part of tests. No built-in source names or checkout paths.

One Rust daemon, SQLite, one Markdown file per routine and one PiVM session per assignment. Always key routines by source and filename stem. Use Herdr Desktop, delegate worktree moves to Pi, and never automatically repeat a possibly executed prompt. Idle and exit zero alone are not success.
