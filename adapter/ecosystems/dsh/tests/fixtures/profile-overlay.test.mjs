import assert from 'node:assert/strict';
import { existsSync, mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { spawnSync } from 'node:child_process';
import test from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';

const fixtureDirectory = fileURLToPath(new URL('.', import.meta.url));
const defaultDshRoot = fileURLToPath(new URL(
  '../../../../../../dsh-releases/0.3.0-rc.4',
  import.meta.url,
));
const dshRoot = resolve(process.env.AIOS_DSH_ROOT ?? defaultDshRoot);
const cli = join(dshRoot, 'node_modules/@deepseek-ai/dsh/lib/bin.js');

test('sdk-minimal overlay composes native B services and disables B tool-fs', {
  skip: existsSync(cli) ? false : 'DSH release is not installed',
}, async () => {
  const home = mkdtempSync(join(tmpdir(), 'unified-adapter-dsh-profile-'));
  try {
    const overlay = join(fixtureDirectory, 'sdk-minimal.patch.yml');
    const result = spawnSync(process.execPath, [
      cli,
      '--profile',
      'sdk-minimal',
      '--patch',
      overlay,
      '--dump-config',
    ], {
      encoding: 'utf8',
      env: {
        ...process.env,
        AIOS_DSH_ROOT: dshRoot,
        DSH_HOME: home,
      },
      timeout: 30_000,
    });
    assert.equal(result.status, 0, `${result.stdout}\n${result.stderr}`);

    const require = createRequire(join(dshRoot, 'package.json'));
    const includeEntry = pathToFileURL(
      require.resolve('@deepseek-ai/cordis-plugin-include'),
    ).href;
    const { parseEntryYaml } = await import(includeEntry);
    const entries = parseEntryYaml(result.stdout);
    const byId = new Map(entries.map(entry => [entry.id, entry]));

    assert.equal(byId.get('tool-fs').disabled, true);
    assert.deepEqual(byId.get('tool-registry-native').config.allow, ['read', 'bash']);
    assert.equal(byId.get('filesystem').name, '@deepseek-ai/dsh-fs-local');
    assert.equal(byId.get('working-directory').name, '@deepseek-ai/dsh-working-directory');
    assert.equal(byId.get('system-prompt').name, '@deepseek-ai/dsh-system-prompt');
    assert.equal(byId.get('tools').name, '@deepseek-ai/dsh-tools');

    const standin = byId.get('dsh-standin');
    const mock = byId.get('mock-llm');
    const standinPath = resolve(fixtureDirectory, '../../node/standin-plugin.mjs');
    const mockPath = resolve(fixtureDirectory, 'mock-llm.mjs');
    assert.equal(standin.name, pathToFileURL(standinPath).href);
    assert.equal(mock.name, pathToFileURL(mockPath).href);
    assert.equal(standin.config.version, '1');
    assert.equal(mock.config.script.offset, 1);
    assert.ok(existsSync(standinPath));
    assert.ok(existsSync(mockPath));

    const source = readFileSync(overlay, 'utf8');
    assert.doesNotMatch(source, /name:\s*['"]?@deepseek-ai\/dsh-tool-fs/);
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
});
