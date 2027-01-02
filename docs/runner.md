# Persistence and launch boundaries

The native daemon owns scheduling and direct macOS launch. Its SQLite ledger and control socket live together in a private user directory (see [foreground setup](operations.md#foreground-daemon-setup)). The control protocol checks the connected local peer UID, and the ledger lock prevents concurrent daemon ownership. The mounted guest outcome protocol is separate: it cannot invoke local control commands or write scheduling records.

## SQLite contract

| Logical record | Minimum evidence                                                                                                                               |
|----------------|------------------------------------------------------------------------------------------------------------------------------------------------|
| Routine        | Source alias and filename stem, committed template snapshot and source revision, activation and last handled schedule checkpoint               |
| Execution      | Unique ID, trigger kind, reference instant and timezone, prompt digest, status, launch intent, terminal/session references and unresolved flag |
| Event          | Execution, sequence, turn, timestamp, transition and bounded sanitized detail                                                                  |
| Notification   | Execution, type, wait episode if relevant and delivery state                                                                                   |

Bind each source alias to its canonical Git common directory in private state. Scope checkpoints, overlap, history and deployment transactions to the source and routine name. Store the source commit on each execution. Two sources with identical filenames and ticks must not suppress each other. Namespacing does not isolate OS credentials, mounts or the shared database; use only mutually trusted sources. Never expose another source's templates or state to guests.

Keep the schema small. Enforce unique scheduled occurrences by routine and absolute tick. Give manual assignments distinct identities even for the same reference time. Preserve the schedule checkpoint beyond history cleanup to prevent replay after clock changes. Never identify an assignment solely by a PID, tab name or session file path.

1. In a short transaction reject duplicate occurrences, check active status OR unresolved flag for the same routine and record either a skipped tick or an exclusive start claim. Advance schedule state consistently with the decision. Serialize races between manual and scheduled requests. Manual claims leave the schedule checkpoint untouched.
2. Validate the exact rendered input and persist intent **before** invoking Herdr or PiVM. Do not hold a database transaction open through a process launch. If persistence fails, do not launch.
3. Attach observed terminal, process and session evidence. Accept only correlated transitions, ignore duplicates and persist finalization before notifying. Store references rather than full conversations or raw prompt content.
4. Reconcile incomplete evidence on restart. SQLite cannot make external side effects transactional. A crash after intent is not permission to replay. See [recovery](lifecycle.md).

### Store implementation boundary

`src/store.rs` accepts validated, complete definition records and a canonical Git common directory supplied by the caller. It opens only the private database. The source generation protects a claim against a concurrent redeploy between reading the definition and dispatch. A schedule or timezone change resets the activation cutoff, not the handled-tick high-water mark. Manual claims leave both unchanged.

The scheduler renders from the cached deployed definition, then rechecks wall time under the SQLite writer lock and checks generation, activation, checkpoint and overlap in the same transaction. A renderable start commits the claim, intent, digest and exact template inputs together. The inputs preserve local offsets and fractional manual cutoffs without archiving the rendered prompt. Older and digest-only intents have no archived context; their seconds-resolution `reference_at` does not recover lost precision.

A failed render records bounded evidence without authorizing launch: the routine filename, line and a bare undefined variable name when available, never the template excerpt, context values or engine debug output. A manual failure returns the execution ID for looking up this evidence. The lower-level store also supports separate claim and authorization; only a newly committed intent permits the initial launch. On restart, reconcile `unsettled` assignments before scheduling. The store persists ordered evidence, finalization and notification attempts, but does not judge guest correlation or liveness, render prompts, send notifications or start sessions.

The [interactive host wrapper](sessions.md#candidate-one-shot-host-wrapper) separates create intent from a one-shot release of prompt bytes. The release is recorded in the existing execution row, not a second durable authority. It is not evidence that the guest received the prompt, and loss after release retains same-routine exclusion until independently reconciled. Schema version 4 keeps both render context and wrapper redemption; upgrading either earlier version-3 layout preserves archived context and never restores a spent grant. The caller must provide a verified `GuestScope`; the foreground CLI uses only explicit owner-supplied scopes from private host state and does not install a launcher or register a service.

Schema version 5 fences the external dispatch against queued cancellation and stores the original host scope and guest identity in the private ledger. Legacy intent rows migrate conservatively: no new fence is invented. Recovery never uses today's routine cwd to pick a replacement VM. The guest identity records the original Lima instance directory generation and the independently observed guest boot, PID and start ticks. A replaced instance or failed transport is inconclusive; a verified different boot within the same instance, missing PID, reused PID or zombie establishes that the original process is gone. Resolution commits the audit and exclusion change together only if no intervening evidence changed the execution.

## Trust boundaries

- Trust the single user, reviewed routine files and executable. PiVM remains the sandbox, not a substitute for reviewing prompts with authenticated tools. Do not add a separate agent permission framework.
- Validate IDs, sizes, existing directories, symlink targets and supported options. Keep prompts as data and pass arguments without shell interpolation. Do not expose a generic host command endpoint or allow guest events to choose executables, paths or links.
- Separate local user control from guest reporting. A guest can provide bounded evidence only for its own assignment. Monitor process loss independently. Verify the selected transport across PiVM and worktree changes.
- Keep state, credentials and logs outside guest-visible mounts, including repository root mounts. Restrict permissions on the database, sidecars, backups and socket. Redact prompts, transcripts, tokens and sensitive tool output from logs and notifications.
