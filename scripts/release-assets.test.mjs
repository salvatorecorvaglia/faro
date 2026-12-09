import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { prepare, stage } from './release-assets.mjs';

test('stages and verifies installers on all platforms and rejects changed assets', (context) => {
  const root = mkdtempSync(join(tmpdir(), 'faro-release-test-'));
  context.after(() => rmSync(root, { force: true, recursive: true }));
  const output = join(root, 'staged');
  const version = '1.3.2';
  const commit = 'a'.repeat(40);
  const variants = {
    'darwin-aarch64': 'Faro.app.tar.gz',
    'darwin-x86_64': 'Faro.app.tar.gz',
    'linux-x86_64': 'Faro_amd64.AppImage',
    'linux-aarch64': 'Faro_arm64.AppImage',
    'windows-x86_64': 'Faro.msi',
  };
  for (const [platform, filename] of Object.entries(variants)) {
    const directory = join(root, platform);
    mkdirSync(directory);
    const path = join(directory, filename);
    writeFileSync(path, platform);
    writeFileSync(`${path}.sig`, `signature for ${platform}`);
    stage({ paths: [path], platform, version, commit, signed: true, output });
  }
  const options = { directory: output, version, commit, repository: 'example/faro' };
  const assets = prepare(options);
  assert.ok(assets.includes('Faro_aarch64.app.tar.gz'));
  assert.ok(assets.includes('Faro_x86_64.app.tar.gz'));
  const feed = JSON.parse(readFileSync(join(output, 'latest.json'), 'utf8'));
  assert.equal(feed.platforms['windows-x86_64'].signature, 'signature for windows-x86_64');
  writeFileSync(join(output, 'Faro.msi'), 'changed asset');
  assert.throws(() => prepare(options), /Invalid artifact/);
});
