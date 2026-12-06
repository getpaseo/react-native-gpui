#!/usr/bin/env node
import { execFileSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import { request as httpsRequest } from 'node:https';
import os from 'node:os';
import path from 'node:path';
import { URL, fileURLToPath } from 'node:url';

const WORKFLOW_FILE = 'v8-engine.yml';
const ARTIFACT_PREFIX = 'v8-';
const RELEASE_PREFIX = '@react-native-gpui/v8@';
const RELEASE_MARKER = '.release';
const MAX_REDIRECTS = 8;
const packageRoot = path.resolve(
  path.dirname(fileURLToPath(import.meta.url)),
  '..',
);

/**
 * Where the staged V8 library and headers live. `RN_GPUI_V8_ROOT` is honoured
 * by `desktop/CMakeLists.txt`, so the downloader must write to the same root.
 */
export function v8RootFrom(env = process.env) {
  return env.RN_GPUI_V8_ROOT || packageRoot;
}

const v8Root = v8RootFrom();

const PLATFORMS = {
  'darwin-arm64': ['lib/darwin-arm64/libv8.dylib', 'include/v8.h'],
  'linux-x64': ['lib/linux-x64/libv8.so', 'include/v8.h'],
};

function usage() {
  console.log(
    [
      'Usage: node scripts/fetch-binaries.mjs [options]',
      '',
      '  (no options)          download this platform from the pinned release',
      '  --run <run-id>        download a specific workflow run',
      '  --tag <release-tag>   download v8-*.tar.gz assets from a GitHub release',
      '  --from <tar.gz|dir>   install a manually downloaded artifact',
      '  --platform <key>      limit to one of: ' +
        Object.keys(PLATFORMS).join(', '),
      '  --verify              report the binaries installed for this host',
      '  --verify --all        report every platform',
      '  --help                show this message',
    ].join('\n'),
  );
}

function parseArgs(argv) {
  const options = { mode: 'latest', platform: null };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === '--help' || arg === '-h') {
      options.mode = 'help';
    } else if (arg === '--verify') {
      options.mode = 'verify';
    } else if (arg === '--run') {
      options.mode = 'run';
      options.runId = argv[++i];
    } else if (arg === '--tag') {
      options.mode = 'tag';
      options.tag = argv[++i];
    } else if (arg === '--from') {
      options.mode = 'from';
      options.from = argv[++i];
    } else if (arg === '--platform') {
      options.platform = argv[++i];
    } else if (arg === '--all') {
      options.all = true;
    } else {
      throw new Error(`Unknown argument: ${arg}`);
    }
  }
  if (options.platform && !PLATFORMS[options.platform]) {
    throw new Error(`Unknown platform: ${options.platform}`);
  }
  return options;
}

export function selectedPlatforms(options) {
  if (options.platform) return [options.platform];
  if (options.all) return Object.keys(PLATFORMS);
  const host = `${process.platform}-${process.arch}`;
  if (!PLATFORMS[host]) {
    throw new Error(
      `No V8 binaries are defined for this host (${host}); use --platform or --all.`,
    );
  }
  return [host];
}

export function repositoryFromManifest(manifest, env = process.env) {
  if (env.RN_GPUI_V8_REPO) return env.RN_GPUI_V8_REPO;
  const repository = manifest?.repository;
  const url =
    typeof repository === 'string' ? repository : (repository?.url ?? '');
  const match = url.match(
    /^(?:git\+)?(?:https?:\/\/github\.com\/|git@github\.com:)?([^/]+\/[^/]+?)(?:\.git)?$/u,
  );
  if (!match) {
    throw new Error(
      `could not read the repository from package.json (repository: ${JSON.stringify(repository)})`,
    );
  }
  return match[1];
}

function platformDir(platform, root = v8Root) {
  return path.join(root, 'lib', platform);
}

export function recordedSource(platform, root = v8Root) {
  try {
    const text = fs.readFileSync(
      path.join(platformDir(platform, root), RELEASE_MARKER),
      'utf8',
    );
    return text.trim() || null;
  } catch {
    return null;
  }
}

export function writeRecordedSource(platform, source, root = v8Root) {
  const dir = platformDir(platform, root);
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(path.join(dir, RELEASE_MARKER), `${source}\n`);
}

export function installedState(platform, tag, root = v8Root) {
  const missing = PLATFORMS[platform].filter(
    file => !fs.existsSync(path.join(root, file)),
  );
  if (missing.length > 0) return { state: 'missing' };
  const source = recordedSource(platform, root);
  if (source === null) return { state: 'stale' };
  if (source === tag) return { state: 'current' };
  return source.startsWith(RELEASE_PREFIX)
    ? { state: 'stale' }
    : { state: 'foreign', source };
}

export function sha256File(filePath) {
  return crypto
    .createHash('sha256')
    .update(fs.readFileSync(filePath))
    .digest('hex');
}

