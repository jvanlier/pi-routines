import assert from 'node:assert/strict';
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import { setTimeout } from 'node:timers/promises';
import test from 'node:test';
import { wire } from './journal.mjs';

async function observer(t) {
  const outcome = await mkdtemp(join(tmpdir(), 'routine-observer-'));
  const root = join(outcome, 'observe');
  await mkdir(root);
  const mark = (name, value = '') => writeFile(join(root, name), value);
  t.after(async () => { await mark('finished'); await setTimeout(60); await rm(outcome, { recursive: true }); });
  await writeFile(join(outcome, 'journal.mjs'), await readFile(new URL('./journal.mjs', import.meta.url)));
  await mark('scope.json', JSON.stringify({ execution: 17 }));
  await mark('observe.mts', 'const outcomes = (pi, select) => pi.capture(select);\n' + await readFile(new URL('./observe.ts', import.meta.url), 'utf8'));
  const hooks = {};
  let replacement;
  (await import(pathToFileURL(join(root, 'observe.mts')))).default({
    on(name, callback) { hooks[name] = callback; },
    capture(select) { replacement = select; },
  });
  const frames = async () => Promise.all((await readdir(root)).filter(name => /^\d+\.json$/.test(name))
    .map(async name => JSON.parse(await readFile(join(root, name), 'utf8'))));
  return { hooks, root, mark, frames, outcome, replacement };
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

test('a rebuilt runtime arms and acknowledges a stop even when current is missing', { timeout: 5000 }, async t => {
  const { hooks, root, mark, frames, outcome, replacement } = await observer(t);
  const ctx = context(root);
  const previous = '/synthetic/old-session.jsonl';
  await mark('attached-1');
  await hooks.session_start({ reason: 'startup' }, ctx);
  hooks.tool_execution_end({ toolName: 'move_to_worktree', isError: false, result: { details: { path: root } } }, ctx);
  ctx.sessionManager.getHeader = () => ({ parentSession: previous });
  const token = 'a'.repeat(32);
  const binding = join(outcome, `binding-${token}`);
  await mkdir(binding);
  await writeFile(join(binding, 'arm.json'), JSON.stringify({ v: 1, execution: token, session: 'synthetic' }));
  await mark('replacement-3');
  let completed = false;
  const rebuilding = hooks.session_start({ reason: 'resume', previousSessionFile: previous }, ctx).then(() => { completed = true; });
  await setTimeout(60);
  assert.equal(completed, false);
  await mark('replacement-3', token);
  await rebuilding;
  const journal = {};
  wire({ on(name, callback) { journal[name] = callback; }, registerTool() {} }, {}, outcome, replacement);
  journal.session_start({ reason: 'resume' }, ctx);
  assert.deepEqual(JSON.parse(await readFile(join(binding, 'ready.json'), 'utf8')), { v: 1, execution: token, session: 'synthetic' });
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
