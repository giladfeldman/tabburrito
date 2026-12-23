// A restored backup must survive the next start, and a refused address must not be stored.
// Usage: node tests/restore.test.js
const { read, check, finish } = require('./helpers-from-source.js');
const tick = () => new Promise(r => setImmediate(r));

// One browser store and one app shared by both pages, as in the real program.
function world({ refuse = () => false } = {}) {
  const store = {}, calls = [], alerts = [], listeners = {};
  const page = (file, extra, names) => {
    const nodes = {};
    const node = id => (nodes[id] = nodes[id] || {
      id, value: '', textContent: '', title: '', style: {}, on: {},
      classList: { add() {}, remove() {}, toggle() {}, contains: () => false },
      addEventListener(t, f) { this.on[t] = f; }, appendChild() {}, querySelectorAll: () => [], querySelector: () => null, setAttribute() {},
    });
    const window = {
      addEventListener() {}, dispatchEvent() {}, alert: m => alerts.push(m), prompt: () => window.answer,
      __TAURI__: {
        core: { invoke: async (cmd, args) => {
          calls.push([cmd, args]);
          if (cmd === 'set_service_url' && refuse(args.url)) throw 'refused';
          if (cmd === 'restore_portable_state') {
            const p = JSON.parse(args.payload);
            if (Object.values(p.serviceUrls).some(refuse)) throw 'refused';
            return p;
          }
          return null;
        } },
        event: { listen: async (n, f) => { (listeners[n] = listeners[n] || []).push(f); }, emit: async (n, p) => (listeners[n] || []).forEach(f => f({ payload: p })) },
      },
    };
    const ctx = {
      window, localStorage: { getItem: k => (k in store ? store[k] : null), setItem: (k, v) => { store[k] = String(v); } },
      document: { getElementById: node, querySelectorAll: () => [], querySelector: () => null, addEventListener() {}, createElement: () => node('new'),
        body: { classList: node('b').classList, appendChild() {} }, title: '' },
      Notification: { permission: 'denied' }, KeyboardEvent: class {}, CustomEvent: class {}, setTimeout: () => 0, setInterval: () => 0, console,
      ...extra,
    };
    const src = read(file).replace(/\ninit\(\);\s*$/, '\n');
    const api = new Function(...Object.keys(ctx), src + '\nreturn {' + names + '};')(...Object.values(ctx));
    return { ...api, window, node };
  };
  return { store, calls, alerts, page };
}
const BACKUP = { unloadSeconds: 600, linkedinSort: 'top', notifyTracked: { whatsapp: false, messenger: true }, serviceMutes: {},
  serviceUrls: { linkedin: 'https://www.linkedin.com/in/someone/' } };

(async () => {
  {
    const w = world();
    const bar = w.page('ui/urlbar.js', {}, 'SERVICES');
    const side = w.page('ui/app.js', {}, 'restorePortableBackup');
    side.window.answer = JSON.stringify(BACKUP);
    await side.restorePortableBackup(); await tick();
    const s = JSON.parse(w.store.tabburrito || '{}'), u = JSON.parse(w.store.tabburrito_urlbar || '{}');
    check('unload time is kept for the next start', s.unloadSeconds === 600);
    check('notification choice is kept', !!s.notifyServices && !s.notifyServices.includes('whatsapp') && s.notifyServices.includes('messenger'));
    check('tab address is kept', !!u.urls && u.urls.linkedin === BACKUP.serviceUrls.linkedin);
    check('feed order is kept', u.linkedinFeedSort === 'top');
    check('the user is told it worked', w.alerts.length === 1 && /restored/i.test(w.alerts[0]));
    w.calls.length = 0;
    w.page('ui/urlbar.js', {}, 'SERVICES'); await tick();
    check('the next start sends the restored address',
      w.calls.some(([c, a]) => c === 'set_service_url' && a.serviceId === 'linkedin' && a.url === BACKUP.serviceUrls.linkedin));
    void bar;
  }
  {
    const w = world({ refuse: u => /example\.com/.test(u) });
    w.page('ui/urlbar.js', {}, 'SERVICES');
    const side = w.page('ui/app.js', {}, 'restorePortableBackup');
    side.window.answer = JSON.stringify({ ...BACKUP, serviceUrls: { linkedin: 'https://example.com/' } });
    const before = JSON.stringify(w.store);
    await side.restorePortableBackup(); await tick();
    check('a refused backup changes nothing', JSON.stringify(w.store) === before);
    check('a refused backup is reported', w.alerts.length === 1 && /nothing was restored/i.test(w.alerts[0]));
  }
  {
    const w = world({ refuse: u => /example\.com/.test(u) });
    const bar = w.page('ui/urlbar.js', {}, 'SERVICES');
    const type = async (text) => { bar.node('url-input').value = text; bar.node('url-input').on.keydown({ key: 'Enter', target: bar.node('url-input') }); await tick(); await tick(); };
    await type('example.com/page');
    const url = () => JSON.parse(w.store.tabburrito_urlbar || '{"urls":{}}').urls.whatsapp;
    check('an address of another site is not stored', !/example\.com/.test(url() || ''));
    check('but it is still opened', w.calls.some(([c, a]) => c === 'navigate_service' && a.url === 'https://example.com/page'));
    check('the bar shows the tab address again', bar.node('url-input').value === 'https://web.whatsapp.com');
    await type('web.whatsapp.com/x');
    check('an address of the service is stored', url() === 'https://web.whatsapp.com/x');
  }
  {
    const w = world({ refuse: u => /example\.com/.test(u) });
    w.store.tabburrito_urlbar = JSON.stringify({ urls: { linkedin: 'https://example.com/' } });
    w.page('ui/urlbar.js', {}, 'SERVICES'); await tick(); await tick();
    check('a bad address from an older version is dropped at start', JSON.parse(w.store.tabburrito_urlbar).urls.linkedin === 'https://www.linkedin.com/feed/');
  }
  finish();
})();
