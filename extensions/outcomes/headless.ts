// Loaded explicitly for one headless invocation, never auto-discovered.
import type { ExtensionAPI } from '@earendil-works/pi-coding-agent';
import { writeFileSync } from 'node:fs';
import outcomes from './extension.ts';

export default function (pi: ExtensionAPI) {
  outcomes(pi);
  pi.on('session_start', (event, ctx) => {
    try {
      if (event.reason !== 'startup') throw new Error('unexpected session transition');
      const identity = { session: ctx.sessionManager.getSessionId(), pid: process.pid };
      writeFileSync(new URL('headless-ready.json', import.meta.url), JSON.stringify(identity) + '\n', {
        flag: 'wx', mode: 0o600, flush: true,
      });
    } catch {
      writeFileSync(new URL('headless-fault', import.meta.url), '', { flag: 'wx', mode: 0o600, flush: true });
    }
  });
}
