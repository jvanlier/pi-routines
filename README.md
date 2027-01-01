# Pi Routines

A personal scheduler for PiVM on macOS. One native Rust daemon tracks schedules in SQLite, launches interactive sessions in Herdr Desktop or runs headless, and notifies you when a task needs attention.

**Not a running scheduler yet.** `pi-routines render FILE [--at TIME]` previews a local prompt without launching anything. The library includes calendar queries, prompt preparation and durable SQLite state; the deployment examples below describe the design.

## Local development

Install `rustup`, `just` and the platform's native linker (Xcode Command Line Tools on macOS). Rustup selects the Rust version, rustfmt and Clippy pinned in `rust-toolchain.toml`. Use Cargo's default registry, crates.io. The build bundles SQLite.

Run `just check` from a clean checkout, or run the checks individually:

| Recipe       | Check                                                      |
|--------------|------------------------------------------------------------|
| `just fmt`   | Verify formatting without editing files                    |
| `just lint`  | Run Clippy on all targets with warnings denied             |
| `just build` | Build the executable using the committed lockfile          |
| `just test`  | Run locked tests, including a smoke test of the executable |

The checks need no running daemon, PiVM, credentials or private configuration. There are no live integration tests; future live tests must be opt-in. Keep local state and secrets out of Git (`state/`, `secrets/` and `.env*` files such as `.env.local` are ignored).

## Planned usage

Keep your prompts in your own Git repositories, separate from the scheduler. Deploy each repository under a short name. One daemon runs all deployed sources, even when two contain a routine with the same filename.

```sh
pi-routines deploy home ~/projects/home-routines
pi-routines deploy studio ~/projects/studio-routines
pi-routines list
pi-routines run home:journal
```

A routine is a single file, such as `routines/journal.md`:

```markdown
+++
schedule = "0 20 * * *"
cwd = "~/Documents/Journal"
max_lateness = "12h"
+++

Summarize my journal entries for {{ scheduled_date }} up to {{ scheduled_at }}.
Ask me which highlights to keep.
```

If your Mac sleeps through Wednesday evening, Thursday morning's run still uses Wednesday's cutoff. After a holiday, only the latest fresh occurrence can run. A question keeps the assignment open; a finished tab stays available for review.

See the [design index](docs/README.md), [source deployment](docs/operations.md), [routine format](docs/authoring.md) and [implementation plan](docs/plan.md).
