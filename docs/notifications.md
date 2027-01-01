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

Focus modes, notification settings and sleep can prevent timely display. A successful system call is not proof the user saw it. `status`, `history` and `logs` remain authoritative. No remote or powered-off alerting.
