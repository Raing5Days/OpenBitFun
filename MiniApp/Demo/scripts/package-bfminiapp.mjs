/**
 * Shared pure-Node packager for OpenBitFun's local .bfminiapp importer.
 * Produces deterministic DEFLATE ZIP archives without requiring Python.
 */
import fs from 'node:fs';
import path from 'node:path';
import zlib from 'node:zlib';

// Keep aligned with `MarketPackageMeta` in
// `src/crates/contracts/product-domains/src/miniapp/market.rs`.
const MARKET_META_FIELDS = [
  'chrome',
  'name',
  'description',
  'icon',
  'category',
  'tags',
  'version',
  'permissions',
  'i18n',
];

const PACKAGE_SOURCE_FILES = [
  'index.html',
  'style.css',
  'ui.js',
  'worker.js',
  'esm_dependencies.json',
];

// DOS epoch (1980-01-01 00:00:00) for reproducible archives.
const FIXED_DOS_TIME = 0x0000;
const FIXED_DOS_DATE = 0x0021;
const VERSION_MADE_BY_UNIX = (3 << 8) | 20;
const VERSION_NEEDED_DEFLATE = 20;
const GENERAL_PURPOSE_UTF8 = 0x0800;
const METHOD_DEFLATE = 8;
const EXTERNAL_ATTR_FILE_0644 = (0o100644 << 16) >>> 0;

const CRC32_TABLE = (() => {
  const table = new Uint32Array(256);
  for (let i = 0; i < 256; i += 1) {
    let c = i;
    for (let j = 0; j < 8; j += 1) {
      c = (c & 1) ? (0xedb88320 ^ (c >>> 1)) : (c >>> 1);
    }
    table[i] = c >>> 0;
  }
  return table;
})();

export function crc32(buffer) {
  let crc = 0xffffffff;
  for (let i = 0; i < buffer.length; i += 1) {
    crc = CRC32_TABLE[(crc ^ buffer[i]) & 0xff] ^ (crc >>> 8);
  }
  return (crc ^ 0xffffffff) >>> 0;
}

export function readLfText(filePath) {
  return fs.readFileSync(filePath, 'utf8').replace(/\r\n?/g, '\n');
}

