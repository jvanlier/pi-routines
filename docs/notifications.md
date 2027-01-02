# Native notifications

Use macOS Notification Center for the logged-in owner. No external account, network delivery, bot token or notification framework. First test built-in `osascript` under the actual LaunchAgent environment. Pass bounded text as data to a fixed script, never interpolate guest content into AppleScript. Verify sender identity, authorization and delivery after login. Only investigate a native app bundle if necessary for reliable delivery.

| Event                                                                                   | Action                                                                    |
|-----------------------------------------------------------------------------------------|---------------------------------------------------------------------------|
| Interactive input required                                                              | Notify immediately on entering a genuine wait, not during a worktree move |
| Still waiting after eight hours                                                         | One reminder per unresolved wait episode, on wake if still relevant       |
| Terminal failure, crash, interruption, startup or headless timeout, or unconfirmed stop | Notify with execution ID and safe reason                                  |
| First skipped tick per blocking assignment                                              | Notify once, not on subsequent overlaps                                   |
| Start, success, stale skip or confirmed user cancellation                               | Stay silent                                                               |

#13 should alert on the warm-only adapter's finalized Desktop-not-running failure even though no tab or guest session exists. Use the execution ID and sanitized reason from the durable failure event; do not retry the consumed tick. #9 records the outcome but does not send notifications.

Example: **home:journal needs input · #142** — Choose the highlights to keep. `pi-routines open 142`.

Use the CLI for navigation. Click actions are not required. Avoid prompts, transcripts, raw errors or sensitive summaries on the lock screen. Persist notification attempts by execution, event type and wait episode. Suppress stale reminders after resume or completion. Report delivery errors separately without changing the outcome or retrying agent work.

## Delivery and restart behavior

The production Desktop runner starts a separate notification worker. It checks once per second for SQLite changes or a due reminder, including after wake. It can pick up events committed just before a restart. On startup and after outages it considers only failures and skipped overlaps from the last 24 hours, so enabling alerts cannot send the entire history. Current waits have no age limit. The worker does not start or reconcile assignments. The scheduler and lifecycle writers do not wait for Notification Center. No daemon CLI, LaunchAgent or notification permissions are installed by this change.

The worker uses the existing SQLite notice ledger, with no migration. A failure is selected from its finalized transition, so the #9 Desktop-closed alert needs no tab or session. An overlap is keyed and displayed against the blocking execution. An input alert and its eight-hour reminder are keyed to the latest durable wait-entry sequence. If an outage delayed the first input alert, the reminder is due eight hours after that first attempt, not alongside it. A resume, re-entry or completion committed before the attempt claim suppresses the obsolete alert: the worker checks the episode inside the same write transaction that claims the attempt. After that commit the alert is in flight and cannot be recalled. A handoff without a genuine wait does not produce an alert.

Only a newly committed attempt may invoke the sink. Denied delivery, timeout and a crash after the claim all consume the attempt; restart never resends it. The sink invokes `/usr/bin/osascript` with fixed source and passes the bounded message as a separate argument after `--`. The message contains only the qualified routine ID (long components are abbreviated), numeric execution reference and a fixed reason. Sender errors are reported separately without changing execution state or retrying agent work. The ledger records sender exit success, not whether the user saw the notification.

## Live verification gate — blocked pending authorization

On an authorized, logged-in Mac, run an embedding of `interactive::runner::run` under a disposable LaunchAgent in that user's GUI domain with fresh private SQLite state and a synthetic-only source. Use a manual invocation whose prompt begins with `@synthetic-path` so it records a terminal non-start without launching Desktop or PiVM. Confirm a single visible Notification Center entry with the qualified synthetic ID, matching execution reference and safe failure reason; record the actual sender name and its existing authorization. Compare with the ledger and unchanged execution history. Restart the disposable job against the same state without triggering a new run and confirm no second delivery. Remove the disposable job and its test state after the check. If authorization is missing or delivery or sender identity cannot be verified, leave the gate blocked; do not change permissions or install another sender. No live notification or launchd test was performed.

Focus modes, notification settings and sleep can prevent timely display. A successful system call is not proof the user saw it. `status`, `history` and `logs` remain authoritative. No remote or powered-off alerting.
