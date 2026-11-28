#!/usr/bin/env node
// Packs @react-native-gpui/{cli,codegen,core,hermes} from HEAD together with
// the pinned modules from scripts/modules-pin.json and publishes them as a
// paseo-<N> GitHub release on the origin repository.
//
// Usage:
//   npm run release -- [--dry-run] [--tag paseo-N] [--out <dir>]

import { execFileSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const repoRoot = path.resolve(
  path.dirname(fileURLToPath(import.meta.url)),
  '..',
);
const RUNTIME_PACKAGES = ['cli', 'codegen', 'core', 'hermes'];

function run(command, args, options = {}) {
  return execFileSync(command, args, {
    encoding: 'utf8',
    shell: process.platform === 'win32' && command === 'npm',
    ...options,
  });
}

function git(args, cwd = repoRoot) {
  return run('git', args, { cwd, stdio: ['ignore', 'pipe', 'pipe'] }).trim();
}

function parseArgs(argv) {
  const parsed = { dryRun: false, tag: null, out: null };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === '--dry-run') parsed.dryRun = true;
    else if (arg === '--tag') parsed.tag = argv[++i] ?? null;
    else if (arg === '--out') parsed.out = path.resolve(argv[++i]);
    else throw new Error(`Unknown option: ${arg}`);
  }
  if (parsed.tag !== null && !/^paseo-\d+$/.test(parsed.tag)) {
    throw new Error(`Tag must match paseo-<N>, got "${parsed.tag}"`);
  }
  return parsed;
}

function parseGitHubRepo(remoteUrl) {
  const match = remoteUrl.match(
    /(?:github\.com[:/])([^/]+\/[^/.]+?)(?:\.git)?$/,
  );
  if (!match) {
    throw new Error(
      `Cannot parse GitHub owner/repo from remote "${remoteUrl}"`,
    );
  }
  return match[1];
}

function readModulesPin() {
  const pinPath = path.join(repoRoot, 'scripts', 'modules-pin.json');
  const pin = JSON.parse(fs.readFileSync(pinPath, 'utf8'));
  if (!pin.repository || !/^[0-9a-f]{40}$/.test(pin.commit ?? '')) {
    throw new Error(`${pinPath} must set repository and a 40-char commit SHA`);
  }
  if (!Array.isArray(pin.packages) || pin.packages.length === 0) {
    throw new Error(`${pinPath} must list at least one module package`);
  }
  return pin;
}

