import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, writeFileSync, readFileSync, rmSync } from 'node:fs';
import { join } from 'node:path';
import { tmpdir } from 'node:os';
import {
  bumpRepositoryVersions,
  verifyRepositoryVersions,
} from './bump-version.mjs';

function fixture(version = '2.1.0') {
  const root = mkdtempSync(join(tmpdir(), 'tailsync-bump-'));
  const files = {
    'README.md': [
      `# TailSync`,
      '',
      `[![Version](https://img.shields.io/badge/Version-v${version}-D5684B)](https://github.com/monet4070/TailSync/tree/v${version})`,
      '',
      `> TailSync ${version} ships as a Community Release.`,
      '',
      `The current product version is ${version}, and the database schema is v11.`,
      '',
    ].join('\n'),
    'README.zh-CN.md': [
      `# TailSync`,
      '',
      `[![Version](https://img.shields.io/badge/Version-v${version}-D5684B)](https://github.com/monet4070/TailSync/tree/v${version})`,
      '',
      `> TailSync ${version} 采用 Community Release 发行。`,
      '',
      `当前产品版本为 ${version}，数据库 schema 为 v11。`,
      '',
    ].join('\n'),
    'CONTEXT.md': `线协议 v4；产品版本 ${version}；数据库 schema v11。详见 \`README.md\`。\n`,
    'docs/USER_GUIDE.zh-CN.md': `> 适用版本：TailSync ${version}，线协议 v4，数据库 schema v11\n`,
    'docs/THEMING.md': [
      `> 适用版本：产品 ${version}，Theme V2。`,
      '',
      `| \`minCoreVersion\` | ✅ | SemVer，且 ≤ 当前 Core 版本（${version}），否则包被拒绝 |`,
      '',
    ].join('\n'),
    'macos/swift-ui/Sources/TailSync/TailSyncApp.swift':
      `enum TailSyncAppVersion {\n    private static let developmentFallback = "${version}"\n}\n`,
    'windows/src-tauri/tauri.conf.json': JSON.stringify({ version }, null, 2) + '\n',
    'macos/src-tauri/tauri.conf.json': JSON.stringify({ version }, null, 2) + '\n',
    'windows/package.json': JSON.stringify({ name: 'tailsync-v2', version }, null, 2) + '\n',
    'site/package.json': JSON.stringify({ name: 'tailsync-site', version }, null, 2) + '\n',
    'windows/src-tauri/Cargo.toml':
      '[package]\nname = "tailsync"\nversion = "' + version + '"\nedition = "2021"\n\n[lib]\npath = "src/lib.rs"\n',
    'macos/src-tauri/Cargo.toml':
      '[package]\nname = "tailsync"\nversion = "' + version + '"\nedition = "2021"\n\n[lib]\npath = "src/lib.rs"\n',
    'shared/rust-core/Cargo.toml':
      '[package]\nname = "tailsync-core"\nversion = "' + version + '"\nedition = "2021"\n\n[lib]\npath = "src/lib.rs"\n',
    'shared/tailsync-protocol/Cargo.toml':
      '[package]\nname = "tailsync-protocol"\nversion = "' + version + '"\nedition = "2021"\n\n[lib]\npath = "src/lib.rs"\n',
    'shared/tailsync-runtime/Cargo.toml':
      '[package]\nname = "tailsync-runtime"\nversion = "' + version + '"\nedition = "2021"\n\n[lib]\npath = "src/lib.rs"\n',
    'shared/tailsync-themes/Cargo.toml':
      '[package]\nname = "tailsync-themes"\nversion = "' + version + '"\nedition = "2021"\n\n[lib]\npath = "src/lib.rs"\n',
    'shared/tailsync-history-classifier/Cargo.toml':
      '[package]\nname = "tailsync-history-classifier"\nversion = "' + version + '"\nedition = "2021"\n\n[lib]\npath = "src/lib.rs"\n',
    'windows/src-tauri/Cargo.lock':
      'version = 4\n\n[[package]]\nname = "tailsync"\nversion = "' + version + '"\ndependencies = ["tailsync-core"]\n\n[[package]]\nname = "tailsync-core"\nversion = "' + version + '"\n\n[[package]]\nname = "tailsync-protocol"\nversion = "' + version + '"\n\n[[package]]\nname = "tailsync-runtime"\nversion = "' + version + '"\n\n[[package]]\nname = "tailsync-themes"\nversion = "' + version + '"\n\n[[package]]\nname = "tailsync-history-classifier"\nversion = "' + version + '"\n',
    'macos/src-tauri/Cargo.lock':
      'version = 4\n\n[[package]]\nname = "tailsync"\nversion = "' + version + '"\ndependencies = ["tailsync-core"]\n\n[[package]]\nname = "tailsync-core"\nversion = "' + version + '"\n\n[[package]]\nname = "tailsync-protocol"\nversion = "' + version + '"\n\n[[package]]\nname = "tailsync-runtime"\nversion = "' + version + '"\n\n[[package]]\nname = "tailsync-themes"\nversion = "' + version + '"\n\n[[package]]\nname = "tailsync-history-classifier"\nversion = "' + version + '"\n',
    'Cargo.lock':
      'version = 4\n\n[[package]]\nname = "tailsync-core"\nversion = "' + version + '"\n\n[[package]]\nname = "tailsync-protocol"\nversion = "' + version + '"\n\n[[package]]\nname = "tailsync-runtime"\nversion = "' + version + '"\n\n[[package]]\nname = "tailsync-themes"\nversion = "' + version + '"\n\n[[package]]\nname = "tailsync-history-classifier"\nversion = "' + version + '"\n',
    'windows/package-lock.json':
      JSON.stringify({
        name: 'tailsync-v2',
        version,
        lockfileVersion: 3,
        packages: { '': { name: 'tailsync-v2', version } },
      }, null, 2) + '\n',
    'site/package-lock.json':
      JSON.stringify({
        name: 'tailsync-site',
        version,
        lockfileVersion: 3,
        packages: { '': { name: 'tailsync-site', version } },
      }, null, 2) + '\n',
  };
  for (const [relative, content] of Object.entries(files)) {
    const path = join(root, relative);
    mkdirSync(join(root, relative.split('/').slice(0, -1).join('/')), { recursive: true });
    writeFileSync(path, content);
  }
  return root;
}

