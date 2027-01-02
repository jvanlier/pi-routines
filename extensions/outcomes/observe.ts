// Loaded explicitly on one scheduled invocation; the host prepends the exact #8 import.
import type { ExtensionAPI, ExtensionContext } from '@earendil-works/pi-coding-agent';
import { existsSync, readFileSync, realpathSync, writeFileSync, renameSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { setTimeout } from 'node:timers/promises';
import { readBinding } from '../journal.mjs';

const root = dirname(fileURLToPath(import.meta.url));
const { execution } = JSON.parse(readFileSync(join(root, 'scope.json'), 'utf8'));
const key = Symbol.for(`pi-routines-observer:${root}`);
const shared = (process as any)[key] ??= { next: 1 };
const stopped = () => shared.fault || existsSync(join(root, 'finished'));

function fault(kind: 'quota' | 'frame' | 'write') {
  shared.fault = true;
  // Only marker names cross the boundary, never diagnostics, paths or prompts.
  try { writeFileSync(join(root, `fault-${kind}`), '', { flag: 'wx', mode: 0o600, flush: true }); }
  catch { /* The host still checks live scope and its deadlines. */ }
  return undefined;
}

function report(ctx: ExtensionContext, kind: string, extra = {}) {
  if (stopped()) return undefined;
  if (shared.next > 2048) return fault('quota');
  const sequence = shared.next;
  let payload;
  try {
    payload = JSON.stringify({
      sequence, kind, execution, pid: process.pid,
      session: ctx.sessionManager.getSessionId(), file: ctx.sessionManager.getSessionFile(),
      cwd: realpathSync(ctx.cwd), ...extra,
    });
  } catch { return fault('frame'); }
  if (Buffer.byteLength(payload) > 4096) return fault('quota');
  const temp = join(root, `writing-${sequence}`);
  try {
    writeFileSync(temp, payload, { flag: 'wx', mode: 0o600, flush: true });
    renameSync(temp, join(root, `${sequence}.json`));
  } catch { return fault('write'); }
  shared.next++;
  return sequence;
}

export default function (pi: ExtensionAPI) {
  let turn = 0;
  let moving = false;
  let settled = false;
  let began = false;
  let dialogs = 0;
  let stopTimer: ReturnType<typeof setInterval> | undefined;
  let replacementBinding: string | null | undefined;
  pi.on('session_start', async (event, ctx) => {
    const interrupted = () => existsSync(join(root, 'interrupt'));
    const parent = ctx.sessionManager.getHeader()?.parentSession;
    const sequence = report(ctx, 'attach', { reason: event.reason, previous: event.previousSessionFile, parent });
    const initial = event.reason === 'startup';
    const rebuilt = event.reason === 'resume' && parent && parent === event.previousSessionFile;
    if (rebuilt) replacementBinding = null;
    if ((!sequence && !initial) || (!initial && !rebuilt)) return;
    if (rebuilt) {
      turn = 0;
      moving = false;
      settled = false;
      began = false;
      dialogs = 0;
    }
    // One observer per Pi runtime. Do not retain the old context after /wt-move.
    if (shared.stopTimer) clearInterval(shared.stopTimer);
    let requested = false;
    stopTimer = setInterval(() => {
      if (stopped()) { clearInterval(stopTimer); return; }
      if (!interrupted()) return;
      try {
        if (!requested) {
          requested = true;
          ctx.abort();
        }
        // Idle alone is not proof: startup may not have submitted its initial
        // input yet, and UI or worktree handoffs can outlive a model turn.
        if (settled && !moving && !dialogs && ctx.isIdle() && !ctx.hasPendingMessages()) {
          if (report(ctx, 'interrupted')) clearInterval(stopTimer);
        }
      } catch {
        // A retired Pi context may reject calls before the replacement loads.
        // Stop this timer without claiming that the assignment stopped.
        clearInterval(stopTimer);
      }
    }, 50);
    shared.stopTimer = stopTimer;
    stopTimer.unref();
    const marker = `${initial ? 'attached' : 'replacement'}-${sequence}`;
    // Host uses at most two short probes per identity check, plus bounded
    // Git and database work. The frame gate must outlast those checks.
    const deadline = Date.now() + 35_000;
    let acknowledged = false;
    while (sequence && !stopped() && !interrupted()) {
      if (initial) {
        acknowledged = existsSync(join(root, marker));
      } else {
        // The freshly created marker may be visible before its bytes. Do
        // not use the renamed selector or fall back to the retired binding.
        try { replacementBinding = readBinding(root, marker); }
        catch { /* Wait for the scoped acknowledgement within the budget. */ }
        acknowledged = replacementBinding !== null;
      }
      if (acknowledged) break;
      if (Date.now() >= deadline) { report(ctx, 'missed-attachment'); break; }
      await setTimeout(20);
    }
    if (initial && (!acknowledged || interrupted())) {
      // Do not return control to the CLI to submit its pending initial input.
      // No request is sent to close the terminal or stop the shared VM.
      ctx.shutdown();
      await new Promise<never>(() => {});
    }
  });
  // The replacement gate runs before the #8 session hook; the seal runs before
  // the observer's turn-end callback. These are separate evidence channels.
  outcomes(pi, () => replacementBinding);
  pi.on('turn_start', (_event, ctx) => { began = true; settled = false; report(ctx, 'turn-start', { turn: ++turn }); });
  pi.on('turn_end', (event, ctx) => {
    report(ctx, 'turn-end', {
      turn, clean: event.message.role === 'assistant' && !['error', 'aborted'].includes(event.message.stopReason),
    });
  });
  pi.on('tool_execution_end', (event, ctx) => {
    if (event.toolName !== 'move_to_worktree' || event.isError) return;
    moving = true;
    // Installed Worktrunk tool returns the matched Git worktree as details.
    // No target can be inferred from its tool text, name, or branch alone.
    const target = event.result?.details?.path;
    try { report(ctx, 'move-requested', { target: typeof target === 'string' && target.startsWith('/') ? realpathSync(target) : undefined }); }
    catch { fault('frame'); }
  });
  pi.on('agent_settled', (event, ctx) => { settled = true; report(ctx, 'settled', { clean: !event.aborted, moving }); });
  pi.on('ui_prompt_start', (_event, ctx) => { dialogs++; report(ctx, 'question'); });
  pi.on('ui_prompt_end', (_event, ctx) => { dialogs = Math.max(0, dialogs - 1); report(ctx, 'resume'); });
  pi.on('input', (event, ctx) => {
    if (!began && existsSync(join(root, 'interrupt'))) return { action: 'handled' as const };
    if (event.source === 'interactive') report(ctx, 'human-input');
  });
}