function nextPaseoTag(ghRepo) {
  let maxNumber = 0;
  const noteTag = tag => {
    const match = /^paseo-(\d+)$/.exec(tag);
    if (match) maxNumber = Math.max(maxNumber, Number(match[1]));
  };

  const releasesJson = run(
    'gh',
    [
      'release',
      'list',
      '--repo',
      ghRepo,
      '--limit',
      '1000',
      '--json',
      'tagName',
    ],
    { cwd: repoRoot, stdio: ['ignore', 'pipe', 'pipe'] },
  );
  for (const entry of JSON.parse(releasesJson)) noteTag(entry.tagName);

  const remoteTags = git([
    'ls-remote',
    '--tags',
    'origin',
    'refs/tags/paseo-*',
  ]);
  for (const line of remoteTags.split('\n').filter(Boolean)) {
    const ref = line.split(/\s+/)[1] ?? '';
    const tag = ref.replace(/^refs\/tags\//, '').replace(/\^\{\}$/, '');
    noteTag(tag);
  }

  return `paseo-${maxNumber + 1}`;
}

function assertReadyToRelease(ghRepo, tag) {
  if (git(['status', '--porcelain']).length > 0) {
    throw new Error(
      'Working tree has uncommitted changes; commit or stash first.',
    );
  }
  const branch = git(['branch', '--show-current']);
  if (branch !== 'main') {
    throw new Error(
      `Releases must be cut from main (current: ${branch || 'detached'}).`,
    );
  }
  git(['fetch', 'origin', 'main']);
  const head = git(['rev-parse', 'HEAD']);
  const upstream = git(['rev-parse', 'origin/main']);
  if (head !== upstream) {
    throw new Error(
      `HEAD (${head.slice(0, 8)}) differs from origin/main (${upstream.slice(0, 8)}); push main first.`,
    );
  }
  const existingLocal = git(['tag', '-l', tag]);
  const existingRemote = git([
    'ls-remote',
    '--tags',
    'origin',
    `refs/tags/${tag}`,
  ]);
  if (existingLocal || existingRemote) {
    throw new Error(`Tag ${tag} already exists.`);
  }
  const existingRelease = JSON.parse(
    run(
      'gh',
      [
        'release',
        'list',
        '--repo',
        ghRepo,
        '--limit',
        '1000',
        '--json',
        'tagName',
      ],
      { cwd: repoRoot, stdio: ['ignore', 'pipe', 'pipe'] },
    ),
  );
  if (existingRelease.some(entry => entry.tagName === tag)) {
    throw new Error(`GitHub release ${tag} already exists on ${ghRepo}.`);
  }
}

function fetchModules(pin, destDir) {
  fs.mkdirSync(destDir, { recursive: true });
  git(['init', '-q'], destDir);
  git(['remote', 'add', 'origin', pin.repository], destDir);
  run('git', ['fetch', '--depth', '1', 'origin', pin.commit], {
    cwd: destDir,
    stdio: 'inherit',
  });
  git(['checkout', '-q', 'FETCH_HEAD'], destDir);
  const actual = git(['rev-parse', 'HEAD'], destDir);
  if (actual !== pin.commit) {
    throw new Error(`Checked out modules ${actual}, expected ${pin.commit}`);
  }
}

function packPackage(dir, outDir) {
  const pkg = JSON.parse(
    fs.readFileSync(path.join(dir, 'package.json'), 'utf8'),
  );
  const json = run('npm', ['pack', '--json', '--pack-destination', outDir], {
    cwd: dir,
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  const [packed] = JSON.parse(json);
  if (!packed?.filename) {
    throw new Error(`npm pack produced no tarball for ${pkg.name}`);
  }
  const filePath = path.join(outDir, packed.filename);
  const sha256 = crypto
    .createHash('sha256')
    .update(fs.readFileSync(filePath))
    .digest('hex');
  return {
    name: pkg.name,
    version: pkg.version,
    filename: packed.filename,
    filePath,
    sha256,
  };
}

function formatNotes(headSha, pin, items) {
  const lines = [
    `Runtime packages packed from \`${headSha}\`.`,
    `Modules packed from \`${pin.repository.replace(/\.git$/, '')}@${pin.commit}\`.`,
    '',
    '| Package | Version | Tarball | SHA-256 |',
    '| --- | --- | --- | --- |',
  ];
  for (const item of items) {
    lines.push(
      `| \`${item.name}\` | \`${item.version}\` | \`${item.filename}\` | \`${item.sha256}\` |`,
    );
  }
  return `${lines.join('\n')}\n`;
}

function main() {
  const args = parseArgs(process.argv.slice(2));
  const pin = readModulesPin();
  const ghRepo = parseGitHubRepo(git(['remote', 'get-url', 'origin']));
  const tag = args.tag ?? nextPaseoTag(ghRepo);
  const headSha = git(['rev-parse', 'HEAD']);

  if (!args.dryRun) {
    assertReadyToRelease(ghRepo, tag);
  }

  const tempRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'rn-gpui-release-'));
  const outDir = args.out ?? path.join(tempRoot, 'tarballs');
  const modulesDir = path.join(tempRoot, 'modules-repo');

  try {
    fs.rmSync(outDir, { recursive: true, force: true });
    fs.mkdirSync(outDir, { recursive: true });

    const items = [];
    for (const pkg of RUNTIME_PACKAGES) {
      const packed = packPackage(path.join(repoRoot, 'packages', pkg), outDir);
      console.log(
        `packed ${packed.name}@${packed.version} -> ${packed.filename}`,
      );
      items.push(packed);
    }

    fetchModules(pin, modulesDir);
    for (const mod of pin.packages) {
      const packed = packPackage(path.join(modulesDir, 'modules', mod), outDir);
      console.log(
        `packed ${packed.name}@${packed.version} -> ${packed.filename}`,
      );
      items.push(packed);
    }

    const notes = formatNotes(headSha, pin, items);
    if (args.dryRun) {
      console.log(
        `\n[dry-run] Would release ${tag} on ${ghRepo} (${items.length} tarballs):`,
      );
      console.log(notes);
      return;
    }

    const url = run(
      'gh',
      [
        'release',
        'create',
        tag,
        '--repo',
        ghRepo,
        '--target',
        headSha,
        '--title',
        tag,
        '--notes',
        notes,
        ...items.map(item => item.filePath),
      ],
      { cwd: repoRoot, stdio: ['ignore', 'pipe', 'inherit'] },
    ).trim();

    git(['fetch', 'origin', 'tag', tag, '--no-tags']);
    console.log(url);
  } finally {
    fs.rmSync(tempRoot, { recursive: true, force: true });
  }
}

main();
