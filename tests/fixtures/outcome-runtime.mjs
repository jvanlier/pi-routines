// Fake Pi callbacks around the shipped writer. No model, VM or host Pi process.
import { createInterface } from 'node:readline';
import { dirname, join } from 'node:path';
import { pathToFileURL } from 'node:url';

const dir = dirname(process.argv[2]);
let hooks, tools, active, context;

async function start({ session = 'session-fixture', reason = 'startup', restored = false, load = true }) {
  hooks = new Map();
  tools = new Map();
  active = ['unrelated_tool'];
  context = { sessionManager: {
    getSessionId: () => session,
    getEntries: () => restored ? [{ type: 'message' }] : [],
  } };
  if (load) {
    const { wire } = await import(pathToFileURL(join(dir, 'journal.mjs')));
    wire({
      on: (name, handler) => hooks.set(name, handler),
      registerTool: (tool) => { tools.set(tool.name, tool); active.push(tool.name); },
      getActiveTools: () => active,
      setActiveTools: (names) => { active = names; },
    }, {}, dir);
  }
  await hooks.get('session_start')?.({ reason }, context);
}

for await (const line of createInterface({ input: process.stdin, crlfDelay: Infinity })) {
  const { event, ...args } = JSON.parse(line);
  if (event === 'startup') await start(args);
  else if (event === 'report') {
    const tool = tools.get('routine_result');
    try {
      await tool.execute('synthetic-call', args, undefined, undefined, context);
      console.log(JSON.stringify({ submitted: true }));
    } catch {
      console.log(JSON.stringify({ submitted: false }));
    }
    continue;
  } else {
    await hooks.get(event)?.(args, context);
  }
  console.log(JSON.stringify({ active, registered: tools.has('routine_result') }));
}
