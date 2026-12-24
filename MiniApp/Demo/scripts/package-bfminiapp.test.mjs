import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import zlib from 'node:zlib';
import {
  bundleUiModules,
  crc32,
  createDeterministicZip,
  packageBfMiniApp,
} from './package-bfminiapp.mjs';

function readZipEntries(buffer) {
  const eocdOffset = buffer.length - 22;
  assert.equal(buffer.readUInt32LE(eocdOffset), 0x06054b50, 'missing EOCD signature');
  const count = buffer.readUInt16LE(eocdOffset + 10);
  const cdOffset = buffer.readUInt32LE(eocdOffset + 16);

  const entries = new Map();
  let cursor = cdOffset;
  for (let i = 0; i < count; i += 1) {
    assert.equal(buffer.readUInt32LE(cursor), 0x02014b50, 'missing central header signature');
    const method = buffer.readUInt16LE(cursor + 10);
    const modTime = buffer.readUInt16LE(cursor + 12);
    const modDate = buffer.readUInt16LE(cursor + 14);
    const expectedCrc = buffer.readUInt32LE(cursor + 16);
    const compSize = buffer.readUInt32LE(cursor + 20);
    const uncompSize = buffer.readUInt32LE(cursor + 24);
    const nameLen = buffer.readUInt16LE(cursor + 28);
    const extraLen = buffer.readUInt16LE(cursor + 30);
    const commentLen = buffer.readUInt16LE(cursor + 32);
    const extAttr = buffer.readUInt32LE(cursor + 38);
    const localOffset = buffer.readUInt32LE(cursor + 42);
    const name = buffer.subarray(cursor + 46, cursor + 46 + nameLen).toString('utf8');
    cursor += 46 + nameLen + extraLen + commentLen;

    assert.equal(buffer.readUInt32LE(localOffset), 0x04034b50, `missing local header for ${name}`);
    const localNameLen = buffer.readUInt16LE(localOffset + 26);
    const localExtraLen = buffer.readUInt16LE(localOffset + 28);
    const dataStart = localOffset + 30 + localNameLen + localExtraLen;
    const compressed = buffer.subarray(dataStart, dataStart + compSize);
    assert.equal(method, 8, `${name} should use DEFLATE`);
    const content = zlib.inflateRawSync(compressed);
    assert.equal(content.length, uncompSize, `${name} uncompressed length mismatch`);
    assert.equal(crc32(content), expectedCrc, `${name} CRC32 mismatch`);

    entries.set(name, { content, modTime, modDate, extAttr });
  }
  return entries;
}

test('createDeterministicZip produces valid reproducible DEFLATE archives', () => {
  const input = [
    ['meta.json', Buffer.from('{"name":"demo"}', 'utf8')],
    ['source/ui.js', Buffer.from('console.log("hello");\n', 'utf8')],
  ];
  const first = createDeterministicZip(input);
  const second = createDeterministicZip(input);
  assert.deepEqual(first, second);

  const entries = readZipEntries(first);
  assert.deepEqual([...entries.keys()], ['meta.json', 'source/ui.js']);
  for (const entry of entries.values()) {
    assert.equal(entry.modTime, 0);
    assert.equal(entry.modDate, 0x0021);
    assert.equal(entry.extAttr, (0o100644 << 16) >>> 0);
  }
  assert.equal(entries.get('meta.json').content.toString('utf8'), '{"name":"demo"}');
});

test('packageBfMiniApp filters meta fields and rejects stale ui.js bundles', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'bfminiapp-test-'));
  try {
    const appRoot = path.join(tmp, 'demo');
    const sourceRoot = path.join(appRoot, 'source');
    fs.mkdirSync(path.join(sourceRoot, 'ui'), { recursive: true });
    fs.writeFileSync(path.join(sourceRoot, 'ui/main.js'), 'export const ok = true;\n');
    fs.writeFileSync(path.join(sourceRoot, 'index.html'), '<!doctype html>');
    fs.writeFileSync(path.join(sourceRoot, 'style.css'), 'body{}');
    fs.writeFileSync(path.join(sourceRoot, 'worker.js'), '');
    fs.writeFileSync(path.join(sourceRoot, 'esm_dependencies.json'), '{}');
    fs.writeFileSync(
      path.join(appRoot, 'meta.json'),
      JSON.stringify({
        id: 'host-owned',
        created_at: 123,
        name: 'Demo',
        description: 'Sample',
        permissions: { node: { enabled: false } },
      }),
    );

    const modules = ['ui/main.js'];
    fs.writeFileSync(path.join(sourceRoot, 'ui.js'), 'stale');
    assert.throws(
      () => packageBfMiniApp({ appRoot, repoRoot: tmp, modules, outputName: 'demo.bfminiapp' }),
      /stale/i,
    );

    const expectedBundle = bundleUiModules(sourceRoot, modules);
    fs.writeFileSync(path.join(sourceRoot, 'ui.js'), expectedBundle);
    const out = packageBfMiniApp({ appRoot, repoRoot: tmp, modules, outputName: 'demo.bfminiapp' });
    assert.ok(fs.existsSync(out));

    const entries = readZipEntries(fs.readFileSync(out));
    assert.deepEqual([...entries.keys()], [
      'meta.json',
      'source/index.html',
      'source/style.css',
      'source/ui.js',
      'source/worker.js',
      'source/esm_dependencies.json',
    ]);
    const meta = JSON.parse(entries.get('meta.json').content.toString('utf8'));
    assert.deepEqual(meta, {
      name: 'Demo',
      description: 'Sample',
      permissions: { node: { enabled: false } },
    });
    assert.equal(entries.get('source/ui.js').content.toString('utf8'), expectedBundle);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
