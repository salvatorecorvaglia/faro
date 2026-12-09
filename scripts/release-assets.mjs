import { createHash } from 'node:crypto';
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  readFileSync,
  statSync,
  writeFileSync,
} from 'node:fs';
import { basename, join } from 'node:path';
import { pathToFileURL } from 'node:url';

const platforms = [
  'darwin-aarch64',
  'darwin-x86_64',
  'linux-x86_64',
  'linux-aarch64',
  'windows-x86_64',
];
const sha256 = (path) => createHash('sha256').update(readFileSync(path)).digest('hex');
const safeName = (name) =>
  typeof name === 'string' &&
  basename(name) === name &&
  !/[\\/]/.test(name) &&
  !['.', '..'].includes(name);
const updaterFile = (platform, files) => {
  const suffixes = platform.startsWith('darwin')
    ? ['.app.tar.gz']
    : platform.startsWith('linux')
      ? ['.AppImage', '.AppImage.tar.gz']
      : ['.msi.zip', '.msi', '.nsis.zip', '.exe'];
  return suffixes.map((suffix) => files.find((file) => file.name.endsWith(suffix))).find(Boolean);
};

export function stage({ paths, platform, version, commit, signed, output }) {
  if (!platforms.includes(platform) || !/^[a-f0-9]{40}$/.test(commit))
    throw new Error('Invalid build identity');
  mkdirSync(output, { recursive: true });
  const sources = new Set(
    paths.flatMap((path) => (existsSync(`${path}.sig`) ? [path, `${path}.sig`] : [path])),
  );
  const files = [];
  for (const source of sources) {
    if (!statSync(source).isFile()) continue;
    let name = basename(source);
    if (name.includes('.app.tar.gz')) {
      const arch = platform === 'darwin-aarch64' ? 'aarch64' : 'x86_64';
      name = name.replace('.app.tar.gz', `_${arch}.app.tar.gz`);
    }
    if (!safeName(name) || files.some((file) => file.name === name))
      throw new Error(`Duplicate or unsafe asset: ${name}`);
    copyFileSync(source, join(output, name));
    files.push({ name, sha256: sha256(join(output, name)) });
  }
  if (!files.length) throw new Error('No installer artifacts produced');
  const manifest = { platform, version, commit, signed, files };
  if (signed) {
    const updater = updaterFile(platform, files);
    if (!updater || !files.some((file) => file.name === `${updater.name}.sig`))
      throw new Error(`Missing signed updater for ${platform}`);
  }
  writeFileSync(
    join(output, `manifest-${platform}.json`),
    `${JSON.stringify(manifest, null, 2)}\n`,
  );
  return manifest;
}
export function prepare({
  directory,
  version,
  commit,
  repository,
  notes = '',
  date = new Date().toISOString(),
}) {
  const manifests = platforms.map((platform) =>
    JSON.parse(readFileSync(join(directory, `manifest-${platform}.json`), 'utf8')),
  );
  const seen = new Set();
  for (const manifest of manifests) {
    if (
      !platforms.includes(manifest.platform) ||
      seen.has(manifest.platform) ||
      manifest.version !== version ||
      manifest.commit !== commit
    )
      throw new Error('Artifact version, commit or platform mismatch');
    seen.add(manifest.platform);
    for (const file of manifest.files) {
      if (!safeName(file.name) || sha256(join(directory, file.name)) !== file.sha256)
        throw new Error(`Invalid artifact: ${file.name}`);
    }
  }
  if (manifests.some((m) => m.signed) && !manifests.every((m) => m.signed))
    throw new Error('Mixed signed and unsigned installers');
  const published = manifests.flatMap((m) => m.files.map((file) => file.name));
  if (new Set(published).size !== published.length) throw new Error('Colliding installer names');
  if (manifests.every((m) => m.signed)) {
    const feed = { version, notes, pub_date: date, platforms: {} };
    for (const manifest of manifests) {
      const file = updaterFile(manifest.platform, manifest.files);
      if (!file || !manifest.files.some((f) => f.name === `${file.name}.sig`))
        throw new Error('Updater signature missing');
      const signature = readFileSync(join(directory, `${file.name}.sig`), 'utf8').trim();
      if (!signature) throw new Error('Empty updater signature');
      feed.platforms[manifest.platform] = {
        signature,
        url: `https://github.com/${repository}/releases/download/v${version}/${encodeURIComponent(file.name)}`,
      };
      for (const candidate of manifest.files) {
        if (!manifest.files.some((entry) => entry.name === `${candidate.name}.sig`)) continue;
        const bundle = candidate.name.endsWith('.app.tar.gz')
          ? 'app'
          : /\.AppImage(?:\.tar\.gz)?$/.test(candidate.name)
            ? 'appimage'
            : /\.msi(?:\.zip)?$/.test(candidate.name)
              ? 'msi'
              : /(?:\.exe|\.nsis\.zip)$/.test(candidate.name)
                ? 'nsis'
                : null;
        if (!bundle) continue;
        const scopedSignature = readFileSync(
          join(directory, `${candidate.name}.sig`),
          'utf8',
        ).trim();
        if (!scopedSignature) throw new Error('Empty updater signature');
        feed.platforms[`${manifest.platform}-${bundle}`] = {
          signature: scopedSignature,
          url: `https://github.com/${repository}/releases/download/v${version}/${encodeURIComponent(candidate.name)}`,
        };
      }
    }
    writeFileSync(join(directory, 'latest.json'), `${JSON.stringify(feed, null, 2)}\n`);
    published.push('latest.json');
  }
  writeFileSync(
    join(directory, 'SHA256SUMS'),
    `${published
      .sort()
      .map((name) => `${sha256(join(directory, name))}  ${name}`)
      .join('\n')}\n`,
  );
  return published;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  if (process.argv[2] === 'stage') {
    stage({
      paths: JSON.parse(process.env.ARTIFACT_PATHS),
      platform: process.env.UPDATER_PLATFORM,
      output: 'release-assets',
      version: process.env.APP_VERSION,
      commit: process.env.GITHUB_SHA,
      signed: process.env.UPDATER_SIGNED === 'true',
    });
  } else if (process.argv[2] === 'prepare') {
    const version = process.env.GITHUB_REF_NAME.replace(/^v/, '');
    if (
      process.env.GITHUB_REF_NAME !== `v${version}` ||
      JSON.parse(readFileSync('package.json')).version !== version
    )
      throw new Error('Tag/version mismatch');
    const lines = readFileSync('CHANGELOG.md', 'utf8').split(/\r?\n/);
    const start = lines.findIndex(
      (line) => line === `## [${version}]` || line.startsWith(`## [${version}] - `),
    );
    const end = lines.findIndex((line, index) => index > start && /^## /.test(line));
    const notes =
      start < 0
        ? ''
        : lines
            .slice(start + 1, end < 0 ? undefined : end)
            .join('\n')
            .trim();
    prepare({
      directory: 'release-assets',
      version,
      commit: process.env.GITHUB_SHA,
      repository: process.env.GITHUB_REPOSITORY,
      notes,
    });
  } else {
    throw new Error('Expected stage or prepare');
  }
}
