import {
  closeSync, constants, fstatSync, fsyncSync, openSync, readSync, writeFileSync,
} from 'node:fs';
import { join } from 'node:path';

const limit = 512;
const slots = 32;
const executionId = /^[a-f0-9]{32}$/;
const statuses = ['success', 'failure', 'needs_attention'];
const turnOutcomes = ['completed', 'aborted', 'error', 'unknown'];
const slot = (dir, seq) => join(dir, `event-${seq}.json`);

export function writeRecord(path, value) {
  const fd = openSync(path, 'wx', 0o600);
  try {
    writeFileSync(fd, `${JSON.stringify(value)}\n`);
    fsyncSync(fd);
  } finally {
    closeSync(fd);
  }
}

export function readRecord(path) {
  let fd;
  try {
    fd = openSync(path, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  } catch (error) {
    if (error.code === 'ENOENT') return undefined;
    throw error;
  }
  try {
    if (!fstatSync(fd).isFile()) throw new Error('not a regular record');
    const bytes = Buffer.alloc(limit + 1);
    let size = 0;
    while (size < bytes.length) {
      const count = readSync(fd, bytes, size, bytes.length - size, null);
      if (!count) break;
      size += count;
    }
    if (size > limit || bytes[size - 1] !== 10) throw new Error('invalid record frame');
    return JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(bytes.subarray(0, size)));
  } finally {
    closeSync(fd);
  }
}

export function validExecution(value) {
  return typeof value === 'string' && value.length === 32 && executionId.test(value);
}

// Single startup runtime, first assignment only. A consumed or missing arm never rearms.
export function wire(pi, resultParameters, questionParameters, dir) {
  let execution, seq = 0, turn = 0, active = false, reported = false, asked = false, closed = false;
  const emit = (kind, value = null) => {
    if (closed || !execution) return false;
    try {
      if (seq >= slots) throw new Error('journal full');
      writeRecord(slot(dir, seq), { v: 1, execution, seq, turn, kind, value });
      seq++;
      return true;
    } catch {
      closed = true; // No more writes after a partial record or transport failure.
      return false;
    }
  };
  pi.on('session_start', (event) => {
    if (event.reason !== 'startup' || execution || closed) return;
    try {
      const id = readRecord(join(dir, 'arm.json'))?.execution;
      if (!validExecution(id)) return;
      writeRecord(join(dir, 'consumed.json'), { execution: id });
      execution = id;
    } catch {
      return;
    }
    if (!emit('ready')) return;
    pi.registerTool({
      name: 'routine_result', label: 'Synthetic routine result',
      description: 'Report one synthetic status for this assignment, without any text.',
      parameters: resultParameters,
      async execute(_id, args, signal) {
        if (!active || closed || signal?.aborted) throw new Error('probe is not accepting a result');
        if (reported || !args || Object.keys(args).length !== 1 || !statuses.includes(args.status)) {
          emit('fault', 'invalid-result');
          throw new Error('invalid or repeated probe status');
        }
        if (!emit('result', args.status)) {
          throw new Error('probe is not accepting a result');
        }
        reported = true;
        return { content: [{ type: 'text', text: 'Recorded synthetic status.' }], details: {} };
      },
    });
    pi.registerTool({
      name: 'probe_question', label: 'Synthetic question',
      description: 'Open one bounded synthetic confirmation dialog for the lifecycle test.',
      parameters: questionParameters,
      async execute(_id, _args, signal, _update, ctx) {
        if (!active || closed || asked || signal?.aborted || !ctx.hasUI) throw new Error('dialog unavailable');
        asked = true;
        await ctx.ui.confirm('Synthetic probe', 'Confirm the synthetic question?', { signal, timeout: 5000 });
        return { content: [{ type: 'text', text: 'Synthetic dialog closed.' }], details: {} };
      },
    });
  });
  pi.on('turn_start', () => {
    if (!execution || closed) return;
    turn++;
    active = emit('start');
  });
  pi.on('ui_prompt_start', () => { if (active) emit('question'); });
  pi.on('message_end', ({ message }) => {
    if (active && message?.role === 'assistant' && ['aborted', 'error'].includes(message.stopReason)) {
      emit('fault', message.stopReason);
    }
  });
  pi.on('turn_end', ({ outcome }) => {
    if (active) emit('end', turnOutcomes.includes(outcome) ? outcome : 'unknown');
    active = false;
  });
  pi.on('agent_settled', ({ aborted }) => {
    emit('settled', aborted === true ? 'aborted' : aborted === false ? 'clean' : 'unknown');
    closed = true;
  });
  pi.on('session_shutdown', () => {
    emit('shutdown');
    closed = true;
  });
}

// The journal can only report on itself. `guest` must come from an independent
// observer of the specific guest process, never this mount or host launcher exit.
export function inspect(dir, execution, { guest = 'unknown', stopRequested = false } = {}) {
  let seen = false, gap = false, turn = 0, active = false, terminal;
  let report, fault, question = false;
  const result = (outcome) => ({ outcome, guest, replay: false });
  try {
    if (!validExecution(execution) || !['unknown', 'live', 'clean-exit', 'failed-exit', 'stopped'].includes(guest)) {
      throw new Error('invalid observation');
    }
    for (let seq = 0; seq < slots; seq++) {
      const record = readRecord(slot(dir, seq));
      if (record === undefined) {
        gap = true;
        continue;
      }
      if (gap || terminal || !record || Object.keys(record).length !== 6 || record.v !== 1 ||
          record.execution !== execution || record.seq !== seq ||
          record.turn !== turn + (record.kind === 'start' ? 1 : 0)) throw new Error('invalid correlation');
      const { kind, value } = record;
      if (seq === 0 && kind === 'ready' && value === null) seen = true;
      else if (!seen) throw new Error('not armed');
      else if (kind === 'start' && !active && value === null) { turn++; active = true; }
      else if (kind === 'question' && active && value === null) question = true;
      else if (kind === 'result' && active && !report && statuses.includes(value)) report = value;
      else if (kind === 'fault' && active && ['aborted', 'error', 'invalid-result'].includes(value)) fault ??= value;
      else if (kind === 'end' && active && turnOutcomes.includes(value)) {
        if (value !== 'completed') fault ??= value;
        active = false;
      } else if (kind === 'settled' && ['clean', 'aborted', 'unknown'].includes(value)) {
        if (value === 'clean' && (active || !turn)) throw new Error('missing turn boundary');
        terminal = 'settled';
        if (value !== 'clean') fault ??= value;
      } else if (kind === 'shutdown' && value === null) terminal = 'shutdown';
      else throw new Error('invalid event');
    }
  } catch {
    return result('invalid-evidence');
  }
  if (stopRequested) {
    return result(['clean-exit', 'failed-exit', 'stopped'].includes(guest) ? 'stopped' : 'stop-unconfirmed');
  }
  if (fault) return result({ aborted: 'aborted', error: 'model-error', unknown: 'unknown-turn', 'invalid-result': 'invalid-result' }[fault]);
  if (guest === 'failed-exit' || guest === 'stopped') return result('guest-exited-uncleanly');
  if (question || report === 'needs_attention') return result('needs-attention');
  if (report === 'failure') return result('reported-failure');
  if (terminal === 'settled') {
    if (!report) return result('missing-result');
    return result(guest === 'clean-exit' ? 'success' : 'provisional-success');
  }
  return result('incomplete');
}
