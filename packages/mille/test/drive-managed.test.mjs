import { strict as assert } from 'node:assert';
import { existsSync, linkSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { test } from 'node:test';

import { Drive } from '../dist/drive.js';
import { removeTempDir } from '../../../scripts/test-temp.mjs';
import { needsDrive, tempDir } from './fixtures/drive-fixture.mjs';

test('managed open does not create or sweep, including on device mismatch', needsDrive(), () => {
  const dir = tempDir();
  const root = join(dir, 'drive');
  const options = { root, device: 'vf-release-1', openMode: 'existing' };
  try {
    assert.throws(() => Drive.open(options), { code: 'ENOENT' });
    assert.equal(existsSync(root), false);
    assert.throws(() => Drive.open({ ...options, openMode: 'anything' }), { code: 'EINVAL' });
    Drive.open({ ...options, openMode: 'create' }).dispose();
    assert.throws(() => Drive.open({ ...options, openMode: 'create' }), { code: 'EEXIST' });
    const pending = join(root, 'staging', 'mdrive-restore');
    writeFileSync(pending, 'recover');
    assert.throws(() => Drive.open({ ...options, device: 'wrong' }), { code: 'EFORMAT' });
    Drive.open(options).dispose();
    assert.equal(readFileSync(pending, 'utf8'), 'recover');
  } finally {
    removeTempDir(dir);
  }
});

test(
  'verified native puts and reads, checked sizes, release links and sweep',
  needsDrive(),
  async () => {
    const dir = tempDir();
    const root = join(dir, 'drive');
    const options = { root, device: 'vf-release-1', openMode: 'create', hold: { current: false } };
    const drive = Drive.open(options);
    try {
      const src = join(dir, 'payload');
      writeFileSync(src, 'abc');
      const hash = '6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85';
      assert.equal(await drive.verifiedObjectPath(hash, 3), null);
      await assert.rejects(drive.putVerifiedFile(src, '0'.repeat(64), 3), { code: 'EMISMATCH' });
      for (const bytes of [-1, 0.5, NaN, Infinity, Number.MAX_SAFE_INTEGER + 1]) {
        await assert.rejects(drive.putVerifiedFile(src, hash, bytes), { code: 'EINVAL' });
        await assert.rejects(drive.verifiedObjectPath(hash, bytes), { code: 'EINVAL' });
      }
      const result = await drive.putVerifiedFile(src);
      assert.deepEqual(result, { object: { blake3: hash, bytes: 3 }, how: 'copied' });
      assert.equal((await drive.putVerifiedFile(src, hash, 3)).how, 'existed');
      writeFileSync(src, 'changed');
      const verified = await drive.verifiedObjectPath(hash, 3);
      assert.equal(readFileSync(verified, 'utf8'), 'abc');
      await assert.rejects(drive.verifiedObjectPath(hash, 4), { code: 'EMISMATCH' });
      const view = join(dir, 'served');
      linkSync(verified, view);
      const orphan = await drive.putVerifiedFile(src);
      await assert.rejects(drive.gcUnlinked(), { code: 'EINVAL' });
      const preview = await drive.gcUnlinked(true);
      assert.deepEqual(preview.removed, [orphan.object]);
      assert.equal(preview.retained, 1);
      assert.ok(drive.has(orphan.object.blake3));
      const done = await drive.gcUnlinked(false);
      assert.deepEqual(done.removed, [orphan.object]);
      assert.equal(drive.has(orphan.object.blake3), false);
      assert.ok(drive.has(hash));
      assert.equal(readFileSync(view, 'utf8'), 'abc');
      assert.equal(existsSync(join(root, 'built', 'payload')), false);
    } finally {
      drive.dispose();
      removeTempDir(dir);
    }
  },
);