export function createDeterministicZip(entries) {
  if (entries.length > 0xffff) {
    throw new RangeError(`Too many ZIP entries: ${entries.length}`);
  }
  const localParts = [];
  const centralParts = [];
  const seenPaths = new Set();
  let offset = 0;

  for (const [name, rawContent] of entries) {
    if (
      !name ||
      name.includes('\\') ||
      name.startsWith('/') ||
      name.endsWith('/') ||
      name.split('/').includes('..')
    ) {
      throw new Error(`Invalid ZIP entry path: ${name}`);
    }
    const normalizedName = name.toLowerCase();
    if (seenPaths.has(normalizedName)) {
      throw new Error(`Duplicate ZIP entry path: ${name}`);
    }
    seenPaths.add(normalizedName);

    const nameBuf = Buffer.from(name, 'utf8');
    if (nameBuf.length > 0xffff) {
      throw new RangeError(`ZIP entry path too long: ${name}`);
    }
    const content = Buffer.isBuffer(rawContent) ? rawContent : Buffer.from(rawContent);
    const compressed = zlib.deflateRawSync(content);
    if (
      content.length > 0xffffffff ||
      compressed.length > 0xffffffff ||
      offset > 0xffffffff
    ) {
      throw new RangeError(`ZIP32 size or offset limit exceeded for entry: ${name}`);
    }
    const checksum = crc32(content);

    const localHeader = Buffer.alloc(30);
    localHeader.writeUInt32LE(0x04034b50, 0);
    localHeader.writeUInt16LE(VERSION_NEEDED_DEFLATE, 4);
    localHeader.writeUInt16LE(GENERAL_PURPOSE_UTF8, 6);
    localHeader.writeUInt16LE(METHOD_DEFLATE, 8);
    localHeader.writeUInt16LE(FIXED_DOS_TIME, 10);
    localHeader.writeUInt16LE(FIXED_DOS_DATE, 12);
    localHeader.writeUInt32LE(checksum, 14);
    localHeader.writeUInt32LE(compressed.length, 18);
    localHeader.writeUInt32LE(content.length, 22);
    localHeader.writeUInt16LE(nameBuf.length, 26);
    localHeader.writeUInt16LE(0, 28);

    localParts.push(localHeader, nameBuf, compressed);

    const centralHeader = Buffer.alloc(46);
    centralHeader.writeUInt32LE(0x02014b50, 0);
    centralHeader.writeUInt16LE(VERSION_MADE_BY_UNIX, 4);
    centralHeader.writeUInt16LE(VERSION_NEEDED_DEFLATE, 6);
    centralHeader.writeUInt16LE(GENERAL_PURPOSE_UTF8, 8);
    centralHeader.writeUInt16LE(METHOD_DEFLATE, 10);
    centralHeader.writeUInt16LE(FIXED_DOS_TIME, 12);
    centralHeader.writeUInt16LE(FIXED_DOS_DATE, 14);
    centralHeader.writeUInt32LE(checksum, 16);
    centralHeader.writeUInt32LE(compressed.length, 20);
    centralHeader.writeUInt32LE(content.length, 24);
    centralHeader.writeUInt16LE(nameBuf.length, 28);
    centralHeader.writeUInt16LE(0, 30);
    centralHeader.writeUInt16LE(0, 32);
    centralHeader.writeUInt16LE(0, 34);
    centralHeader.writeUInt16LE(0, 36);
    centralHeader.writeUInt32LE(EXTERNAL_ATTR_FILE_0644, 38);
    centralHeader.writeUInt32LE(offset, 42);

    centralParts.push(centralHeader, nameBuf);
    offset += localHeader.length + nameBuf.length + compressed.length;
  }

  const centralDirectory = Buffer.concat(centralParts);
  const eocd = Buffer.alloc(22);
  eocd.writeUInt32LE(0x06054b50, 0);
  eocd.writeUInt16LE(0, 4);
  eocd.writeUInt16LE(0, 6);
  eocd.writeUInt16LE(entries.length, 8);
  eocd.writeUInt16LE(entries.length, 10);
  eocd.writeUInt32LE(centralDirectory.length, 12);
  eocd.writeUInt32LE(offset, 16);
  eocd.writeUInt16LE(0, 20);

  return Buffer.concat([...localParts, centralDirectory, eocd]);
}

export function bundleUiModules(sourceRoot, modules) {
  return modules
    .map((file) => `/* ${file} */\n${readLfText(path.join(sourceRoot, file))}\n`)
    .join('');
}

export function packageBfMiniApp({ appRoot, repoRoot, modules, outputName }) {
  const sourceRoot = path.join(appRoot, 'source');
  const expected = bundleUiModules(sourceRoot, modules);
  const actual = readLfText(path.join(sourceRoot, 'ui.js'));
  if (actual !== expected) {
    const buildScript =
      path.relative(process.cwd(), path.join(sourceRoot, 'build.mjs')) || 'source/build.mjs';
    throw new Error(`Source bundle is stale. Run "node ${buildScript}" first.`);
  }

  const sourceMeta = JSON.parse(readLfText(path.join(appRoot, 'meta.json')));
  const meta = {};
  for (const field of MARKET_META_FIELDS) {
    if (Object.hasOwn(sourceMeta, field)) {
      meta[field] = sourceMeta[field];
    }
  }

  const entries = [
    ['meta.json', Buffer.from(JSON.stringify(meta, null, 2), 'utf8')],
    ...PACKAGE_SOURCE_FILES.map((name) => [
      `source/${name}`,
      name === 'ui.js'
        ? Buffer.from(expected, 'utf8')
        : Buffer.from(readLfText(path.join(sourceRoot, name)), 'utf8'),
    ]),
  ];

  const destination = path.join(repoRoot, 'output', 'miniapps', outputName);
  fs.mkdirSync(path.dirname(destination), { recursive: true });
  fs.writeFileSync(destination, createDeterministicZip(entries));
  return destination;
}
