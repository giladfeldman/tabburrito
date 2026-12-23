// The cookie-banner blocker must decline cookies and nothing else.
// Usage: node tests/consent.test.js
const { rustConst, check, finish } = require('./helpers-from-source.js');
const JS = rustConst('COOKIE_CONSENT_JS');

// Just enough of a page: elements with text, children, attributes and a click counter.
function el(tag, { text = '', attrs = {}, kids = [] } = {}) {
  const e = {
    tag, attrs: { ...attrs }, kids, own: text, parentElement: null, clicks: 0, style: { setProperty() {} }, offsetHeight: 10,
    get textContent() { return this.own + this.kids.map(k => k.textContent).join(''); },
    getAttribute(k) { return k in this.attrs ? this.attrs[k] : null; },
    setAttribute(k, v) { this.attrs[k] = v; },
    click() { this.clicks++; },
    closest(sel) { for (let n = this; n; n = n.parentElement) if (matches(n, sel)) return n; return null; },
    all() { return this.kids.flatMap(k => [k, ...k.all()]); },
    querySelector(sel) { return this.all().find(n => matches(n, sel)) || null; },
    querySelectorAll(sel) { return this.all().filter(n => matches(n, sel)); },
    appendChild() {},
  };
  kids.forEach(k => { k.parentElement = e; });
  return e;
}
function matches(n, sel) {
  return sel.split(',').map(s => s.trim()).some(s => {
    let m;
    if (s === n.tag) return true;
    if (s.startsWith('#')) return n.attrs.id === s.slice(1);
    if ((m = s.match(/^([a-z]*)\[([\w-]+)="([^"]*)"\]$/))) return (!m[1] || m[1] === n.tag) && n.attrs[m[2]] === m[3];
    return false;
  });
}
function run(kids) {
  const body = el('body', { kids: [el('main', { text: 'x'.repeat(900) }), ...kids] });
  const html = el('html', { kids: [body] });
  const document = {
    body, documentElement: html, head: null,
    getElementById: () => ({}), createElement: () => el('style'),
    querySelectorAll: s => html.querySelectorAll(s),
    createTreeWalker() {
      const texts = [];
      const walk = n => { if (n.own) texts.push({ textContent: n.own, parentElement: n }); n.kids.forEach(walk); };
      walk(body);
      return { nextNode: () => texts.shift() || null };
    },
  };
  const ctx = {
    window: { innerHeight: 800 }, document, location: { href: 'https://example.com/' }, NodeFilter: { SHOW_TEXT: 4 },
    MutationObserver: class { observe() {} }, setTimeout: () => 0, getComputedStyle: () => ({ position: 'static', overflow: 'visible' }),
    console: { log() {} },
  };
  new Function(...Object.keys(ctx), JS)(...Object.values(ctx));
}
const button = (text, attrs) => el('button', { text, attrs });
const COPY = 'We use cookies and similar technologies on this site.';

for (const label of ['Reject', 'Reject all', 'Decline optional cookies', 'Reject non-essential cookies', 'Only necessary cookies',
  'Essential only', 'Strictly necessary cookies only', 'No, thanks', 'Continue without accepting', 'I disagree']) {
  const no = button(label), yes = button('Accept all');
  const banner = el('div', { kids: [el('p', { text: COPY }), no, yes] });
  run([banner]);
  check('banner declined and hidden: ' + label, no.clicks === 1 && yes.clicks === 0 && banner.attrs['data-tb-consent'] === 'hidden');
}
for (const label of ['Decline invitation from Ada', 'Decline call', 'Decline friend request', 'Deny access for Ada', 'Reject applicant', 'Refuse payment']) {
  const no = button(label), yes = button('Accept');
  const card = el('div', { kids: [el('p', { text: COPY }), no, yes] });
  run([card]);
  check('not pressed: ' + label, no.clicks === 0 && yes.clicks === 0);
}
{
  const no = button('Decline'), yes = button('Accept');
  const feed = el('div', { kids: [el('p', { text: COPY }), el('p', { text: 'post '.repeat(900) }), el('div', { kids: [no, yes] })] });
  run([feed]);
  check('a long feed that mentions cookies is left alone', no.clicks === 0 && !feed.attrs['data-tb-consent']);
}
{
  const no = button('Decline'), yes = button('Accept');
  const chat = el('div', { kids: [el('p', { text: COPY }), el('div', { attrs: { role: 'textbox' } }), no, yes] });
  run([chat]);
  check('a chat that mentions cookies is left alone', no.clicks === 0 && !chat.attrs['data-tb-consent']);
}
finish();
