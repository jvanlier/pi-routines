import assert from 'node:assert/strict';
import { mkdtemp, readFile, readdir, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import { setTimeout } from 'node:timers/promises';
import test from 'node:test';

async function observer(t) {
  const root = await mkdtemp(join(tmpdir(), 'routine-observer-'));
  const mark = (name, value = '') => writeFile(join(root, name), value);
  t.after(async () => { await mark('finished'); await setTimeout(60); await rm(root, { recursive: true }); });
  await mark('scope.json', JSON.stringify({ execution: 17 }));
  await mark('observe.mts', 'const outcomes = () => {};\n' + await readFile(new URL('./observe.ts', import.meta.url), 'utf8'));
  const hooks = {};
  (await import(pathToFileURL(join(root, 'observe.mts')))).default({ on(name, callback) { hooks[name] = callback; } });
  const frames = async () => Promise.all((await readdir(root)).filter(name => /^\d+\.json$/.test(name))
    .map(async name => JSON.parse(await readFile(join(root, name), 'utf8'))));
  return { hooks, root, mark, frames };
}

function context(root) {
  return {
    cwd: root,
    sessionManager: { getHeader: () => ({}), getSessionId: () => 'synthetic', getSessionFile: () => '/synthetic/session.jsonl' },
    idle: true,
    pending: false,
    aborted: 0,
    closed: false,
    isIdle() { return this.idle; },
    hasPendingMessages() { return this.pending; },
    abort() { this.aborted++; },
    shutdown() { this.closed = true; },
  };
}

test('interrupt acknowledges only after settle, no dialog and no queued work', { timeout: 5000 }, async t => {
  const { hooks, root, mark, frames } = await observer(t);
  const ctx = context(root);
  await mark('attached-1');
  await hooks.session_start({ reason: 'startup' }, ctx);
  ctx.idle = false;
  hooks.turn_start({}, ctx);
  hooks.ui_prompt_start({}, ctx);
  await mark('interrupt');
  while (ctx.aborted === 0) await setTimeout(20);
  assert.ok(!(await frames()).some(frame => frame.kind === 'interrupted'));
  ctx.pending = true;
  ctx.idle = true;
  hooks.agent_settled({ aborted: true }, ctx);
  await setTimeout(100);
  assert.ok(!(await frames()).some(frame => frame.kind === 'interrupted'));
  hooks.ui_prompt_end({}, ctx);
  ctx.pending = false;
  while (!(await frames()).some(frame => frame.kind === 'interrupted')) await setTimeout(20);
  assert.equal(ctx.aborted, 1);
  assert.equal(ctx.closed, false);
});

test('a rebuilt runtime can acknowledge a stop on the new worktree', { timeout: 5000 }, async t => {
  const { hooks, root, mark, frames } = await observer(t);
  const ctx = context(root);
  const previous = '/synthetic/old-session.jsonl';
  await mark('attached-1');
  await hooks.session_start({ reason: 'startup' }, ctx);
  hooks.tool_execution_end({ toolName: 'move_to_worktree', isError: false, result: { details: { path: root } } }, ctx);
  ctx.sessionManager.getHeader = () => ({ parentSession: previous });
  await mark('replacement-3');
  await hooks.session_start({ reason: 'resume', previousSessionFile: previous }, ctx);
  hooks.turn_start({}, ctx);
  await mark('interrupt');
  while (ctx.aborted === 0) await setTimeout(20);
  hooks.agent_settled({ aborted: true }, ctx);
  while (!(await frames()).some(frame => frame.kind === 'interrupted')) await setTimeout(20);
  assert.equal(ctx.closed, false);
});

test('a delayed initial runtime does not release a pending prompt after stop', async t => {
  const { hooks, root, mark, frames } = await observer(t);
  const ctx = context(root);
  await mark('interrupt');
  let released = false;
  void hooks.session_start({ reason: 'startup' }, ctx).then(() => { released = true; });
  assert.equal(ctx.closed, true);
  assert.equal(released, false);
  assert.deepEqual(hooks.input({ source: 'interactive' }, ctx), { action: 'handled' });
  assert.ok(!(await frames()).some(frame => frame.kind === 'interrupted'));
});
