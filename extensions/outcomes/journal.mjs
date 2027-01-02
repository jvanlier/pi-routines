import {
  closeSync, constants, fstatSync, fsyncSync, lstatSync,
  openSync, readSync, writeFileSync,
} from 'node:fs';
import { join } from 'node:path';

const LIMIT = 512;
const TURNS = 64;
const TOOL = 'routine_result';
const statuses = ['success', 'failure', 'needs_attention'];
const id = (value) => typeof value === 'string' && /^[a-zA-Z0-9_-]{1,128}$/.test(value);

function readText(path, limit) {
  const fd = openSync(path, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  try {
    if (!fstatSync(fd).isFile()) throw new Error('invalid arm');
    const bytes = Buffer.alloc(limit + 1);
    let size = 0;
    while (size < bytes.length) {
      const count = readSync(fd, bytes, size, bytes.length - size, null);
      if (!count) break;
      size += count;
    }
    if (size > limit) throw new Error('invalid arm');
    return new TextDecoder('utf-8', { fatal: true }).decode(bytes.subarray(0, size));
  } finally {
    closeSync(fd);
  }
}

function exclusive(path, bytes) {
  const fd = openSync(path, 'wx', 0o600);
  try {
    writeFileSync(fd, bytes);
    fsyncSync(fd);
  } finally {
    closeSync(fd);
  }
}

export function readBinding(root, name = 'current') {
  const selected = readText(join(root, name), 32);
  return /^[0-9a-f]{32}$/.test(selected) ? selected : null;
}

export function wire(pi, parameters, root, replacementBinding) {
  let dir, execution, session, turn = 0, active = false, closed = false, result, retry = false;
  const close = () => {
    if (closed) return;
    closed = true;
    active = false;
    if (execution) pi.setActiveTools(pi.getActiveTools().filter((name) => name !== TOOL));
  };
  const notDisarmed = () => {
    try {
      lstatSync(join(dir, 'disarmed'));
    } catch (error) {
      if (error.code === 'ENOENT') return true;
    }
    return false;
  };
  const enabled = () => {
    if (closed) return false;
    if (notDisarmed()) return true;
    close();
    return false;
  };
  const emit = (name, value) => {
    try {
      exclusive(join(dir, name), `${JSON.stringify({ v: 1, execution, ...value })}\n`);
      return true;
    } catch {
      close();
      return false;
    }
  };
  const armRuntime = (ctx, allowInitial) => {
    if (execution || closed) return;
    try {
      const replacement = replacementBinding?.();
      const selected = replacement === undefined ? readBinding(root) : replacement;
      if (!selected) return;
      dir = join(root, `binding-${selected}`);
      if (!lstatSync(dir).isDirectory() || !notDisarmed()) return;
      const arm = JSON.parse(readText(join(dir, 'arm.json'), LIMIT));
      if (Object.keys(arm).length !== 3 || arm.v !== 1 || arm.execution !== selected ||
          (arm.session !== null && !id(arm.session))) return;
      session = ctx.sessionManager.getSessionId();
      if (!id(session) || (arm.session === null
        ? replacement !== undefined || !allowInitial || ctx.sessionManager.getEntries().some((entry) => entry.type === 'message')
        : arm.session !== session)) return;
      exclusive(join(dir, 'consumed'), '');
      execution = arm.execution;
    } catch {
      return;
    }
    if (!emit('ready.json', { session })) return;
    pi.registerTool({
      name: TOOL,
      label: 'Routine result',
      description: 'Report the outcome of this assignment (once per attempt). Use a short summary without secrets.',
      parameters,
      async execute(_id, args, signal, _update, context) {
        if (!active || !enabled() || signal?.aborted || context.sessionManager.getSessionId() !== session) {
          throw new Error('Routine reporting is not armed for this turn.');
        }
        if (result !== 'no_result' || !args || Object.keys(args).length !== 2 || !statuses.includes(args.status) ||
            typeof args.summary !== 'string' || !args.summary.trim() || Buffer.byteLength(args.summary) > 256 ||
            /\p{Cc}/u.test(args.summary)) {
          result = 'invalid';
          throw new Error('Invalid or repeated routine result.');
        }
        result = args.status;
        // Tool arguments can be in Pi's own transcript. Never copy the summary
        // to the mounted channel or the host scheduler's state.
        if (!emit(`report-${turn}.json`, { turn, result })) throw new Error('Routine reporting channel unavailable.');
        return { content: [{ type: 'text', text: 'Routine result submitted.' }], details: {} };
      },
    });
  };
  pi.on('session_start', (event, ctx) => {
    if (!['startup', 'resume', 'reload'].includes(event.reason)) return;
    armRuntime(ctx, event.reason === 'startup');
    retry = !execution && !closed;
  });
  pi.on('before_agent_start', (_event, ctx) => {
    if (retry) {
      retry = false;
      // A handoff selector can arrive just after the runtime rebuild. Only a
      // session-bound, unused replacement can activate on this second check.
      armRuntime(ctx, false);
    }
    if (execution) enabled();
  });
  pi.on('turn_start', () => {
    if (!execution || !enabled()) return;
    if (active || ++turn > TURNS) return close();
    active = true;
    result = 'no_result';
  });
  pi.on('tool_execution_end', (event) => {
    // Pi can reject malformed arguments before calling execute().
    if (active && event.toolName === TOOL && event.isError) result = 'invalid';
  });
  pi.on('turn_end', () => {
    if (!active || !enabled()) return;
    active = false;
    emit(`turn-${turn}.json`, { turn, result });
  });
  pi.on('session_shutdown', close);
}
