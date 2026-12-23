// Cuts pieces out of the app's sources so they can be tested without the app.
const fs = require('fs');
const path = require('path');
const root = process.env.TB_ROOT || path.join(__dirname, '..');
const read = (p) => fs.readFileSync(path.join(root, p), 'utf8').replace(/\r\n/g, '\n');

exports.read = read;
exports.rustConst = (name) => {
  const m = read('src-tauri/src/main.rs').match(new RegExp('const ' + name + ': &str = r#"([\\s\\S]*?)"#;'));
  if (!m) throw new Error(name + ' not found');
  return m[1];
};
exports.between = (text, from, to) => {
  const a = text.indexOf(from);
  const b = text.indexOf(to, a);
  if (a < 0 || b < 0) throw new Error('not found: ' + (a < 0 ? from : to));
  return text.slice(a, b);
};
let failed = 0;
exports.check = (name, cond) => {
  console.log((cond ? 'PASS ' : 'FAIL ') + name);
  if (!cond) failed++;
};
exports.finish = () => {
  console.log(failed ? failed + ' failed' : 'all passed');
  process.exit(failed ? 1 : 0);
};
