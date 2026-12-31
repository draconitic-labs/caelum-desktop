// A terminal. Its few commands work on the desk's files; gnomon is the real
// program, and the name of anything in the launcher opens it.

import { Exit, Wasi } from './wasi.js';
import { asset, compiled } from './desk.js';

const HOME = '/home/guest';
const PROGRAMS = { gnomon: 'gnomon.wasm' };

export default function (w, { desk, files, env, what }) {
  let here = what[0]?.startsWith('/') ? what[0] : HOME, start = what[0]?.startsWith('/') ? what[1] : what[0], busy = false;
  const past = [];
  let at = 0;
  const box = Object.assign(document.createElement('div'), { className: 'term own-keys' });
  const log = box.appendChild(document.createElement('div'));
  log.setAttribute('role', 'log');
  const line = box.appendChild(Object.assign(document.createElement('label'), { className: 'line' }));
  const prompt = line.appendChild(document.createElement('span'));
  const input = line.appendChild(Object.assign(document.createElement('input'), { autocapitalize: 'off', autocomplete: 'off', spellcheck: false }));
  input.setAttribute('aria-label', 'Command');
  w.body.append(box);
  const short = (p) => (p === HOME || p.startsWith(HOME + '/') ? '~' + p.slice(HOME.length) : p);
  const ready = () => { prompt.textContent = short(here) + ' $ '; box.scrollTop = box.scrollHeight; };
  const print = (text, cls = '') => { const p = document.createElement('span'); p.className = cls; p.textContent = text; log.append(p); box.scrollTop = box.scrollHeight; return p; };
  const path = (p = '') => {
    const full = p === '~' || p.startsWith('~/') ? HOME + p.slice(1) : p.startsWith('/') ? p : here + '/' + p;
    const out = [];
    for (const s of full.split('/')) if (s === '..') out.pop(); else if (s && s !== '.') out.push(s);
    return '/' + out.join('/');
  };
  const isDir = (p) => !!files.lookup(p)?.entries;
  const need = (p) => { const n = files.lookup(path(p)); if (!n) throw p + ': no such file or folder'; return n; };
  const open = (p) => { need(p); if (isDir(path(p))) { here = path(p); return run('ls'); } desk.openFile(path(p)); };

  const commands = {
    ls: (_, p = '') => {
      if (!isDir(path(p))) { need(p); print(p + '\n'); return; }
      for (const n of files.list(path(p)).filter((n) => !n.startsWith('.')).sort((a, b) => a.localeCompare(b))) {
        const full = path((p ? p + '/' : '') + n), dir = isDir(full);
        const b = Object.assign(document.createElement('button'), { type: 'button', className: dir ? 'dir' : '', textContent: n + (dir ? '/' : '') });
        b.addEventListener('click', () => { enter(dir ? 'cd ' + quote(short(full)) : 'open ' + quote(short(full))); });
        log.append(b, '  ');
      }
      print('\n');
    },
    cd: (_, p = '~') => { need(p); if (!isDir(path(p))) throw p + ': not a folder'; here = path(p); },
    pwd: () => print(here + '\n'),
    cat: (_, ...ps) => { for (const p of ps) { need(p); if (isDir(path(p))) throw p + ': a folder'; const t = files.text(path(p)); print(t.length > 200000 ? t.slice(0, 200000) + '\n…\n' : t.endsWith('\n') ? t : t + '\n'); } },
    echo: (_, ...ws) => print(ws.join(' ') + '\n'),
    mkdir: (_, ...ps) => { for (const p of ps) { files.mkdir(path(p)); files.changed(path(p), 'write'); } },
    rm: (_, ...ps) => { for (const p of ps.filter((p) => !p.startsWith('-'))) { need(p); files.remove(path(p)); } },
    cp: (_, a, b) => { need(a); const to = isDir(path(b)) ? path(b) + '/' + a.split('/').pop() : path(b); files.write(to, files.read(path(a)).slice()); },
    mv: (_, a, b) => { commands.cp(_, a, b); files.remove(path(a)); },
    open: (_, p) => open(p),
    date: () => print(new Date().toLocaleString() + '\n'),
    clear: () => log.replaceChildren(),
    exit: () => w.close(),
    help: () => print('ls  cd  cat  open  echo  cp  mv  rm  mkdir  date  clear\ngnomon  ' + desk.apps.filter((a) => a.id !== 'gnomon' && !a.hidden).map((a) => a.id).join('  ') + '\n'),
  };
  const quote = (s) => (/\s/.test(s) ? `"${s}"` : s);
  const words = (s) => [...s.matchAll(/"([^"]*)"|'([^']*)'|(\S+)/g)].map((m) => m[1] ?? m[2] ?? m[3]);

  /** Runs a real program until it ends. */
  async function program(name, args) {
    const module = await compiled(asset(PROGRAMS[name]));
    const wasi = new Wasi({ files, env, cwd: here, args: [name, ...args], out: (t, s) => print(t, s === 2 ? 'err' : '') });
    const { exports } = await WebAssembly.instantiate(module, { wasi_snapshot_preview1: wasi.imports });
    wasi.attach(exports.memory);
    const began = performance.now();
    try { exports._start(); } catch (e) { if (!(e instanceof Exit)) throw e.message; } finally { desk.meter?.(3, performance.now() - began); }
  }
  async function run(text) {
    const [name, ...args] = words(text);
    if (!name) return;
    if (PROGRAMS[name] && args.length) return program(name, args);
    if (PROGRAMS[name]) return program(name, ['--help']);
    if (Object.hasOwn(commands, name)) return commands[name](null, ...args);
    if (desk.apps.some((a) => a.id === name)) return desk.launch(name, args.map(path));
    throw name + ': no such command';
  }
  async function enter(text) {
    print(prompt.textContent, 'ask');
    print(text + '\n');
    if (text.trim() && past.at(-1) !== text) past.push(text);
    at = past.length;
    line.hidden = busy = true;
    try { for (const part of text.split('&&')) await run(part); } catch (e) { print((e?.message ?? e) + '\n', 'err'); }
    line.hidden = busy = false;
    ready();
    if (desk.active === w) input.focus({ preventScroll: true });
  }
  input.addEventListener('keydown', (e) => {
    if (e.key === 'Enter' && !e.isComposing) { const t = input.value; input.value = ''; enter(t); }
    else if (e.key === 'ArrowUp' || e.key === 'ArrowDown') { e.preventDefault(); at = Math.max(0, Math.min(past.length, at + (e.key === 'ArrowUp' ? -1 : 1))); input.value = past[at] ?? ''; }
    else if (e.key === 'Tab') {
      e.preventDefault();
      const last = input.value.match(/\S*$/)[0], cut = last.lastIndexOf('/') + 1, folder = path(last.slice(0, cut) || '.');
      const all = /\s/.test(input.value) ? files.list(folder) : [...Object.keys(commands), ...Object.keys(PROGRAMS), ...desk.apps.map((a) => a.id)];
      const found = all.filter((n) => n.startsWith(last.slice(cut)));
      if (found.length === 1) input.value = input.value.slice(0, input.value.length - last.length + cut) + found[0] + (isDir(folder + '/' + found[0]) && /\s/.test(input.value) ? '/' : ' ');
      else if (found.length) { print(prompt.textContent + input.value + '\n', 'ask'); print(found.join('  ') + '\n'); }
    } else if (e.ctrlKey && e.key === 'l') { e.preventDefault(); commands.clear(); }
    else if (e.ctrlKey && e.key === 'c' && !getSelection().toString()) { print(prompt.textContent + input.value + '^C\n', 'ask'); input.value = ''; }
  });
  box.addEventListener('click', () => { if (!getSelection().toString() && !busy) input.focus({ preventScroll: true }); });
  ready();
  return { opened: () => { input.focus({ preventScroll: true }); if (start) enter(start); }, focus: () => input.focus({ preventScroll: true }) };
}