test('bump writes all twenty-two version files and is idempotent', () => {
  const root = fixture('2.1.0');
  try {
    const written = bumpRepositoryVersions(root, '2.2.0');
    assert.equal(written.length, 22, `expected 22 files, got ${written.length}`);
    for (const relative of [
      'windows/src-tauri/tauri.conf.json',
      'macos/src-tauri/tauri.conf.json',
      'windows/package.json',
      'site/package.json',
      'shared/rust-core/Cargo.toml',
      'shared/tailsync-protocol/Cargo.toml',
      'shared/tailsync-runtime/Cargo.toml',
      'shared/tailsync-themes/Cargo.toml',
      'shared/tailsync-history-classifier/Cargo.toml',
    ]) {
      assert.match(readFileSync(join(root, relative), 'utf8'), /2\.2\.0/);
    }
    for (const relative of [
      'windows/src-tauri/Cargo.lock',
      'macos/src-tauri/Cargo.lock',
      'Cargo.lock',
    ]) {
      const lock = readFileSync(join(root, relative), 'utf8');
      assert.match(lock, /version = "2\.2\.0"/);
      assert.doesNotMatch(lock, /version = "2\.1\.0"/);
    }
    for (const relative of ['windows/package-lock.json', 'site/package-lock.json']) {
      const lock = JSON.parse(readFileSync(join(root, relative), 'utf8'));
      assert.equal(lock.version, '2.2.0');
      assert.equal(lock.packages[''].version, '2.2.0');
    }
    for (const relative of ['README.md', 'README.zh-CN.md', 'CONTEXT.md', 'docs/USER_GUIDE.zh-CN.md', 'docs/THEMING.md']) {
      const doc = readFileSync(join(root, relative), 'utf8');
      assert.match(doc, /2\.2\.0/);
      assert.doesNotMatch(doc, /2\.1\.0/);
    }
    // A second run at the same version touches nothing.
    assert.equal(bumpRepositoryVersions(root, '2.2.0').length, 0);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test('dry-run records the would-be writes without touching the tree', () => {
  const root = fixture('2.1.0');
  try {
    const written = bumpRepositoryVersions(root, '2.2.0', true);
    assert.equal(written.length, 22);
    assert.match(readFileSync(join(root, 'windows/package.json'), 'utf8'), /2\.1\.0/);
    assert.match(readFileSync(join(root, 'README.md'), 'utf8'), /2\.1\.0/);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test('verify passes at the bumped version and fails at the old version', () => {
  const root = fixture('2.1.0');
  try {
    bumpRepositoryVersions(root, '2.2.0');
    assert.equal(verifyRepositoryVersions(root, '2.2.0'), 'stable');
    assert.throws(() => verifyRepositoryVersions(root, '2.1.0'));
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test('verify detects an out-of-sync Cargo.lock', () => {
  const root = fixture('2.1.0');
  try {
    bumpRepositoryVersions(root, '2.2.0');
    // Revert one lockfile entry behind the others.
    const lock = join(root, 'Cargo.lock');
    writeFileSync(lock, readFileSync(lock, 'utf8').replace('2.2.0', '2.1.0'));
    assert.throws(() => verifyRepositoryVersions(root, '2.2.0'));
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test('verify detects doc drift when a current-version marker lags behind', () => {
  const root = fixture('2.1.0');
  try {
    bumpRepositoryVersions(root, '2.2.0');
    // Revert only the README status note to the old version.
    const readme = join(root, 'README.md');
    writeFileSync(readme, readFileSync(readme, 'utf8').replace('> TailSync 2.2.0', '> TailSync 2.1.0'));
    assert.throws(() => verifyRepositoryVersions(root, '2.2.0'));
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test('verify rejects a missing doc version marker', () => {
  const root = fixture('2.1.0');
  try {
    bumpRepositoryVersions(root, '2.2.0');
    const guide = join(root, 'docs/USER_GUIDE.zh-CN.md');
    writeFileSync(guide, '> 适用版本：最新版本，线协议 v4\n');
    assert.throws(() => verifyRepositoryVersions(root, '2.2.0'));
    assert.throws(() => bumpRepositoryVersions(root, '2.3.0'));
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test('verify rejects a duplicated doc version marker', () => {
  const root = fixture('2.1.0');
  try {
    bumpRepositoryVersions(root, '2.2.0');
    const guide = join(root, 'docs/USER_GUIDE.zh-CN.md');
    const original = readFileSync(guide, 'utf8');
    writeFileSync(guide, `${original}\n${original}`);
    assert.throws(() => verifyRepositoryVersions(root, '2.2.0'));
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});


test('bump preserves independent protocol and conditional schema descriptions', () => {
  const root = fixture('2.1.0');
  try {
    const readme = join(root, 'README.md');
    writeFileSync(
      readme,
      readFileSync(readme, 'utf8').replace(
        'The current product version is 2.1.0, and the database schema is v11.',
        'The current product version is 2.1.0, and the default database schema is v11 (opt-in composite clipboard permits v13 migration).',
      ),
    );
    const readmeZh = join(root, 'README.zh-CN.md');
    writeFileSync(
      readmeZh,
      readFileSync(readmeZh, 'utf8').replace(
        '当前产品版本为 2.1.0，数据库 schema 为 v11。',
        '当前产品版本为 2.1.0。复合剪贴板的版本分别管理：main history 条件 v11/v12/v13。',
      ),
    );
    const context = join(root, 'CONTEXT.md');
    writeFileSync(
      context,
      '产品版本 2.1.0。复合剪贴板的版本分别管理：main history 条件 v11/v12/v13。详见 `README.md`。\n',
    );
    const guide = join(root, 'docs/USER_GUIDE.zh-CN.md');
    const suffix = '；身份/基础兼容 v4，数据帧 v4/v5，条件 schema v11/v12/v13。\n';
    writeFileSync(guide, '> 适用版本：TailSync 2.1.0' + suffix);

    bumpRepositoryVersions(root, '2.2.0');

    assert.match(
      readFileSync(readme, 'utf8'),
      /The current product version is 2\.2\.0, and the default database schema is v11 \(opt-in composite clipboard permits v13 migration\)\./,
    );
    assert.match(
      readFileSync(readmeZh, 'utf8'),
      /当前产品版本为 2\.2\.0。复合剪贴板的版本分别管理：main history 条件 v11\/v12\/v13。/,
    );
    assert.equal(
      readFileSync(context, 'utf8'),
      '产品版本 2.2.0。复合剪贴板的版本分别管理：main history 条件 v11/v12/v13。详见 `README.md`。\n',
    );
    assert.equal(readFileSync(guide, 'utf8'), '> 适用版本：TailSync 2.2.0' + suffix);
    assert.equal(verifyRepositoryVersions(root, '2.2.0'), 'stable');
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});