export function verifySha256(filePath, expectedSha256) {
  if (!expectedSha256) return;
  const actual = sha256File(filePath);
  if (actual !== expectedSha256) {
    throw new Error(
      `SHA-256 mismatch for ${path.basename(filePath)}: expected ${expectedSha256}, got ${actual}`,
    );
  }
}

function verify(options) {
  let missing = 0;
  for (const platform of selectedPlatforms(options)) {
    const found = PLATFORMS[platform].filter(file =>
      fs.existsSync(path.join(v8Root, file)),
    );
    const state =
      found.length === PLATFORMS[platform].length
        ? 'ok'
        : found.length === 0
          ? 'missing'
          : `partial (${found.join(', ')})`;
    if (found.length !== PLATFORMS[platform].length) missing += 1;
    console.log(`${platform.padEnd(14)} ${state}`);
  }
  if (missing) {
    console.log(
      `\n${missing} platform(s) without binaries. Run the v8-engine workflow and install the artifacts with --from, or use --run/--tag with gh installed.`,
    );
    process.exitCode = 1;
  }
  return missing === 0;
}

function tarCommand() {
  if (process.platform !== 'win32') return 'tar';
  const systemTar = path.join(
    process.env.SystemRoot ?? 'C:\\Windows',
    'System32',
    'tar.exe',
  );
  return fs.existsSync(systemTar) ? systemTar : 'tar';
}

function extractArchive(archive, destination) {
  fs.mkdirSync(destination, { recursive: true });
  execFileSync(tarCommand(), ['-xzf', archive, '-C', destination], {
    stdio: 'inherit',
  });
}

function findPackageTrees(sourceRoot) {
  const trees = [];
  const visit = dir => {
    const hasLib = fs.existsSync(path.join(dir, 'lib'));
    const hasInclude = fs.existsSync(path.join(dir, 'include', 'v8.h'));
    if (hasLib && hasInclude) {
      trees.push(dir);
      return;
    }
    let entries;
    try {
      entries = fs.readdirSync(dir, { withFileTypes: true });
    } catch {
      return;
    }
    for (const entry of entries) {
      if (entry.isDirectory()) visit(path.join(dir, entry.name));
    }
  };
  visit(sourceRoot);
  return trees;
}

function installFrom(sourceRoot, platforms, source, root = v8Root) {
  for (const entry of fs.readdirSync(sourceRoot)) {
    if (entry.endsWith('.tar.gz') || entry.endsWith('.tgz')) {
      extractArchive(
        path.join(sourceRoot, entry),
        path.join(sourceRoot, entry.replace(/\.(tar\.gz|tgz)$/u, '')),
      );
    }
  }
  const trees = findPackageTrees(sourceRoot);
  const installed = [];
  for (const platform of platforms) {
    const libraryRel = PLATFORMS[platform][0];
    const tree = trees.find(candidate =>
      fs.existsSync(path.join(candidate, libraryRel)),
    );
    if (!tree) continue;
    const destLibDir = platformDir(platform, root);
    fs.mkdirSync(destLibDir, { recursive: true });
    fs.cpSync(path.join(tree, 'lib', platform), destLibDir, {
      recursive: true,
      force: true,
    });
    const destIncludeDir = path.join(root, 'include');
    fs.mkdirSync(destIncludeDir, { recursive: true });
    fs.cpSync(path.join(tree, 'include'), destIncludeDir, {
      recursive: true,
      force: true,
    });
    writeRecordedSource(platform, source, root);
    installed.push(platform);
  }
  if (installed.length === 0) {
    throw new Error(
      `No v8-<platform> artifacts with lib/<platform>/ and include/v8.h under ${sourceRoot}`,
    );
  }
  console.log(`Installed: ${installed.join(', ')}`);
}

function gh(args, options = {}) {
  return execFileSync('gh', args, { stdio: 'inherit', ...options });
}

