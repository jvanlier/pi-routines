# Authoring and scheduling

Each external config repository holds UTF-8 `routines/<name>.md` files. The stable ID is `source:name`. Source aliases and filename stems use lowercase ASCII letters, digits, underscores and hyphens. Renaming creates a new identity. `home:journal` and `studio:journal` are independent. See [deployment](operations.md). No registration, paired prompt file or Python interpreter. The examples are proposals, not deployed routines.

## Interactive journal summary

`routines/journal.md` in the `home` source:

```markdown
+++
schedule = "0 18 * * 1-5"
cwd = "~/Documents/Journal"
slot = "strong"
max_lateness = "24h"
+++

Summarize my journal entries for {{ scheduled_date }} up to {{ scheduled_at }}.
Ask me which highlights to keep.
```

A deterministic prompt does not guarantee the agent's data sources support historical queries. The interactive launcher forwards `slot = "strong"` as `--slot strong` once. It does not verify which model or resources Pi actually loaded; inspect the run before adjusting a future schedule.

## Headless check

`routines/documentation-check.md`:

```markdown
+++
schedule = "0 10 * * 1"
timezone = "Europe/Amsterdam"
cwd = "~/projects/recipe-book"
interactive = false
max_lateness = "48h"
+++

Review documentation against code changes from {{ previous_scheduled_at }}
inclusive to {{ scheduled_at }} exclusive. Summarize mismatches with file references.
```

A weekly reading digest can reference `{{ scheduled_week }}`. Put multi-step instructions in a prompt or skill.

## File contract

- Require a `+++` TOML header with `schedule` (five fields: minute, hour, day of month, month, weekday; Unix OR when both day fields are restricted, including stepped day fields such as `*/2`) and `cwd`, followed by a nonempty Markdown body. Expand `~` on the host; use exactly the requested directory.
- Defaults: `timezone = "Europe/Amsterdam"`, `interactive = true`, `space = "Routines"`, `max_lateness = "8h"`. Optional `slot` (`cheap`, `balanced`, `strong`, `auto`, `review`) and `enable` (unique names from `web`, `browser`, `databricks`, `subagents`, or `["none"]` alone) use normal Pi defaults when omitted. These are [requests to Pi](sessions.md#candidate-scoped-rebuild-evidence-and-readiness), not verified selections. Name interactive tabs from the routine and occurrence. No arbitrary shell hooks.
- Headless `timeout` defaults to `"4h"` from first work. Allow a positive duration override for headless routines only. Startup has a separate fixed ten-minute limit. Interactive work and human waits have no hard runtime limit.
- Reject unknown fields, invalid cron expressions, timezones and durations when loading a definition. Check template syntax offline; report undefined variables when evaluating the prompt, before any launch. Report filename and location where possible. Treat `render` output as potentially sensitive.
- Local Neovim Tree-sitter probes recognized `+++` TOML and Markdown body captures. No custom editor integration required. This does not guarantee schema completion or Jinja highlighting.

## Rendering contract

Use [MiniJinja](https://github.com/mitsuhiko/minijinja) in Rust with strict undefined handling. Derive dates in the routine timezone from the original scheduled instant, not the launch clock. Persist that context and a prompt digest for diagnosis. Reuse the renderer for preview and execution.

| Variable                | Example for a Wednesday digest launched Thursday morning |
|-------------------------|----------------------------------------------------------|
| `scheduled_at`          | `2026-07-15T18:00:00+02:00`                              |
| `scheduled_date`        | `2026-07-15`                                             |
| `scheduled_week`        | `2026-W29` (ISO week-year)                               |
| `previous_scheduled_at` | `2026-07-14T18:00:00+02:00`                              |
| `timezone`              | `Europe/Amsterdam`                                       |

The preceding tick is not the last success. `previous_scheduled_at` is the latest tick strictly before the reference instant, even off schedule. A Monday weekday digest follows Friday, not Sunday. Do not infer coverage of a missed fortnight. Keep actual launch time in history, separate from the cutoff. Off-tick references preserve fractional seconds when present, so a tick in the same second can still be strictly earlier. No date arithmetic filters or historical success cursor required initially.

`run ID` is a new manual assignment with the invocation instant as reference. `run ID --at 2026-07-15T18:00` overrides that instant for one assignment only. Interpret offset-free inputs in the routine timezone. A numeric offset must agree with the routine's timezone: for an ambiguous local time use the offset of the intended occurrence (in Amsterdam, `2026-10-25T02:30+02:00` or `2026-10-25T02:30+01:00`). A nonexistent local time has no valid offset. Use RFC 3339 with seconds and `Z` to specify an absolute UTC instant. Manual runs bypass freshness and never advance the schedule checkpoint. A tick arriving during an active manual run is still skipped for overlap by the scheduler. `render FILE` uses its invocation time just like `run ID`; pass the same `--at` and definition to both for an identical preview. `render` reads local files and labels their origin; `run` uses only the deployed snapshot. The preview is not a deployment.

Implemented at P5: `render FILE [--at TIME]` writes the prompt to stdout and identifies its local file on stderr. Scheduled and manual execution use the same Rust prompt preparation API; dispatch and the deployed `run` command are later milestones.

## Latest-only scheduling

On reconciliation consider only the most recent tick at or before now. Use an absolute instant for identity and elapsed lateness. At the age limit the tick is still eligible. Skip older ticks, active-routine conflicts and handled occurrences without queueing. Never enumerate a holiday's worth of missed runs. Recheck eligibility at dispatch. Record a skipped tick once so finishing an earlier run cannot resurrect it.

| Situation                                            | Expected result                                     |
|------------------------------------------------------|-----------------------------------------------------|
| Weekday 09:00 briefing, four-hour limit, login 09:15 | Launch once; restarting at 09:20 does not repeat it |
| Same briefing at 15:00 or Saturday                   | Stale; no launch                                    |
| Two weeks away, Monday 10:00                         | Monday only                                         |
| Wednesday digest missed, Thursday 08:30              | Wednesday 18:00 cutoff, not Thursday                |
| Both Wednesday and Thursday missed, Thursday 18:30   | Thursday only                                       |

If the clock jumps forward and the scheduler consumes a future tick, correcting the clock does not rewind that routine's checkpoint. The scheduler reports the qualified ID, checkpoint and earliest next eligible tick when it sees wall time behind the checkpoint. Automatic scheduling waits for a tick beyond that checkpoint; a deliberate manual run is still possible if no assignment blocks it.

Before enabling real schedules, test first discovery (including newly added files), edits around a tick, backward clock changes and both Amsterdam DST transitions. First deployment and schedule/timezone changes start with the next tick after activation; unchanged schedules retain checkpoints. For DST, skip nonexistent wall times and run a repeated wall time once, at its earlier instant. Preserve established schedules across restarts. Confirm chosen cron library behaviour rather than assuming it.
