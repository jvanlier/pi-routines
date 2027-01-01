# Pi Routines

A personal scheduler for PiVM on macOS. One native Rust daemon tracks schedules in SQLite, launches interactive sessions in Herdr Desktop or runs headless, and notifies you when a task needs attention.

**Design only.** There is no executable or installer yet.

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
