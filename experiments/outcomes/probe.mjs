import { randomBytes } from 'node:crypto';
import { copyFileSync, mkdirSync, mkdtempSync, realpathSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, dirname, join, resolve } from 'node:path';
import { inspect, readRecord, writeRecord } from './protocol.mjs';

// No launcher, network listener, Pi imports, private configuration, or automatic cleanup.
try {
  const tmp = realpathSync(tmpdir());
  const [command, root, ...extra] = process.argv.slice(2);
  if (command === 'prepare' && root === undefined) {
    const fixture = mkdtempSync(join(tmp, 'pi-outcomes-'));
    const mount = join(fixture, 'workspace');
    mkdirSync(mount, { mode: 0o700 });
    for (const name of ['extension.ts', 'protocol.mjs']) {
      copyFileSync(new URL(name, import.meta.url), join(mount, name));
    }
    const execution = randomBytes(16).toString('hex');
    writeRecord(join(fixture, 'expected.json'), { execution });
    writeRecord(join(mount, 'arm.json'), { execution });
    console.log(fixture); // Local operator use only; omit the path from published evidence.
  } else if (command === 'inspect' && root && extra.length === 0) {
    const fixture = resolve(root);
    const mount = join(fixture, 'workspace');
    if (dirname(fixture) !== tmp || !basename(fixture).startsWith('pi-outcomes-') ||
        realpathSync(fixture) !== fixture || realpathSync(mount) !== mount) throw new Error('not a fixture');
    const { execution } = readRecord(join(fixture, 'expected.json'));
    const observation = inspect(mount, execution);
    console.log(JSON.stringify(observation));
    if (observation.outcome === 'invalid-evidence') process.exitCode = 1;
  } else {
    console.error('Usage: node probe.mjs prepare | inspect <fixture-root>');
    process.exitCode = 2;
  }
} catch {
  console.error('Outcome probe could not prepare or inspect the disposable fixture.');
  process.exitCode = 1;
}
