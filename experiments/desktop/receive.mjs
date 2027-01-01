// An inert receiver for the Desktop reattachment probe. Copy it into the fixture root.
import { appendFileSync, readFileSync } from 'node:fs';

const [route, boundary, payload, ...extra] = process.argv.slice(2);
if (!['argv', 'task-boundary'].includes(route) || boundary !== '--') {
  process.exitCode = 2;
} else {
  const expected = readFileSync(new URL(`prompts/${route}.txt`, import.meta.url), 'utf8');
  appendFileSync(new URL(`${route}.starts.jsonl`, import.meta.url), `${JSON.stringify({ exact: payload === expected && extra.length === 0, pid: process.pid })}\n`, { mode: 0o600 });
  setTimeout(() => {}, 600_000);
}
