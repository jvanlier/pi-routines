// Read-only preflight for the opt-in scheduler example. Never starts Desktop or PiVM.
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { pathToFileURL } from 'node:url';

const [fixture, pivm, mode] = process.argv.slice(1);
assert(['approved-fixture', 'native-trust'].includes(mode));
if (mode === 'native-trust') {
  // Refuse the normal account before checking any Pi or login paths.
  assert.equal(execFileSync('/usr/bin/id', ['-un'], { encoding: 'utf8' }).trim(), 'pi-routines-fixture');
  assert.equal(process.env.HOME, '/Users/pi-routines-fixture');
  assert.equal(fs.realpathSync.native(process.env.HOME), process.env.HOME);
}
const root = fs.realpathSync.native(fixture);
const suffix = path.basename(root).match(/^pi-routines-desktop\.([a-zA-Z0-9]+)$/)?.[1];
assert(suffix && root === fixture && path.dirname(root) === '/private/tmp');
assert.equal(fs.lstatSync(root).mode & 0o077, 0);
const cwd = path.join(root, 'main');
assert.equal(fs.realpathSync.native(cwd), cwd);
const marker = path.join(cwd, 'README.md');
assert(fs.lstatSync(marker).isFile());
assert.equal(fs.readFileSync(marker, 'utf8'), `Synthetic Desktop fixture ${suffix}. No external repositories or data.\n`);
const common = path.join(root, '.git');
assert.equal(fs.realpathSync.native(common), common);
for (const name of ['main', 'move-a', 'move-b']) {
  const worktree = path.join(root, name);
  const pointer = path.join(worktree, '.git');
  const metadata = path.join(common, 'worktrees', name);
  assert.equal(fs.realpathSync.native(worktree), worktree);
  assert.equal(fs.realpathSync.native(metadata), metadata);
  assert(fs.lstatSync(pointer).isFile());
  assert.equal(fs.readFileSync(pointer, 'utf8').trimEnd(), `gitdir: ${metadata}`);
}
const skill = path.join(cwd, '.pi/skills/desktop-fixture/SKILL.md');
assert.equal(fs.realpathSync.native(skill), skill);
assert.equal(crypto.createHash('sha256').update(fs.readFileSync(skill)).digest('hex'),
  '31c56952ee37b4091da5edbf67444347b505a0c578f8901a8a41bb4fb77b181a');
const git = (cwd, ...args) => execFileSync('/usr/bin/git', ['-C', cwd, ...args], {
  env: { PATH: '/usr/bin:/bin', HOME: path.join(root, 'git-home'), GIT_CONFIG_GLOBAL: '/dev/null', GIT_CONFIG_NOSYSTEM: '1' },
  encoding: 'utf8', timeout: 5000,
});
const expected = [root, cwd, path.join(root, 'move-a'), path.join(root, 'move-b')].sort();
assert.equal(git(cwd, 'rev-parse', '--path-format=absolute', '--git-common-dir').trim(), common);
assert.equal(git(cwd, 'config', '--local', '--get', 'core.hooksPath').trim(), '/dev/null');
assert.equal(git(cwd, 'remote').trim(), '');
assert.deepEqual(git(cwd, 'worktree', 'list', '--porcelain', '-z').split('\0')
  .filter(line => line.startsWith('worktree ')).map(line => line.slice(9)).sort(), expected);
