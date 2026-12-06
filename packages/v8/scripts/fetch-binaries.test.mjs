import {
  copyFileSync,
  mkdirSync,
  mkdtempSync,
  realpathSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from 'node:fs';
import { execFileSync } from 'node:child_process';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { afterAll, describe, expect, test } from 'vitest';
import {
  installedState,
  recordedSource,
  repositoryFromManifest,
  selectedPlatforms,
  sha256File,
  v8RootFrom,
  verifySha256,
  writeRecordedSource,
} from './fetch-binaries.mjs';

const RELEASE = '@react-native-gpui/v8@0.1.0';
const packageRoot = path.resolve(
  path.dirname(fileURLToPath(import.meta.url)),
  '..',
);

describe('repositoryFromManifest', () => {
  test('reads git+ URLs and strips .git', () => {
    expect(
      repositoryFromManifest({
        repository: {
          type: 'git',
          url: 'git+https://github.com/getpaseo/react-native-gpui.git',
          directory: 'packages/v8',
        },
      }),
    ).toBe('getpaseo/react-native-gpui');
  });

  test('RN_GPUI_V8_REPO overrides the manifest', () => {
    expect(
      repositoryFromManifest(
        { repository: 'https://github.com/getpaseo/react-native-gpui' },
        { RN_GPUI_V8_REPO: 'https://example.test/mirror' },
      ),
    ).toBe('https://example.test/mirror');
  });

  test('throws when repository is missing', () => {
    expect(() => repositoryFromManifest({ name: 'v8' })).toThrow(
      /could not read the repository/u,
    );
  });
});

describe('v8RootFrom', () => {
  test('defaults to the package root', () => {
    expect(v8RootFrom({})).toBe(packageRoot);
  });

  test('honours RN_GPUI_V8_ROOT', () => {
    expect(v8RootFrom({ RN_GPUI_V8_ROOT: '/tmp/v8-root' })).toBe(
      '/tmp/v8-root',
    );
  });
});

describe('selectedPlatforms', () => {
  test('honours --platform and --all', () => {
    expect(selectedPlatforms({ platform: 'darwin-arm64' })).toEqual([
      'darwin-arm64',
    ]);
    expect(selectedPlatforms({ all: true })).toEqual([
      'darwin-arm64',
      'linux-x64',
    ]);
  });
});

describe('installedState', () => {
  const roots = [];
  const tempRoot = () => {
    const root = mkdtempSync(path.join(os.tmpdir(), 'v8-test-'));
    roots.push(root);
    return root;
  };
  const install = (root, files) => {
    for (const file of files) {
      const target = path.join(root, file);
      mkdirSync(path.dirname(target), { recursive: true });
      writeFileSync(target, 'binary');
    }
  };
  const DARWIN = ['lib/darwin-arm64/libv8.dylib', 'include/v8.h'];

  afterAll(() => {
    for (const root of roots) rmSync(root, { recursive: true, force: true });
  });

  test('a complete directory with no .release is stale', () => {
    const root = tempRoot();
    install(root, DARWIN);
    expect(installedState('darwin-arm64', RELEASE, root)).toEqual({
      state: 'stale',
    });
  });

  test('a matching .release is current', () => {
    const root = tempRoot();
    install(root, DARWIN);
    writeRecordedSource('darwin-arm64', RELEASE, root);
    expect(installedState('darwin-arm64', RELEASE, root)).toEqual({
      state: 'current',
    });
    expect(recordedSource('darwin-arm64', root)).toBe(RELEASE);
  });

  test('a different release tag is stale', () => {
    const root = tempRoot();
    install(root, DARWIN);
    writeRecordedSource('darwin-arm64', '@react-native-gpui/v8@0.0.9', root);
    expect(installedState('darwin-arm64', RELEASE, root)).toEqual({
      state: 'stale',
    });
  });

  test('a hand-installed source is foreign', () => {
    const root = tempRoot();
    install(root, DARWIN);
    writeRecordedSource('darwin-arm64', 'from:/tmp/v8-darwin.tar.gz', root);
    expect(installedState('darwin-arm64', RELEASE, root)).toEqual({
      state: 'foreign',
      source: 'from:/tmp/v8-darwin.tar.gz',
    });
  });

  test('missing headers count as missing', () => {
    const root = tempRoot();
    install(root, ['lib/darwin-arm64/libv8.dylib']);
    writeRecordedSource('darwin-arm64', RELEASE, root);
    expect(installedState('darwin-arm64', RELEASE, root)).toEqual({
      state: 'missing',
    });
  });
});

describe('verifySha256', () => {
  const roots = [];
  afterAll(() => {
    for (const root of roots) rmSync(root, { recursive: true, force: true });
  });

  test('passes when sha256 matches and throws on mismatch', () => {
    const root = mkdtempSync(path.join(os.tmpdir(), 'v8-sha-'));
    roots.push(root);
    const file = path.join(root, 'archive.tar.gz');
    writeFileSync(file, 'hello v8');
    const sum = sha256File(file);
    expect(() => verifySha256(file, sum)).not.toThrow();
    expect(() => verifySha256(file, '0'.repeat(64))).toThrow(
      /SHA-256 mismatch/u,
    );
  });
});

describe('the CLI entry point', () => {
  const script = fileURLToPath(
    new URL('./fetch-binaries.mjs', import.meta.url),
  );
  const roots = [];
  afterAll(() => {
    for (const root of roots) rmSync(root, { recursive: true, force: true });
  });

  test('runs through a symlinked scripts directory', () => {
    const root = mkdtempSync(path.join(os.tmpdir(), 'v8-entry-'));
    roots.push(root);
    const scripts = path.join(root, 'scripts');
    mkdirSync(scripts);
    copyFileSync(script, path.join(scripts, 'fetch-binaries.mjs'));
    const linked = path.join(root, 'linked');
    symlinkSync(
      scripts,
      linked,
      process.platform === 'win32' ? 'junction' : 'dir',
    );
    const invoked = path.join(linked, 'fetch-binaries.mjs');
    expect(realpathSync(invoked)).not.toBe(invoked);

    const output = execFileSync(process.execPath, [invoked, '--help'], {
      encoding: 'utf8',
    });
    expect(output).toContain('Usage: node scripts/fetch-binaries.mjs');
  });
});
