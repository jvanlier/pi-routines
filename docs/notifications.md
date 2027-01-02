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

## Offline policy and delivery interface

`notifications::decide` takes a validated `source:stem` ID, a scheduler execution ID, a classified event and the caller's UTC Unix time in seconds. An alert exposes bounded display text and the `(execution, store::Notice)` attempt key. Overlap uses the blocking execution for both the key and the display reference. The display text uses only the validated ID, numeric execution reference and fixed reasons; neither event detail nor prompts become notification text.

For #9, pass the failed transition from the same execution's durable history to `Failure::from_finalized`. A finalized non-start needs no terminal or session reference. Unresolved failures get an uncertain-stop alert, and the known Desktop-closed and startup-timeout reasons get fixed messages; unclassified failure details get a generic message. Adapters with typed interruption, timeout or uncertain-stop evidence can supply it after the lifecycle owner classifies the outcome. A genuine wait is keyed by its durable wait-entry sequence, not by the polling time. On timer or wake, use `Wait::current` with fresh execution state and its history; do not capture an episode in a timer and assume it is still active. Serialize that check and the attempt claim with wait-state changes so a resume, completion or handoff cannot race in an obsolete reminder.

`Alert::attempt` calls the claim callback before the sink. Future integration can wire the existing `Store::begin_notice` and `Store::finish_notice` methods without a new migration: only a newly inserted attempt may be sent, and a denied delivery or an attempt left pending across a crash must not be sent again. Report claim or delivery errors separately; neither changes the execution outcome or schedules a retry. The native sink must pass the text as data to a fixed script or native API. Offline tests exercise a fake sink and the existing ledger in temporary state; daemon wiring, Notification Center sender identity and authorized delivery under launchd remain unverified.

Focus modes, notification settings and sleep can prevent timely display. A successful system call is not proof the user saw it. `status`, `history` and `logs` remain authoritative. No remote or powered-off alerting.
