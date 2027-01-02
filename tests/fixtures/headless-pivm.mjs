#!/usr/bin/env node
// Synthetic PiVM/Lima subprocesses. No sockets, Pi, private reads or VM operations.
import { existsSync, readFileSync, writeFileSync } from 'node:fs';
import { basename, dirname, join } from 'node:path';
import { spawnSync } from 'node:child_process';
import { createInterface } from 'node:readline';

const session = 'synthetic-session';
if (basename(process.argv[1]) === 'limactl') {
  const args = process.argv.slice(2);
  if (!args.includes('--start=false') || !args.includes('--tty=false')) process.exit(2);
  const terminated = join(process.env.LIMA_HOME, 'guest-terminated');
  if (args.includes('/usr/bin/python3')) {
    if (!args.includes('synthetic-cancellable') || args.slice(-3).join(' ') !== '42 00000000-0000-0000-0000-000000000001 1234') process.exit(1);
    writeFileSync(terminated, 'original guest\n', { flag: 'wx' });
    process.exit(0);
  }
  if (args.at(-1) === '1234') {
    if (args.includes('synthetic-boot-loss')) {
      const [shell, flags, script, ...rest] = args.slice(args.indexOf('--') + 1);
      if (shell !== '/bin/sh' || flags !== '-ec') process.exit(1);
      const proc = join(process.env.LIMA_HOME, 'synthetic-proc');
      const probe = spawnSync(shell, [flags, script.replaceAll('/proc', proc), ...rest], { stdio: 'inherit' });
      process.exit(probe.status ?? 1);
    }
    if (args.includes('synthetic-cancellable')) {
      console.log(existsSync(terminated) ? 'stopped' : 'running');
      process.exit(0);
    }
    if (args.includes('synthetic-unknown')) process.exit(1);
    if (args.includes('synthetic-delayed')) {
      try {
        writeFileSync(join(process.env.LIMA_HOME, 'first-probe'), '', { flag: 'wx' });
        console.log('running');
        process.exit(0);
      } catch (error) {
        if (error.code !== 'EEXIST') throw error;
      }
    }
    console.log(args.includes('synthetic-live') ? 'running' : 'stopped');
  } else {
    // Like /proc/<pid>/cwd, the fixture's cwd is the mount root without a trailing slash.
    const [cwd, , , workspace] = args.slice(-5);
    console.log(cwd === workspace ? '00000000-0000-0000-0000-000000000001:1234' : 'mismatch');
  }
  process.exit(0);
}

const args = process.argv.slice(2);
if (args.slice(0, 5).join(' ') !== '--no-handoffs --mode rpc --no-approve -e') process.exit(3);
if (Object.keys(process.env).some(key => /^(HERDR_|PIVM_HERDR_)/.test(key))) process.exit(4);
if (args.slice(6).join(' ') !== '--slot balanced --enable none') process.exit(5);
const root = dirname(args[5]);
const workspace = dirname(root);
const scenario = readFileSync(join(workspace, 'scenario'), 'utf8');
const binding = readFileSync(join(root, 'current'), 'utf8');
const journal = join(root, `binding-${binding}`);
const file = join(dirname(workspace), 'sessions', 'synthetic.jsonl');
const record = (name, data) => writeFileSync(join(journal, `${name}.json`), JSON.stringify({ v: 1, execution: binding, ...data }) + '\n');
const emit = data => console.log(JSON.stringify(data));
if (scenario === 'trust' || scenario === 'tty') {
  process.stderr.write(scenario === 'trust' ? 'Trust project folder? synthetic-private' : 'Error: a TTY is required');
  // Stay alive so the adapter must recognize a bare prompt, not just wait for exit.
  setInterval(() => {}, 1000);
} else {
  writeFileSync(join(root, 'headless-ready.json'), JSON.stringify({ pid: 42, session }) + '\n');
  record('ready', { session });
  for await (const line of createInterface({ input: process.stdin })) {
    const request = JSON.parse(line);
    const response = { type: 'response', command: request.type, id: request.id, success: true };
    if (request.type === 'get_state') {
      emit({ ...response, data: { sessionId: scenario === 'foreign' ? 'foreign-session' : session, sessionFile: file, isStreaming: false, isCompacting: false, messageCount: 0, pendingMessageCount: 0 } });
    } else if (request.type === 'prompt') {
      if (request.message !== 'Synthetic prompt\nSecond line\n') process.exit(6);
      writeFileSync(join(workspace, 'delivery-count'), 'one\n', { flag: 'a' });
      writeFileSync(file, 'synthetic-private evidence\n');
      emit({ ...response, data: { disposition: 'started' } });
      emit({ type: 'turn_start' });
      if (scenario === 'blocked') continue;
      if (scenario === 'question') {
        emit({ type: 'extension_ui_request', method: 'confirm', message: 'synthetic-private' });
        continue;
      }
      if (scenario === 'crash') process.kill(process.pid, 'SIGKILL');
      if (scenario === 'malformed') {
        console.log('synthetic-private, not JSON');
        continue;
      }
      let turn = 1;
      if (scenario === 'retry') {
        record('turn-1', { turn, result: 'no_result' });
        emit({ type: 'turn_end', message: { role: 'assistant', stopReason: 'error' } });
        emit({ type: 'agent_end', willRetry: true });
        emit({ type: 'agent_start' });
        emit({ type: 'turn_start' });
        turn++;
      }
      const result = scenario === 'missing' ? 'no_result' : scenario === 'invalid' ? 'invalid' : scenario === 'attention' ? 'needs_attention' : scenario === 'reported-failure' ? 'failure' : 'success';
      if (result !== 'no_result' && result !== 'invalid') {
        record(`report-${turn}`, { turn, result });
        emit({ type: 'tool_execution_end', toolName: 'routine_result', isError: false });
      }
      record(`turn-${turn}`, { turn, result });
      emit({ type: 'turn_end', message: { role: 'assistant', stopReason: scenario === 'abort' ? 'aborted' : 'stop' } });
      if (scenario === 'large') emit({ type: 'agent_end', messages: ['synthetic-private'.repeat(150_000)] });
      emit({ type: 'agent_settled', aborted: scenario === 'settle-abort' });
      if (scenario === 'extra-turn') emit({ type: 'turn_start' });
      if (scenario === 'rebind') writeFileSync(join(root, 'headless-fault'), '');
    } else {
      process.exit(7);
    }
  }
  if (scenario === 'nonzero') process.exitCode = 17;
}
