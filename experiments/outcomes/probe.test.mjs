import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtempSync, rmSync, symlinkSync, unlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { inspect, readRecord, wire, writeRecord } from './protocol.mjs';

const execution = 'a'.repeat(32);
const cli = fileURLToPath(new URL('./probe.mjs', import.meta.url));
const run = (...args) => execFileSync(process.execPath, [cli, ...args], { encoding: 'utf8' }).trim();
function fixture(t) {
  const dir = mkdtempSync(join(tmpdir(), 'pi-outcomes-unit-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}
function runtime(dir, reason = 'startup') {
  const hooks = new Map(), tools = new Map();
  const fire = (name, event = {}) => hooks.get(name)(event);
  wire({ on: (name, cb) => hooks.set(name, cb), registerTool: (tool) => tools.set(tool.name, tool) }, {}, {}, dir);
  fire('session_start', { reason });
  return { fire, tools, report: (status) => tools.get('routine_result').execute('synthetic', { status }) };
}
function clean(fire) {
  fire('turn_end', { outcome: 'completed' });
  fire('agent_settled', { aborted: false });
}

test('unique fixtures, bounded correlated report, fresh inspector, no rearm', async (t) => {
  const root = run('prepare');
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const second = run('prepare');
  t.after(() => rmSync(second, { recursive: true, force: true }));
  assert.notEqual(root, second);
  const id = readRecord(join(root, 'expected.json')).execution;
  assert.notEqual(id, readRecord(join(second, 'expected.json')).execution);
  const dir = join(root, 'workspace');
  const { fire, report } = runtime(dir);
  await assert.rejects(() => report('success'), /not accepting/);
  fire('turn_start');
  await report('success');
  assert.equal(JSON.parse(run('inspect', root)).outcome, 'incomplete');
  clean(fire);
  assert.deepEqual(JSON.parse(run('inspect', root)), { outcome: 'provisional-success', guest: 'unknown', replay: false });
  assert.equal(inspect(dir, id, { guest: 'clean-exit' }).outcome, 'success');
  assert.equal(inspect(dir, id, { guest: 'failed-exit' }).outcome, 'guest-exited-uncleanly');
  fire('turn_start');
  await assert.rejects(() => report('success'), /not accepting/);
  assert.equal(runtime(dir, 'resume').tools.size, 0);
  assert.equal(runtime(dir).tools.size, 0);
  assert.equal(inspect(dir, readRecord(join(second, 'expected.json')).execution).outcome, 'invalid-evidence');
});

test('unarmed and resumed runtimes register no tools', (t) => {
  const dir = fixture(t);
  assert.equal(runtime(dir).tools.size, 0);
  writeRecord(join(dir, 'arm.json'), { execution });
  assert.equal(runtime(dir, 'resume').tools.size, 0);
  assert.equal(readRecord(join(dir, 'consumed.json')), undefined);
});

for (const [scenario, outcome] of [
  ['missing-result', 'missing-result'], ['question', 'needs-attention'], ['abort', 'aborted'],
  ['late-model-error', 'model-error'], ['shutdown', 'incomplete'], ['unknown-turn', 'unknown-turn'],
  ['lost-turn-end', 'invalid-evidence'], ['conflicting-result', 'invalid-result'],
  ['invalid-status', 'invalid-result'], ['unknown-settle', 'unknown-turn'],
]) {
  test(scenario, async (t) => {
    const dir = fixture(t);
    writeRecord(join(dir, 'arm.json'), { execution });
    const { fire, report, tools } = runtime(dir);
    fire('turn_start');
    if (!['missing-result', 'invalid-status'].includes(scenario)) await report('success');
    if (scenario === 'question') {
      await tools.get('probe_question').execute('', {}, undefined, undefined, { hasUI: true, ui: {
        confirm: () => { fire('ui_prompt_start', { title: 'not persisted' }); return false; },
      } });
      clean(fire);
    } else if (scenario === 'conflicting-result') {
      await assert.rejects(() => report('failure'), /repeated/);
      clean(fire);
    } else if (scenario === 'invalid-status') {
      await assert.rejects(() => report('bogus'), /invalid/);
      clean(fire);
    } else if (scenario === 'unknown-settle') {
      fire('turn_end', { outcome: 'completed' });
      fire('agent_settled');
    } else if (scenario === 'abort') fire('agent_settled', { aborted: true });
    else if (scenario === 'shutdown') fire('session_shutdown');
    else if (scenario === 'lost-turn-end') fire('agent_settled', { aborted: false });
    else if (scenario === 'late-model-error') {
      fire('turn_end', { outcome: 'completed' });
      fire('turn_start');
      fire('message_end', { message: { role: 'assistant', stopReason: 'error', errorMessage: 'not persisted' } });
      fire('turn_end', { outcome: 'error' });
      fire('turn_start'); // A later successful retry does not erase the error.
      clean(fire);
    } else if (scenario === 'unknown-turn') {
      fire('turn_end');
      fire('agent_settled', { aborted: false });
    } else clean(fire);
    assert.equal(inspect(dir, execution).outcome, outcome);
  });
}

for (const scenario of ['wrong turn', 'gap', 'oversize', 'partial', 'symlink']) {
  test(`invalid journal: ${scenario}`, async (t) => {
    const dir = fixture(t);
    writeRecord(join(dir, 'arm.json'), { execution });
    const { fire, report } = runtime(dir);
    fire('turn_start');
    await report('success');
    clean(fire);
    const path = join(dir, 'event-2.json');
    const record = readRecord(path);
    unlinkSync(path);
    if (scenario === 'wrong turn') writeRecord(path, { ...record, turn: 123 });
    if (scenario === 'oversize') writeFileSync(path, ' '.repeat(513));
    if (scenario === 'partial') writeFileSync(path, '{');
    if (scenario === 'symlink') symlinkSync('event-0.json', path);
    assert.equal(inspect(dir, execution).outcome, 'invalid-evidence');
  });
}

test('journal exhaustion cannot supply an implicit settle', async (t) => {
  const dir = fixture(t);
  writeRecord(join(dir, 'arm.json'), { execution });
  const { fire, report } = runtime(dir);
  fire('turn_start');
  await report('success');
  for (let i = 0; i < 32; i++) {
    fire('turn_end', { outcome: 'completed' });
    fire('turn_start');
  }
  clean(fire);
  assert.equal(readRecord(join(dir, 'event-32.json')), undefined);
  assert.equal(inspect(dir, execution, { guest: 'clean-exit' }).outcome, 'incomplete');
});

test('forced interruption leaves durable prefix without proving guest termination', { timeout: 5000 }, async (t) => {
  const dir = fixture(t);
  writeRecord(join(dir, 'arm.json'), { execution });
  const child = spawn(process.execPath, ['--input-type=module', '-e', `
    import { wire } from ${JSON.stringify(new URL('./protocol.mjs', import.meta.url).href)};
    const hooks = new Map();
    let report;
    wire({ on: (key, fn) => hooks.set(key, fn), registerTool: tool => { report ??= tool; } }, {}, {}, process.argv[1]);
    hooks.get('session_start')({ reason: 'startup' });
    hooks.get('turn_start')();
    await report.execute('', { status: 'success' });
    process.send('written');
    setInterval(() => {}, 1000);
  `, dir], { stdio: ['ignore', 'ignore', 'inherit', 'ipc'] });
  t.after(() => child.kill('SIGKILL'));
  const exited = once(child, 'exit');
  const message = once(child, 'message');
  assert.equal(await Promise.race([message.then(([value]) => value), exited.then(() => 'early exit')]), 'written');
  child.kill('SIGKILL');
  assert.deepEqual(await exited, [null, 'SIGKILL']);
  assert.equal(inspect(dir, execution).outcome, 'incomplete');
  assert.deepEqual(inspect(dir, execution, { stopRequested: true }), { outcome: 'stop-unconfirmed', guest: 'unknown', replay: false });
  assert.equal(inspect(dir, execution, { stopRequested: true, guest: 'stopped' }).outcome, 'stopped');
  assert.equal(runtime(dir).tools.size, 0);
});