function downloadFromRun(options) {
  let runId = options.runId;
  if (!runId) {
    runId = execFileSync(
      'gh',
      [
        'run',
        'list',
        '--workflow',
        WORKFLOW_FILE,
        '--status',
        'success',
        '--limit',
        '1',
        '--json',
        'databaseId',
        '--jq',
        '.[0].databaseId',
      ],
      { encoding: 'utf8' },
    ).trim();
    if (!runId) {
      throw new Error('No successful v8-engine workflow run found');
    }
  }
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'v8-binaries-'));
  console.log(`Downloading v8-engine run ${runId} into ${dir}`);
  try {
    gh(['run', 'download', runId, '--dir', dir]);
    installFrom(dir, selectedPlatforms(options), `run:${runId}`);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

function downloadFromRelease(options) {
  if (!options.tag) throw new Error('--tag needs a release tag');
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'v8-binaries-'));
  console.log(`Downloading ${options.tag} assets into ${dir}`);
  try {
    gh([
      'release',
      'download',
      options.tag,
      '--dir',
      dir,
      '--pattern',
      `${ARTIFACT_PREFIX}${options.platform ?? '*'}.tar.gz`,
      '--clobber',
    ]);
    installFrom(dir, selectedPlatforms(options), options.tag);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

function offline() {
  return (
    process.env.RN_GPUI_PREBUILT_OFFLINE === '1' ||
    process.env.CARGO_NET_OFFLINE === 'true'
  );
}

function download(url, dest, redirects = 0, headers = {}) {
  return new Promise((resolve, reject) => {
    if (redirects > MAX_REDIRECTS) {
      return reject(new Error('too many redirects'));
    }
    const parsed = new URL(url);
    const req = httpsRequest(
      parsed,
      { headers: { 'user-agent': 'react-native-gpui-v8', ...headers } },
      res => {
        if (
          res.statusCode >= 300 &&
          res.statusCode < 400 &&
          res.headers.location
        ) {
          res.resume();
          const next = new URL(res.headers.location, parsed).toString();
          const host = new URL(next).hostname;
          const keep =
            host.endsWith('github.com') ||
            host.endsWith('githubusercontent.com');
          return resolve(
            download(next, dest, redirects + 1, keep ? headers : {}),
          );
        }
        if (res.statusCode !== 200) {
          res.resume();
          return reject(new Error(`HTTP ${res.statusCode} for ${url}`));
        }
        const out = fs.createWriteStream(dest);
        res.pipe(out);
        out.on('finish', () => resolve());
        out.on('error', reject);
        res.on('error', reject);
      },
    );
    req.on('error', reject);
    req.end();
  });
}

async function downloadFromPin(options) {
  const manifest = JSON.parse(
    fs.readFileSync(path.join(packageRoot, 'package.json'), 'utf8'),
  );
  const releaseVersion = manifest.v8?.engineRelease ?? manifest.version;
  const tag = `${RELEASE_PREFIX}${releaseVersion}`;
  const repository = repositoryFromManifest(manifest);
  const wanted = selectedPlatforms(options);

  const stale = [];
  let kept = false;
  for (const platform of wanted) {
    const { state, source } = installedState(platform, tag);
    if (state === 'current') continue;
    if (state === 'foreign') {
      kept = true;
      console.log(
        `V8 binaries for ${platform} were installed from ${source}; keeping them (delete lib/${platform} to use ${tag})`,
      );
      continue;
    }
    stale.push(platform);
  }
  if (stale.length === 0) {
    if (!kept) {
      console.log(`V8 binaries for this host are installed (${tag})`);
    }
    return;
  }
  if (offline()) {
    throw new Error(
      `V8 binaries are missing or stale (${stale.join(', ')}) and offline mode is on; install them with --from or clear RN_GPUI_PREBUILT_OFFLINE.`,
    );
  }

  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'v8-binaries-'));
  try {
    for (const platform of stale) {
      const asset = manifest.v8?.assets?.[platform];
      const file = asset?.file ?? `${ARTIFACT_PREFIX}${platform}.tar.gz`;
      const archive = path.join(dir, file);
      const url = `https://github.com/${repository}/releases/download/${encodeURIComponent(tag)}/${file}`;
      const headers = { accept: 'application/octet-stream' };
      const token = process.env.GITHUB_TOKEN ?? process.env.GH_TOKEN;
      if (token) headers.authorization = `Bearer ${token}`;
      console.log(`Downloading ${url}`);
      await download(url, archive, 0, headers);
      verifySha256(archive, asset?.sha256);
    }
    installFrom(dir, stale, tag);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

function installFromPath(options) {
  if (!options.from) {
    throw new Error('--from needs an artifact archive or directory');
  }
  const source = path.resolve(options.from);
  if (!fs.existsSync(source)) throw new Error(`Not found: ${source}`);
  if (fs.statSync(source).isDirectory()) {
    installFrom(source, selectedPlatforms(options), `from:${source}`);
    return;
  }
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'v8-binaries-'));
  try {
    extractArchive(source, dir);
    installFrom(dir, selectedPlatforms(options), `from:${options.from}`);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

function main() {
  const options = parseArgs(process.argv.slice(2));
  if (options.mode === 'help') return usage();
  if (options.mode === 'verify') return verify(options);
  if (options.mode === 'from') return installFromPath(options);
  if (options.mode === 'run') return downloadFromRun(options);
  if (options.mode === 'tag') return downloadFromRelease(options);
  return downloadFromPin(options);
}

function isEntryPoint() {
  if (process.argv[1] === undefined) return false;
  const self = fs.realpathSync(fileURLToPath(import.meta.url));
  const invoked = fs.realpathSync(path.resolve(process.argv[1]));
  return self === invoked;
}

if (isEntryPoint()) {
  try {
    await main();
  } catch (error) {
    console.error(`fetch-binaries: ${error.message}`);
    process.exitCode = 1;
  }
}
