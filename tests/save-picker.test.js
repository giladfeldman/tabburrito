// The replacement for the browser's save dialog must write the bytes a site asked for.
// Usage: node tests/save-picker.test.js
const { read, between, check, finish } = require('./helpers-from-source.js');
const src = between(read('src-tauri/src/main.rs'),
  'window.showSaveFilePicker = async function(options) {{', "\n        }}\n    }} catch (err) {{\n        __tbDebugLog('B', 'bootstrap.js:showSaveFilePicker'")
  .replace(/\{\{/g, '{').replace(/\}\}/g, '}');

async function save(steps, handleOut = {}) {
  let blob = null;
  const window = {};
  const ctx = {
    window, __tbDebugLog() {}, Blob, File, setTimeout: () => 0,
    URL: { createObjectURL: b => (blob = b, 'blob:x'), revokeObjectURL() {} },
    document: { createElement: () => ({ style: {}, click() {}, remove() {} }), documentElement: { appendChild() {} } },
  };
  new Function(...Object.keys(ctx), src)(...Object.values(ctx));
  const handle = await window.showSaveFilePicker({ suggestedName: 'a.txt' });
  Object.assign(handleOut, { handle, last: () => blob.text() });
  const w = await handle.createWritable();
  await steps(w);
  await w.close();
  return blob.text();
}
(async () => {
  check('writes follow each other', await save(async w => { await w.write('ab'); await w.write(new Blob(['cd'])); }) === 'abcd');
  check('typed write', await save(async w => { await w.write({ type: 'write', data: 'ab' }); }) === 'ab');
  check('write at a position', await save(async w => { await w.write('abcdef'); await w.write({ type: 'write', position: 1, data: 'XY' }); }) === 'aXYdef');
  check('seek() then write', await save(async w => { await w.write('abcdef'); await w.seek(2); await w.write('Z'); }) === 'abZdef');
  check('seek as a write command', await save(async w => { await w.write('abc'); await w.write({ type: 'seek', position: 0 }); await w.write('Z'); }) === 'Zbc');
  check('truncate()', await save(async w => { await w.write('abcdef'); await w.truncate(3); await w.write('!'); }) === 'abc!');
  check('truncate as a write command', await save(async w => { await w.write('abcdef'); await w.write({ type: 'truncate', size: 2 }); }) === 'ab');
  check('a gap is filled with zero bytes', await save(async w => { await w.write('a'); await w.seek(3); await w.write('b'); }) === 'a\0\0b');
  const out = {};
  await save(async w => w.write('first'), out);
  const again = await out.handle.createWritable();
  await again.write('2');
  await again.close();
  check('a second save starts empty', await out.last() === '2');
  finish();
})();
