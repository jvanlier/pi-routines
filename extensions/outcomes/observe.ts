// Loaded explicitly on one scheduled invocation; the host prepends the exact #8 import.
import type { ExtensionAPI, ExtensionContext } from '@earendil-works/pi-coding-agent';
import { existsSync, readFileSync, realpathSync, writeFileSync, renameSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { setTimeout } from 'node:timers/promises';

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
  pi.on('session_start', async (event, ctx) => {
    const parent = ctx.sessionManager.getHeader()?.parentSession;
    const sequence = report(ctx, 'attach', { reason: event.reason, previous: event.previousSessionFile, parent });
    if (!sequence) return;
    const initial = event.reason === 'startup';
    const moving = event.reason === 'resume' && parent && parent === event.previousSessionFile;
    if (!initial && !moving) return;
    const marker = join(root, `${initial ? 'attached' : 'replacement'}-${sequence}`);
    // Host uses at most two short probes per identity check, plus bounded
    // Git and database work. The frame gate must outlast those checks.
    const deadline = Date.now() + 35_000;
    while (!stopped() && !existsSync(marker)) {
      if (Date.now() >= deadline) { report(ctx, 'missed-attachment'); return; }
      await setTimeout(20);
    }
  });
  // The replacement gate runs before the #8 session hook; the seal runs before
  // the observer's turn-end callback. These are separate evidence channels.
  outcomes(pi);
  pi.on('turn_start', (_event, ctx) => { report(ctx, 'turn-start', { turn: ++turn }); });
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
  pi.on('agent_settled', (event, ctx) => { report(ctx, 'settled', { clean: !event.aborted, moving }); });
  pi.on('ui_prompt_start', (_event, ctx) => { report(ctx, 'question'); });
  pi.on('ui_prompt_end', (_event, ctx) => { report(ctx, 'resume'); });
  pi.on('input', (event, ctx) => {
    if (event.source === 'interactive') report(ctx, 'human-input');
  });
}