const revision = git(cwd, 'rev-parse', 'HEAD');
for (const worktree of expected.filter(entry => entry !== root)) {
  assert.equal(fs.realpathSync.native(worktree), worktree);
  assert.equal(git(worktree, 'rev-parse', 'HEAD'), revision);
  assert.equal(git(worktree, 'status', '--porcelain'), '');
}
assert.deepEqual(git(cwd, 'ls-tree', '-r', '--name-only', 'HEAD').trim().split('\n'), ['.pi/skills/desktop-fixture/SKILL.md', 'README.md']);
assert.equal(fs.realpathSync.native(pivm), pivm);
assert.equal(path.basename(pivm), 'pivm');
const lib = path.join(path.dirname(pivm), '../lib');
const load = name => import(pathToFileURL(path.join(lib, name)).href);
const { HOME, vmName, vmPaths, BASE_FILE, HANDOFFS_DIR, SHARED_DIR, LIMA_HOME } = await load('paths.mjs');
const { mountRoot, validateMount } = await load('workdir.mjs');
const { baseInputs } = await load('build.mjs');
const { supervisorVersion } = await load('version.mjs');
const { vmMounts } = await load('mounts.mjs');
assert.equal(supervisorVersion(), 'fac8aa9ed1c1', 'unreviewed PiVM supervisor');
assert.equal(JSON.parse(fs.readFileSync(BASE_FILE)).inputs, baseInputs(), 'PiVM base requires maintenance');
assert.equal(mountRoot(cwd), root);
validateMount(root, HOME);
const instance = vmName(root);
const vm = vmPaths(instance);
for (const disposable of [vm.dir, path.join(LIMA_HOME, instance), vm.handoffs, path.join(root, '.scheduler-probe-used')]) {
  assert.equal(fs.lstatSync(disposable, { throwIfNoEntry: false }), undefined, 'fixture or VM already used');
}
const mounts = vmMounts(root, vm, true);
assert.deepEqual(mounts, [root, vm.agent, SHARED_DIR, vm.config].map((location, index) => ({
  location, mountPoint: location, writable: index !== 3,
})), 'unreviewed mount plan or guest path mapping');
let move = null;
if (mode === 'native-trust') {
  const { CONTEXT_FILES } = await load('prepare-agent-dir.mjs');
  const absent = filename => assert.equal(fs.lstatSync(filename, { throwIfNoEntry: false }), undefined, 'non-fixture config or context in isolated trust scope');
  const contents = (dir, expected) => {
    assert.equal(fs.realpathSync.native(dir), dir);
    assert.deepEqual(fs.readdirSync(dir).sort(), expected);
  };
  contents(path.join(HOME, '.pi'), ['agent']);
  contents(path.join(HOME, '.pi/agent'), ['settings.json']);
  const settings = path.join(HOME, '.pi/agent/settings.json');
  assert(fs.lstatSync(settings).isFile());
  assert.deepEqual(JSON.parse(fs.readFileSync(settings, 'utf8')), { defaultProjectTrust: 'ask' });
  assert.equal(fs.realpathSync.native(SHARED_DIR), SHARED_DIR);
  assert.deepEqual(fs.readdirSync(SHARED_DIR), [], 'native trust fixture must not share login state');
  for (const filename of ['.agents', '.gitconfig', '.gitconfig-private', '.config/git', '.config/nvim', '.config/worktrunk', '.config/uv', '.pivm/config.json', '.pivm/allow.txt', '.handoffs']) {
    absent(path.join(HOME, filename));
  }
  for (let dir = cwd;; dir = path.dirname(dir)) {
    for (const context of CONTEXT_FILES) absent(path.join(dir, context));
    if (path.dirname(dir) === dir) break;
  }
} else {
  move = path.join(HOME, '.pi/agent/extensions/worktree-move/index.ts');
  assert.equal(crypto.createHash('sha256').update(fs.readFileSync(move)).digest('hex'),
    '26a77d3161d7b6b4c253a3364283f9ef63b60c9f3a72a60011e746ebeb2aa7a6', 'unreviewed move tool result contract');
}
console.log(JSON.stringify({ cwd, common, instance, lima_home: LIMA_HOME, move, suffix,
  host_mounts: mounts.map(mount => mount.location), guest_mounts: mounts.map(mount => mount.mountPoint),
  session_root: path.join(vm.agent, 'sessions'), excluded_handoff_mount: HANDOFFS_DIR,
}));
