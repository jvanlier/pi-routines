// Disposable probe only. The driver prepends an import of this assignment's
// exact #8 loader. No terminal output, transcript contents or prompts are read.
import type { ExtensionAPI, ExtensionContext } from '@earendil-works/pi-coding-agent';
import { createHash } from 'node:crypto';
import { existsSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { setTimeout } from 'node:timers/promises';

const root = dirname(fileURLToPath(import.meta.url));
const config = JSON.parse(readFileSync(join(root, 'scope.json'), 'utf8'));
const key = Symbol.for(`pi-routines-fixture:${root}`);
const shared = (process as any)[key] ??= { next: 1 };

function report(ctx: ExtensionContext, kind: string, extra = {}) {
  if (existsSync(join(root, 'finished'))) return;
  if (shared.next > 48) throw new Error('fixture observations exhausted');
  const sequence = shared.next++;
  writeFileSync(join(root, `${sequence}.json`), `${JSON.stringify({
    sequence, kind, execution: config.execution, pid: process.pid,
    session: ctx.sessionManager.getSessionId(), file: ctx.sessionManager.getSessionFile(),
    cwd: ctx.cwd, ...extra,
  })}\n`, { flag: 'wx', mode: 0o600, flush: true });
}

export default function (pi: ExtensionAPI) {
  let turn = 0;
  let moving = false;
  pi.on('session_start', async (event, ctx) => {
    const parent = ctx.sessionManager.getHeader()?.parentSession;
    report(ctx, 'attach', { reason: event.reason, previous: event.previousSessionFile, parent });
    if (event.reason !== 'resume' || !parent || parent !== event.previousSessionFile) return;
    // Register the gate ahead of the #8 hook. The fixture does not inject a
    // continuation; the normal Pi-owned worktree command does that itself.
    const deadline = Date.now() + 8_000;
    while (!existsSync(join(root, 'replacement-published'))) {
      if (Date.now() >= deadline) {
        report(ctx, 'missed-replacement');
        return;
      }
      await setTimeout(20);
    }
  });
  outcomes(pi);
  pi.on('turn_start', (_event, ctx) => report(ctx, 'turn-start', { turn: ++turn }));
  pi.on('tool_execution_end', (event, ctx) => {
    if (event.toolName === 'move_to_worktree' && !event.isError) {
      moving = true;
      report(ctx, 'move-requested');
    }
  });
  // The #8 turn-end hook was registered first; its file seal is available.
  pi.on('turn_end', (event, ctx) => report(ctx, 'turn-end', {
    turn, clean: event.message.role === 'assistant' && !['error', 'aborted'].includes(event.message.stopReason),
  }));
  pi.on('agent_settled', (event, ctx) => report(ctx, 'settled', { clean: !event.aborted, moving }));
  pi.on('ui_prompt_start', (_event, ctx) => report(ctx, 'question'));
  pi.on('ui_prompt_end', (_event, ctx) => report(ctx, 'resume'));
  pi.on('message_start', (event, ctx) => {
    if (event.message.role !== 'user') return;
    const content = event.message.content;
    const text = typeof content === 'string' ? content : content.length === 1 && content[0].type === 'text' ? content[0].text : '';
    const digest = createHash('sha256').update(text).digest('hex');
    const kind = digest === config.digest ? 'initial-input' : text.startsWith('[worktree-move] ') ? 'continuation' : 'other-input';
    report(ctx, kind);
  });
}