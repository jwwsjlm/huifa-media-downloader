import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, readdirSync, rmSync, statSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';

assert.equal(process.platform, 'linux', 'Run on the target Linux architecture');
const receipt = JSON.parse(readFileSync('runtime-tools/manifest.json', 'utf8'));
assert.equal(receipt.target, 'linux-' + ({ arm64: 'aarch64', x64: 'x86_64' })[process.arch]);
assert.deepEqual(Object.keys(receipt.files).sort(), ['ffmpeg', 'ffprobe', 'qjs', 'yt-dlp']);

function bundle(folder, suffix) {
  const dir = resolve('target/release/bundle', folder);
  const names = readdirSync(dir).filter(name => name.endsWith(suffix));
  assert.equal(names.length, 1, 'Expected one ' + suffix);
  return join(dir, names[0]);
}

// On both architectures verify the actual packaged bytes. During AppImage
// preparation linuxdeploy can change executable headers after tool acquisition.
for (const kind of ['appimage', 'deb']) {
  const work = mkdtempSync(join(tmpdir(), 'huifa-bundle-'));
  try {
    const root = join(work, 'squashfs-root');
    if (kind === 'appimage') {
      execFileSync(bundle(kind, '.AppImage'), ['--appimage-extract'], { cwd: work, stdio: 'ignore', timeout: 120000 });
    } else {
      execFileSync('dpkg-deb', ['--extract', bundle(kind, '.deb'), root], { timeout: 120000 });
    }
    const tools = join(root, 'usr/libexec/huifa-media-downloader/tools');
    assert.deepEqual(JSON.parse(readFileSync(join(tools, 'manifest.json'), 'utf8')), receipt);
    for (const [name, expected] of Object.entries(receipt.files)) {
      const file = join(tools, name);
      assert.equal(statSync(file).mode & 0o111, 0o111, name + ' must be executable by all users');
      const actual = execFileSync('sha256sum', [file], { encoding: 'utf8' }).slice(0, 64);
      assert.equal(actual, expected, name + ' changed in ' + kind);
      const args = name === 'qjs' ? ['-e', 'console.log(6 * 7)'] : [name === 'yt-dlp' ? '--version' : '-version'];
      const result = execFileSync(file, args, { cwd: work, encoding: 'utf8', timeout: 30000 }).trim();
      assert.ok(result);
      if (name === 'qjs') assert.equal(result, '42');
    }
    console.log('Verified tool checksums and execution in', receipt.target, kind);
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
}
