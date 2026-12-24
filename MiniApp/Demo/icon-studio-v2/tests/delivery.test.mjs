import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';
import { bundleUiModules } from '../../scripts/package-bfminiapp.mjs';

const read = relative => fs.readFileSync(new URL(relative, import.meta.url), 'utf8');
const sourceRoot = fileURLToPath(new URL('../source', import.meta.url));

test('source/ui.js matches concatenated source/ui modules', () => {
  const expected = bundleUiModules(sourceRoot, [
    'ui/geometry.js',
    'ui/trace.js',
    'ui/i18n.js',
    'ui/state.js',
    'ui/render.js',
    'ui/interactions.js',
    'ui/io.js',
    'ui/boot.js',
  ]);
  assert.equal(fs.readFileSync(path.join(sourceRoot, 'ui.js'), 'utf8'), expected);
});

test('standalone V2.0.2 includes executable local assets without remote dependencies', () => {
  const html = read('../../../../output/miniapps/icon-studio-v2.0.2.html');
  assert.match(html, /V2\.0\.2/);
  assert.doesNotMatch(html, /<(?:script|link)[^>]+(?:src|href)\s*=\s*["']https?:/i);
  const scripts = [...html.matchAll(/<script[^>]*>([\s\S]*?)<\/script>/gi)];
  assert.equal(scripts.length, 1);
  new vm.Script(scripts[0][1]);
});

test('both locales cover static labels, tools and statuses', () => {
  const context = vm.createContext({}); vm.runInContext(read('../source/ui/i18n.js'), context);
  const messages = context.StudioMessages;
  assert.deepEqual(Object.keys(messages['zh-CN']).sort(), Object.keys(messages['en-US']).sort());
  for (const match of read('../source/index.html').matchAll(/data-i18n(?:-aria)?="([^"]+)"/g)) for (const table of Object.values(messages)) assert.equal(typeof table[match[1]], 'string', match[1]);
  for (const match of read('../source/ui.js').matchAll(/\b(?:status|t)\('([^']+)'/g)) for (const table of Object.values(messages)) assert.equal(typeof table[match[1]], 'string', match[1]);
});
