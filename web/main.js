import { Desk, asset, files } from './desk.js';
import { keep } from './keep.js';
import { Wall } from './wall.js';

const HOME = '/home/guest';
const get = (url, how) => fetch(url).then((r) => { if (!r.ok) throw new Error(url + ': ' + r.status); return r[how](); });

const wall = new Wall(document.querySelector('#wall'), (hour) => asset(`scenes/${hour}.avif`));
const [system, apps] = await Promise.all([get(asset('system.bin'), 'arrayBuffer'), get(asset('apps.json'), 'json')]);
files.unpack(system);
await keep(files);
if (innerWidth < 700) files.write(HOME + '/.config/caelum/caelum.toml', files.text(HOME + '/.config/caelum/narrow.toml').replace(/^width = .*/m, `width = ${innerWidth}`));

// ------------------------------------------------------- what the meters read
// The panel's meters read /proc, as on Linux. Here it says how busy this page
// is: each "core" is one of the things that run in it.
const CORES = 8;
const busy = new Float64Array(CORES), began = performance.now();
const charge = (core, ms) => { busy[core % CORES] += ms; };
const stat = () => {
  const total = performance.now() - began + 1000;
  const line = (name, b, t) => `${name} ${Math.round(b / 10)} 0 0 ${Math.max(0, Math.round((t - b) / 10))} 0 0 0 0 0 0\n`;
  return line('cpu ', Math.min(total, busy.reduce((a, b) => a + b)), total) + [...busy].map((b, i) => line('cpu' + i, Math.min(b, total), total)).join('');
};
let received = 0, sent = 0;
new PerformanceObserver((list) => { for (const e of list.getEntries()) { received += e.transferSize || 0; sent += 500; } }).observe({ type: 'resource', buffered: true });
files.live('/proc/stat', stat);
files.live('/proc/net/dev', () => `Inter-|   Receive                                                |  Transmit\n face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n  eth0: ${received} 0 0 0 0 0 0 0 ${sent} 0 0 0 0 0 0 0\n`);

const desk = new Desk(document.querySelector('#desk'), apps);
globalThis.desk = desk;
files.live('/proc/meminfo', () => {
  const total = 512 * 2 ** 20; // this computer's memory
  let used = performance.memory?.usedJSHeapSize ?? 30e6;
  const seen = new Set();
  for (const p of [desk.shell, ...[...desk.windows.values()].map((w) => w.program?.program)]) if (p && !seen.has(p)) { seen.add(p); used += p.exports.memory.buffer.byteLength; }
  const kb = (n) => Math.max(0, Math.round(n / 1024));
  return `MemTotal: ${kb(total)} kB\nMemFree: ${kb(total - used)} kB\nMemAvailable: ${kb(total - used)} kB\nBuffers: 0 kB\nCached: 0 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n`;
});
desk.meter = charge;
await desk.start('shell.wasm');

// An address after # opens a program (#ripple), or sets the scene (#scene=last-light).
const here = () => {
  const what = location.hash.slice(1), scene = what.match(/^scene=([\w-]+)$/)?.[1];
  if (scene) wall.show(scene);
  else if (what && desk.active?.entry.id !== what) desk.launch(what);
  return !!scene;
};
desk.wall = wall;
wall.loaded = (page) => desk.watch(page, 0);
if (!here()) setTimeout(() => wall.show('clock-keeper'), 300);
addEventListener('hashchange', here);
