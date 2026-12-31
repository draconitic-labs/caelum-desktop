// The compositor's part of Caelum, played by the page. Caelum's own shell
// (panel, launcher, desktop, menus) and programs drawn with wisp run as
// WebAssembly; their windows are canvases. Other programs are pages in frames.
// The shell is told about windows, and asks for things, in the messages it
// exchanges with Caelum's compositor on Linux (caelum-ipc).

import { Files } from './wasi.js';
import { Program } from './wisp.js';

const $ = (tag, cls, more = {}) => Object.assign(document.createElement(tag), { className: cls ?? '' }, more);
const encoder = new TextEncoder();
const HOME = '/home/guest';
const BAR = 28;
const SCREEN = 'Screen';
const SNAP = 10;
const calm = matchMedia('(prefers-reduced-motion: reduce)');
const small = () => innerWidth < 700;
const finger = matchMedia('(pointer: coarse)');
/** A character that stands in the hidden field, so a phone's Backspace has something to delete. */
const REST = '\u200b';
/** One of the page's own files; the address carries the version this one came with. */
export const asset = (name) => new URL(name + new URL(import.meta.url).search, import.meta.url).href;

export const files = new Files();
const env = {
  HOME, USER: 'guest', XDG_CONFIG_HOME: HOME + '/.config', XDG_DATA_HOME: HOME + '/.local/share',
  XDG_CACHE_HOME: HOME + '/.cache', XDG_DATA_DIRS: '/usr/share', XDG_CURRENT_DESKTOP: 'Caelum:KDE',
  LANG: navigator.language.replace('-', '_') + '.UTF-8', TZ: Intl.DateTimeFormat().resolvedOptions().timeZone ?? 'UTC',
};

// ---------------------------------------------------------------- programs

/** What programs print, a line at a time. */
function printer() {
  let line = '';
  return (t) => { line += t; const at = line.lastIndexOf('\n'); if (at >= 0) { console.info(line.slice(0, at)); line = line.slice(at + 1); } };
}

const modules = new Map();
/** A module, compiled once however many windows run it. */
export function compiled(url) {
  if (!modules.has(url)) modules.set(url, WebAssembly.compileStreaming(fetch(url)).catch((e) => { modules.delete(url); throw e; }));
  return modules.get(url);
}

export class Desk {
  constructor(root, apps) {
    this.root = root;
    this.apps = apps;
    this.windows = new Map();
    this.stack = [];
    this.layers = new Map();
    this.active = null;
    this.desktops = 2;
    this.desktop = 1;
    this.showing = false;
    this.next = 1;
    this.queue = [];
    this.floor = root.querySelector('#windows');
    this.above = root.querySelector('#above');
    this.below = root.querySelector('#below');
    this.shield = root.querySelector('#shield');
    this.ghost = root.querySelector('#ghost');
    this.keys = root.querySelector('#type');
    this.listen();
    addEventListener('resize', () => this.resized());
    addEventListener('blur', () => setTimeout(() => this.followFrame()));
    this.area = this.workArea();
  }

  // ---------------------------------------------------- keyboard and drops

  /** Keys, composed text and paste for wisp's windows go through one hidden field; a phone shows its keyboard for it only while a text field has the focus. */
  listen() {
    const k = this.keys;
    k.value = REST;
    addEventListener('keydown', (e) => this.key(e), true);
    document.addEventListener('paste', (e) => {
      if (!this.held || typesHere(e.target)) return;
      e.preventDefault();
      this.held.program.send(12, 0, 0, 0, 0, 0, e.clipboardData.getData('text/plain'));
      this.held.send(9, 0, 2, 0, 0, 'v');
    });
    k.addEventListener('compositionupdate', (e) => this.held?.send(14, 0, 0, 0, 0, e.data));
    k.addEventListener('compositionend', (e) => { this.held?.send(14, 0, 0, 0, 0, ''); this.held?.send(15, 0, 0, 0, 0, e.data); k.value = REST; });
    k.addEventListener('input', (e) => {
      if (e.isComposing) return;
      const typed = k.value.replaceAll(REST, '');
      if (typed) this.held?.send(15, 0, 0, 0, 0, typed);
      else if (k.value === '') this.held?.send(9, 3);
      k.value = REST;
    });
    // A canvas would take the keyboard from the hidden field.
    this.root.addEventListener('mousedown', (e) => { if (e.target instanceof HTMLCanvasElement) e.preventDefault(); });
    addEventListener('pointerdown', (e) => this.shell?.exports.caelum_finger?.(e.pointerType === 'touch' ? 1 : 0), true);
    addEventListener('pointerup', (e) => this.tapped(e));
    addEventListener('dragover', (e) => { if (e.dataTransfer.types.includes('Files')) e.preventDefault(); });
    addEventListener('drop', (e) => this.dropped(e));
  }
  textField(p, field) {
    if (p !== this.held) return;
    const k = this.keys;
    this.field = field;
    if (!field) { k.setAttribute('inputmode', 'none'); return; }
    const r = p.canvas.getBoundingClientRect();
    Object.assign(k.style, { left: r.x + field.x + 'px', top: Math.min(r.y + field.y, innerHeight - 40) + 'px', height: field.h + 'px' });
    if (!finger.matches) k.setAttribute('inputmode', 'text');
  }
  /** A phone's keyboard comes up when a finger taps the text field, not whenever one gets the focus. */
  tapped(e) {
    const p = this.held, f = this.field;
    if (e.pointerType !== 'touch' || !p || !f || e.target !== p.canvas) return;
    const [x, y] = p.spot(e), k = this.keys;
    if (x < f.x - 12 || y < f.y - 12 || y > f.y + f.h + 12) return;
    k.setAttribute('inputmode', 'text');
    k.blur();
    k.focus({ preventScroll: true });
  }
  /** Files from the visitor's own computer: onto the desktop, or into the program they are dropped on. */
  async dropped(e) {
    if (!e.dataTransfer?.files.length) return;
    e.preventDefault();
    const at = { clientX: e.clientX, clientY: e.clientY }, onto = this.under(e), folder = HOME + (onto?.win ? '/Downloads/' : '/Desktop/');
    const paths = await Promise.all([...e.dataTransfer.files].map(async (f) => { const path = folder + f.name.replaceAll('/', '_'); files.write(path, new Uint8Array(await f.arrayBuffer())); return path; }));
    if (onto?.win) { const [x, y] = onto.spot(at); onto.send(17, x, y, 1); onto.send(19, x, y, 1, 0, paths.join('\n')); }
  }
  /** The wisp surface under the pointer. */
  under(e) { return document.elementsFromPoint(e.clientX, e.clientY).find((el) => el.surface || el.classList.contains('win'))?.surface ?? null; }
  /** A drag that began in one of our own programs. */
  dragStart(from, kind, text) {
    let over = null;
    const track = (e) => {
      e.stopPropagation();
      const now = this.under(e);
      if (over && over !== now) over.send(18);
      over = now;
      if (over) over.send(17, ...over.spot(e), kind);
    };
    const end = (e) => {
      e.stopPropagation();
      for (const [type, f] of on) removeEventListener(type, f, true);
      if (e.type === 'pointerup' && over) over.send(19, ...over.spot(e), kind, 0, text);
      from.send(20, over ? 1 : 0);
    };
    const on = [['pointermove', track], ['pointerup', end], ['pointercancel', end]];
    for (const [type, f] of on) addEventListener(type, f, true);
  }

  // ------------------------------------------------------------ the shell

  async start(shell) {
    this.shell = await Program.start({
      module: await compiled(asset(shell)), files, env, cwd: HOME, args: ['caelum-shell'], out: printer(), host: this.hostFor(null), start: 'start',
      imports: (p) => ({ caelum: {
        request: (at, n) => { const r = JSON.parse(p.text(at, n)); queueMicrotask(() => this.request(r)); },
        launch: (at, n) => { const [id, ...what] = p.text(at, n).split('\n'); queueMicrotask(() => this.launch(id, what.filter(Boolean))); },
        open: (at, n) => { const uri = p.text(at, n); queueMicrotask(() => this.address(uri)); },
      } }),
    });
    this.shell.outputs([{ name: SCREEN, x: 0, y: 0, width: innerWidth, height: innerHeight, scale: 1 }]);
    files.watch((path) => { if (path.startsWith(HOME + '/Desktop')) this.desktopChanged(); });
    this.emit({
      event: 'snapshot', version: 1, windows: this.stack.map((w) => w.info()), desktops: this.desktopList(), current_desktop: this.desktop,
      active_window: this.active?.id ?? null, outputs: [this.output()], show_desktop: false, locked: false,
    });
    this.emit({ event: 'background_visible', output: SCREEN, visible: true });
  }
  /** What a program calls when its windows do something; `app` is its entry in the launcher. */
  hostFor(app) {
    const host = {};
    for (const n of ['closeWindow', 'windowReady', 'windowTitle', 'windowRequest', 'textField', 'dragStart', 'exited']) host[n] = (...a) => this[n](...a);
    const core = app ? 1 + (this.next % 7) : 0;
    host.openWindow = (p) => { p.entry = app; this.openWindow(p); };
    host.busy = (ms) => this.meter?.(core, ms);
    return host;
  }
  desktopList() { return Array.from({ length: this.desktops }, (_, i) => ({ index: i + 1, name: 'Desktop ' + (i + 1) })); }
  output() {
    const mode = { width: Math.round(innerWidth * devicePixelRatio), height: Math.round(innerHeight * devicePixelRatio), refresh_mhz: 60000, preferred: true };
    const at = (r) => ({ x: Math.round(r.x), y: Math.round(r.y), w: Math.round(r.w), h: Math.round(r.h) });
    return {
      name: SCREEN, make: '', model: '', enabled: true, logical: at({ x: 0, y: 0, w: innerWidth, h: innerHeight }), work_area: at(this.area),
      mode, modes: [mode], scale: 1, vrr_capable: false, vrr: 'off', priority: 1,
    };
  }
  /** Compositor events for the shell, several at once in one message. */
  emit(...events) {
    this.queue.push(...events);
    if (this.queue.length > events.length || !this.shell) return;
    queueMicrotask(() => this.flush());
  }
  flush() {
    const s = this.shell;
    if (!s || s.ended || !this.queue.length) return;
    const bytes = encoder.encode(this.queue.splice(0).map((e) => JSON.stringify(e)).join('\n'));
    const at = s.exports.caelum_text(bytes.length);
    s.wasi.bytes(at, bytes.length).set(bytes);
    s.exports.caelum_events();
    s.soon(0);
  }
  desktopChanged() {
    clearTimeout(this.scan);
    this.scan = setTimeout(() => { this.shell?.exports.caelum_desktop_changed(); this.shell?.soon(0); }, 60);
  }
  changed(w) { this.covered(); if (w.told) this.emit({ event: 'window_changed', window: w.info() }); }

  request(r) {
    const w = this.windows.get(r.id);
    switch (r.request) {
      case 'activate_window': if (w) { if (w.desktop && w.desktop !== this.desktop) this.go(w.desktop); this.show(false); w.restore(); this.activate(w); } break;
      case 'close_window': w?.close(); break;
      case 'set_minimized': if (w) r.minimized ? w.minimize() : (w.restore(), this.activate(w)); break;
      case 'toggle_maximize': w?.toggleMax(); break;
      case 'show_desktop': this.show(r.show ?? !this.showing); break;
      case 'switch_desktop': this.go(r.index); break;
      case 'move_window_to_desktop': if (w) { w.desktop = r.desktop; this.changed(w); this.arrange(); } break;
      case 'set_clipboard': navigator.clipboard?.writeText(r.text).catch(() => {}); break;
      case 'run_action': this.action(r.action, this.active); break;
      case 'window_action': if (w) this.action(r.action, w); break;
      case 'quit': this.leave(); break;
      default: break;
    }
  }
  action(a, w) {
    switch (a.action) {
      case 'close_window': case 'kill_window': w?.close(); break;
      case 'toggle_maximize': w?.toggleMax(); break;
      case 'minimize': w?.minimize(); break;
      case 'restore': w?.restore(); break;
      case 'toggle_fullscreen': w?.toggleFull(); break;
      case 'quick_tile': w?.tile(a.edge); break;
      case 'window_to_desktop_relative': if (w) { w.desktop = this.beside(a.direction); this.changed(w); this.go(w.desktop); } break;
      case 'switch_desktop': this.go(a.index); break;
      case 'switch_desktop_relative': this.go(this.beside(a.direction)); break;
      case 'show_desktop': this.show(!this.showing); break;
      case 'overview': case 'grid': this.overview(); break;
      case 'launch': this.launch(a.desktop_id, []); break;
      case 'suspend': case 'lock': case 'hibernate': this.sleep(); break;
      case 'reboot': this.leave(() => location.reload()); break;
      case 'logout': case 'power_off': this.leave(); break;
      case 'keep_above': if (w) { w.above = !w.above; this.restack(); this.changed(w); } break;
      default: this.emit({ event: 'action', action: a });
    }
  }
  beside(d) { return Math.min(this.desktops, Math.max(1, this.desktop + (d === 'right' || d === 'down' || d === 'next' ? 1 : -1))); }

  // ---------------------------------------------------- windows of programs

  openWindow(p) {
    const o = p.options;
    p.canvas.surface = p;
    if (o.layer) return this.openLayer(p);
    const app = p.entry ?? {};
    const w = new Win(this, { app: app.id ?? o.app, title: o.title, icon: app.icon, size: [o.w, o.h], min: [o.minW, o.minH], resizable: o.resizable, entry: app });
    w.program = p;
    p.win = w;
    w.body.append(p.canvas);
    this.add(w);
  }
  closeWindow(p) {
    if (p.options.layer) return this.closeLayer(p);
    if (p.win) this.gone(p.win);
  }
  windowReady() {}
  windowTitle(p) { if (p.win) p.win.rename(p.title); }
  windowRequest(p, what) {
    const w = p.win;
    if (!w) return;
    if (what === 'minimize') w.minimize();
    else if (what === 'maximize') w.toggleMax();
    else if (what === 'close') w.close();
  }
  exited() {}

  // --------------------------------------------- the shell's own surfaces

  openLayer(p) {
    const l = p.options.layer;
    p.canvas.className = 'layer ' + l.namespace;
    this.layers.set(p.id, p);
    (l.layer < 2 ? this.below : this.above).append(p.canvas);
    p.canvas.style.zIndex = l.layer * 10000 + p.id;
    if (l.zone > 0) this.reserve();
    this.placeLayer(p);
    if (l.keyboard === 1) this.keyboard();
    if (l.layer > 1 && !p.options.invisible && l.namespace !== 'caelum-panel') appear(p.canvas, l.namespace === 'caelum-popup' ? 'slide' : 'fade');
    if (l.layer < 2 || l.keyboard) p.canvas.addEventListener('pointerdown', () => { if (l.keyboard) { this.activate(null); this.desk = l.layer < 2 ? p : this.desk; this.keyboard(); } }, true); // before the program hears of it, which may open a window
  }
  closeLayer(p) {
    this.layers.delete(p.id);
    p.canvas.style.pointerEvents = 'none';
    if (p.options.layer.zone > 0) this.reserve();
    vanish(p.canvas, p.options.invisible ? 0 : 120);
    if (this.desk === p) this.desk = null;
    this.keyboard();
  }
  placeLayer(p) {
    const { w: ow, h: oh, layer: l } = p.options;
    const [mt, mr, mb, ml] = l.margin;
    const a = l.zone === 0 ? this.area : { x: 0, y: 0, w: innerWidth, h: innerHeight };
    const wide = l.left && l.right, tall = l.top && l.bottom;
    const w = Math.max(1, wide ? a.w - ml - mr : Math.min(ow, a.w)), h = Math.max(1, tall ? a.h - mt - mb : Math.min(oh, a.h));
    let x = l.left ? a.x + ml : l.right ? a.x + a.w - w - mr : a.x + (a.w - w) / 2;
    let y = l.top ? a.y + mt : l.bottom ? a.y + a.h - h - mb : a.y + (a.h - h) / 2;
    x = Math.max(a.x, Math.min(x, a.x + a.w - w));
    y = Math.max(a.y, Math.min(y, a.y + a.h - h));
    Object.assign(p.canvas.style, { left: Math.round(x) + 'px', top: Math.round(y) + 'px' });
    p.resize(Math.round(w), Math.round(h), devicePixelRatio);
  }
  workArea() {
    const a = { x: 0, y: 0, w: innerWidth, h: innerHeight };
    for (const p of this.layers?.values() ?? []) {
      const l = p.options.layer;
      if (l.zone <= 0) continue;
      if (l.bottom && !l.top) a.h -= l.zone;
      else if (l.top && !l.bottom) { a.y += l.zone; a.h -= l.zone; }
      else if (l.left && !l.right) { a.x += l.zone; a.w -= l.zone; }
      else if (l.right) a.w -= l.zone;
    }
    return a;
  }
  reserve() {
    this.area = this.workArea();
    for (const p of this.layers.values()) this.placeLayer(p);
    for (const w of this.windows.values()) w.settle();
    this.emit({ event: 'outputs_changed', outputs: [this.output()] });
  }
  resized() {
    this.shell?.outputs([{ name: SCREEN, x: 0, y: 0, width: innerWidth, height: innerHeight, scale: 1 }]);
    this.reserve();
  }

  // ------------------------------------------------------ windows, stacking

  add(w) {
    this.windows.set(w.id, w);
    this.stack.push(w);
    this.floor.append(w.el);
    w.place();
    w.told = true;
    this.emit({ event: 'window_added', window: w.info() });
    this.activate(w);
    this.show(false);
    this.covered();
    appear(w.el, 'scale');
  }
  gone(w) {
    if (!this.windows.delete(w.id)) return;
    this.stack = this.stack.filter((o) => o !== w);
    this.emit({ event: 'window_removed', id: w.id });
    w.el.inert = true;
    vanish(w.el, 200, 'scale');
    w.finish();
    if (this.active === w) this.activate(this.top());
    this.covered();
  }
  visible(w) { return !w.minimized && (!w.desktop || w.desktop === this.desktop); }
  top() { return this.stack.findLast((w) => this.visible(w)) ?? null; }
  activate(w) {
    if (w) {
      this.stack = this.stack.filter((o) => o !== w);
      this.stack.push(w);
      this.restack();
      this.desk = null;
    }
    if (this.active !== w) {
      this.active?.el.classList.remove('active');
      this.active = w;
      w?.el.classList.add('active');
      this.emit({ event: 'active_window', id: w?.id ?? null });
      if (location.hash.slice(1) !== (w?.entry.id ?? '')) history.replaceState(null, '', w?.entry.id ? '#' + w.entry.id : location.pathname + location.search);
    }
    this.keyboard();
  }
  restack() {
    const order = [...this.stack.filter((w) => !w.above), ...this.stack.filter((w) => w.above)];
    order.forEach((w, i) => { w.el.style.zIndex = i + 1; });
  }
  /** Which surface has the keyboard: a popup that asked for it, else the active window, else the desktop. */
  keyboard() {
    const popup = [...this.layers.values()].findLast((p) => p.options.layer.keyboard === 1);
    const target = popup ?? this.active?.program ?? (this.active ? null : this.desk ?? null);
    if (target === this.held) return;
    this.held?.focus(false);
    this.held = target;
    this.field = null;
    this.keys.setAttribute('inputmode', 'none');
    target?.focus(true);
    if (target) this.keys.focus({ preventScroll: true });
    else if (this.active) this.active.focusFrame();
    else document.activeElement?.blur();
  }
  followFrame() {
    const f = document.activeElement;
    if (!(f instanceof HTMLIFrameElement)) return;
    const w = [...this.windows.values()].find((v) => v.frame === f);
    if (w && w !== this.active) this.activate(w);
  }
  key(e) {
    if (e.key === 'Meta' && !e.repeat) { this.meta = true; addEventListener('keyup', (u) => { if (u.key === 'Meta' && this.meta) this.emit({ event: 'action', action: { action: 'toggle_launcher' } }); }, { once: true }); return; }
    this.meta = false;
    if (e.metaKey || /^F(5|11|12)$/.test(e.key) || (e.ctrlKey && /^[rtnwl0+=-]$/i.test(e.key) && !e.altKey)) return;
    if (typesHere(e.target) || e.isComposing || e.keyCode === 229) return;
    if (this.held && e.ctrlKey && e.key.toLowerCase() === 'v') return; // the paste event brings the text
    if (e.altKey && e.key === 'F4' && this.active) { e.preventDefault(); this.active.close(); return; }
    if (this.held?.key(e)) e.preventDefault();
  }
  go(n) {
    if (n === this.desktop || n < 1 || n > this.desktops) return;
    const from = this.desktop;
    this.desktop = n;
    this.emit({ event: 'desktops_changed', desktops: this.desktopList(), current: n });
    if (!calm.matches) {
      const d = (n - from) * innerWidth;
      for (const w of this.windows.values()) {
        if (!w.desktop || w.minimized) continue;
        if (w.desktop === n) w.el.animate([{ translate: d + 'px 0' }, { translate: '0 0' }], { duration: 300, easing: 'cubic-bezier(.3,0,.1,1)' });
        else if (w.desktop === from) { w.el.style.visibility = 'visible'; w.el.animate([{ translate: '0 0' }, { translate: -d + 'px 0' }], { duration: 300, easing: 'cubic-bezier(.3,0,.1,1)' }).finished.then(() => { w.el.style.visibility = ''; }, () => {}); }
      }
    }
    this.arrange();
    this.activate(this.top());
  }
  arrange() { for (const w of this.windows.values()) w.el.classList.toggle('away', !this.visible(w)); this.covered(); }
  /** Whether a maximized window hides the desktop. */
  covered() {
    const on = !this.showing && [...this.windows.values()].some((w) => (w.maximized || w.full) && this.visible(w));
    if (on === this.hidden) return;
    this.hidden = on;
    clearTimeout(this.covering);
    this.covering = setTimeout(() => this.wall?.pause(this.hidden), on ? 300 : 0);
  }
  show(on) {
    if (on === this.showing) return;
    this.showing = on;
    for (const w of this.windows.values()) {
      const c = w.frame0.x + w.frame0.w / 2, m = w.frame0.y + w.frame0.h / 2;
      w.el.style.setProperty('--aside', on ? `${c < innerWidth / 2 ? -(w.frame0.x + w.frame0.w) : innerWidth - w.frame0.x}px ${m < innerHeight / 2 ? -(w.frame0.y + w.frame0.h) * .35 : (innerHeight - w.frame0.y) * .35}px` : '0 0');
    }
    this.root.classList.toggle('showing-desktop', on);
    this.covered();
    this.emit({ event: 'show_desktop_changed', shown: on });
    if (on) { this.active?.el.classList.remove('active'); this.active = null; this.emit({ event: 'active_window', id: null }); this.keyboard(); }
  }

  /** Times what a page of ours in a frame does for each picture it draws. */
  watch(page, core) {
    const ask = page.requestAnimationFrame.bind(page);
    page.requestAnimationFrame = (f) => ask((t) => { const began = performance.now(); try { f(t); } finally { this.meter?.(core, performance.now() - began); } });
  }

  // -------------------------------------------------------------- opening

  async launch(id, what = []) {
    const app = this.apps.find((a) => a.id === id.replace(/\.desktop$/, ''));
    if (!app) return;
    if (app.run) return this.launch(app.run[0], app.run[1]);
    const same = !what.length && !app.many && this.stack.findLast((w) => w.entry.id === app.id);
    if (same) { this.request({ request: 'activate_window', id: same.id }); return; }
    if (app.frame) {
      const w = new Win(this, { app: app.id, title: app.name, icon: app.icon, size: app.size ?? [1000, 680], min: app.min ?? [320, 240], resizable: true, entry: app });
      w.load(app.frame, what[0]);
      this.add(w);
      return;
    }
    if (app.inside) {
      const make = await import(asset(app.inside));
      const w = new Win(this, { app: app.id, title: app.name, icon: app.icon, size: app.size ?? [760, 520], min: app.min ?? [320, 200], resizable: true, entry: app });
      w.part = await make.default(w, { desk: this, files, env, what });
      if (w.part === null && !w.body.firstChild) return;
      this.add(w);
      w.part?.opened?.();
      return;
    }
    if (app.module) {
      await Program.start({ module: await compiled(asset(app.module)), files, env, cwd: HOME, args: [app.id, ...what], out: printer(), host: this.hostFor(app), start: app.start ?? 'start' });
    }
  }
  address(uri) {
    if (/^https?:/.test(uri)) open(uri, '_blank', 'noopener');
    else if (uri.startsWith('file:') || uri.startsWith('/')) this.openFile(decodeURIComponent(uri.replace(/^file:\/\//, '')));
  }
  openFile(path) {
    if (path.endsWith('.desktop')) return this.launch(path.split('/').pop());
    const end = path.split('.').pop().toLowerCase();
    this.launch(files.lookup(path)?.entries ? 'term' : this.apps.find((a) => a.files?.includes(end))?.id ?? 'view', [path]);
  }
  leave(then) {
    for (const w of [...this.windows.values()]) w.close();
    this.sleep();
    if (then) setTimeout(then, 700);
  }
  sleep() {
    const dark = $('div', 'dark');
    this.root.append(dark);
    dark.animate([{ opacity: 0 }, { opacity: 1 }], { duration: 500 });
    const wake = () => { dark.animate([{ opacity: 1 }, { opacity: 0 }], { duration: 500 }).finished.then(() => dark.remove()); removeEventListener('keydown', wake, true); };
    dark.addEventListener('pointerdown', wake, { once: true });
    setTimeout(() => addEventListener('keydown', wake, { capture: true, once: true }), 600);
  }
  overview() { this.show(!this.showing); }
}

/** Text goes to this element itself. */
const typesHere = (el) => el instanceof HTMLElement && !!el.closest('input:not(#type), textarea:not(#type), select, .own-keys');

// ------------------------------------------------------------------ a window

const EDGES = ['n', 's', 'w', 'e', 'nw', 'ne', 'sw', 'se'];
const GLYPHS = {
  home: 'M8 2v8M4.5 6.8 8 10.3l3.5-3.5M3 13.5h10', min: 'm3.5 6 4.5 4.5L12.5 6', max: 'M3.5 10 8 5.5l4.5 4.5', restore: 'M8 3.5 12.5 8 8 12.5 3.5 8z', close: 'm3.5 3.5 9 9m0-9-9 9',
};
const glyph = (name) => `<svg viewBox="0 0 16 16" width="16" height="16" aria-hidden="true"><path d="${GLYPHS[name]}" fill="none" stroke="currentColor"/></svg>`;

export class Win {
  constructor(desk, { app, title, icon, size, min = [200, 120], resizable = true, entry = {} }) {
    this.desk = desk;
    this.id = desk.next++;
    this.app = app;
    this.title = title;
    this.entry = entry;
    this.min = [Math.max(160, min[0]), Math.max(80, min[1])];
    this.resizable = resizable;
    this.desktop = desk.desktop;
    this.minimized = this.maximized = this.full = false;
    const a = desk.area;
    const w = Math.min(size[0] + 2, a.w), h = Math.min(size[1] + BAR + 2, a.h);
    this.frame0 = { x: Math.round(a.x + (a.w - w) / 2), y: Math.round(a.y + (a.h - h) / 2), w, h };
    this.cascade();
    const el = this.el = $('section', 'win', { tabIndex: -1 });
    el.setAttribute('role', 'dialog');
    el.setAttribute('aria-label', title);
    const bar = this.bar = $('header', 'bar');
    const button = (cls, label, inner) => { const b = $('button', cls, { type: 'button', innerHTML: inner, title: label }); b.setAttribute('aria-label', label); return b; };
    const menu = button('menu', 'Window menu', '');
    menu.append($('img', '', { src: icon ? asset(`icons/${icon}`) : '', alt: '', width: 16, height: 16, draggable: false }));
    menu.addEventListener('click', () => { const r = this.el.getBoundingClientRect(); desk.emit({ event: 'window_menu', id: this.id, x: Math.round(r.x), y: Math.round(r.y + BAR), fixed_size: !resizable }); });
    this.name = $('h2', '', { textContent: title });
    this.maxButton = button('max', 'Maximize', glyph('max'));
    bar.append(menu);
    if (entry.home) {
      const take = button('take', 'Take it home', glyph('home'));
      take.addEventListener('click', () => this.home(take));
      bar.append(take);
    }
    const right = $('span', 'right');
    const mini = button('mini', 'Minimize', glyph('min')), close = button('close', 'Close', glyph('close'));
    mini.addEventListener('click', () => this.minimize());
    this.maxButton.addEventListener('click', () => this.toggleMax());
    close.addEventListener('click', () => this.close());
    right.append(mini);
    if (resizable) right.append(this.maxButton);
    right.append(close);
    bar.append(this.name, right);
    this.body = $('div', 'body');
    el.append(bar, this.body);
    if (resizable) for (const e of EDGES) { const d = $('i', 'edge ' + e); d.addEventListener('pointerdown', (ev) => this.drag(ev, e)); el.append(d); }
    bar.addEventListener('pointerdown', (e) => { if (!e.target.closest('button')) this.drag(e, ''); });
    bar.addEventListener('dblclick', (e) => { if (!e.target.closest('button') && resizable) this.toggleMax(); });
    bar.addEventListener('contextmenu', (e) => { e.preventDefault(); desk.emit({ event: 'window_menu', id: this.id, x: Math.round(e.clientX), y: Math.round(e.clientY), fixed_size: !resizable }); });
    el.addEventListener('pointerdown', () => { if (desk.active !== this) desk.activate(this); }, true);
    if (small() && resizable) this.maximized = true;
  }
  /** Not exactly over another window: down and right by a 48th of the screen, as KWin does. */
  cascade() {
    const a = this.desk.area, f = this.frame0;
    for (const w of this.desk.windows.values()) {
      if (!this.desk.visible(w) || w.maximized) continue;
      if (Math.abs(w.frame0.x - f.x) < 12 && Math.abs(w.frame0.y - f.y) < 12) { f.x += Math.round(a.w / 48); f.y += Math.round(a.h / 48) + 8; }
    }
    f.x = Math.max(a.x, Math.min(f.x, a.x + a.w - f.w));
    f.y = Math.max(a.y, Math.min(f.y, a.y + a.h - f.h));
  }
  info() {
    const r = this.rect();
    return {
      id: this.id, app_id: this.app, title: this.title, pid: null, desktop: this.desktop, output: SCREEN,
      geometry: { x: Math.round(r.x), y: Math.round(r.y), w: Math.round(r.w), h: Math.round(r.h) },
      minimized: this.minimized, maximized: this.maximized, fullscreen: this.full, urgent: false, keep_above: !!this.above, xwayland: false,
    };
  }
  /** Where the frame is now; maximized windows have no border. */
  rect() {
    const a = this.desk.area;
    if (this.full) return { x: 0, y: 0, w: innerWidth, h: innerHeight };
    if (this.maximized) return { x: a.x, y: a.y, w: a.w, h: a.h };
    return this.frame0;
  }
  place() {
    const r = this.rect(), edge = this.full || this.maximized ? 0 : 1, bar = this.full ? 0 : BAR;
    Object.assign(this.el.style, { left: r.x + 'px', top: r.y + 'px', width: r.w + 'px', height: r.h + 'px' });
    this.el.classList.toggle('maxed', this.maximized || this.full);
    this.el.classList.toggle('full', this.full);
    const w = Math.max(1, Math.round(r.w - 2 * edge)), h = Math.max(1, Math.round(r.h - 2 * edge - bar));
    this.program?.resize(w, h, devicePixelRatio, this.maximized);
    this.part?.resized?.(w, h);
  }
  settle() {
    const a = this.desk.area, f = this.frame0;
    f.w = Math.min(f.w, Math.max(this.min[0], a.w));
    f.h = Math.min(f.h, Math.max(this.min[1], a.h));
    f.x = Math.max(a.x - f.w + 80, Math.min(f.x, a.x + a.w - 80));
    f.y = Math.max(a.y, Math.min(f.y, a.y + a.h - BAR));
    this.place();
  }
  rename(title) {
    this.title = title;
    this.name.textContent = title;
    this.el.setAttribute('aria-label', title);
    this.desk.changed(this);
  }
  close() { if (this.program) this.program.close(); else this.desk.gone(this); }
  finish() {
    this.part?.closed?.();
    if (this.frame) setTimeout(() => { this.frame.src = 'about:blank'; }, 210);
  }
  minimize() {
    if (this.minimized) return;
    this.minimized = true;
    this.desk.changed(this);
    const r = this.rect();
    const done = () => this.desk.arrange();
    if (calm.matches) done();
    else this.el.animate([{ opacity: 1 }, { opacity: 0, translate: `0 ${innerHeight - r.y - r.h * .6}px`, scale: '.25 .1' }], { duration: 250, easing: 'cubic-bezier(.4,0,.7,.4)' }).finished.then(done, done);
    if (this.desk.active === this) this.desk.activate(this.desk.top());
  }
  restore() {
    if (!this.minimized) return;
    this.minimized = false;
    this.desk.arrange();
    this.desk.changed(this);
    const r = this.rect();
    if (!calm.matches) this.el.animate([{ opacity: 0, translate: `0 ${innerHeight - r.y - r.h * .6}px`, scale: '.25 .1' }, { opacity: 1 }], { duration: 250, easing: 'cubic-bezier(.1,.6,.4,1)' });
  }
  glide() {
    if (calm.matches) return;
    this.el.classList.add('glide');
    clearTimeout(this.gliding);
    this.gliding = setTimeout(() => this.el.classList.remove('glide'), 260);
  }
  toggleMax(on = !this.maximized) {
    if (!this.resizable || on === this.maximized) return;
    this.glide();
    this.maximized = on;
    this.maxButton.innerHTML = glyph(on ? 'restore' : 'max');
    this.maxButton.title = on ? 'Restore' : 'Maximize';
    this.place();
    this.desk.changed(this);
  }
  toggleFull() { this.glide(); this.full = !this.full; this.place(); this.desk.changed(this); }
  tile(edge) {
    const a = this.desk.area, half = { x: Math.floor(a.w / 2), y: Math.floor(a.h / 2) };
    this.before ??= { ...this.frame0 };
    this.maximized = false;
    this.glide();
    const f = { x: a.x, y: a.y, w: a.w, h: a.h };
    if (/left/.test(edge)) f.w = half.x;
    if (/right/.test(edge)) { f.x += half.x; f.w -= half.x; }
    if (/up|top/.test(edge)) f.h = half.y;
    if (/down|bottom/.test(edge)) { f.y += half.y; f.h -= half.y; }
    this.frame0 = f;
    this.place();
    this.desk.changed(this);
  }
  /** Moves the window, or an edge of it, until the button comes up. */
  drag(e, edge) {
    if (e.button || this.full) return;
    e.preventDefault();
    const desk = this.desk, a = desk.area, start = { ...this.rect() }, target = e.currentTarget;
    let moved = false, zone = null;
    if (edge && this.maximized) { this.frame0 = start; this.toggleMax(false); }
    target.setPointerCapture(e.pointerId);
    desk.shield.className = edge ? 'on ' + edge : 'on move';
    const others = [...desk.windows.values()].filter((w) => w !== this && desk.visible(w) && !w.maximized).map((w) => w.frame0);
    const xs = [a.x, a.x + a.w, ...others.flatMap((o) => [o.x, o.x + o.w])], ys = [a.y, a.y + a.h, ...others.flatMap((o) => [o.y, o.y + o.h])];
    const snap = (v, list) => list.reduce((b, s) => (Math.abs(s - v) <= SNAP && Math.abs(s - v) < Math.abs(b) ? s - v : b), SNAP + 1);
    const pull = (d) => (Math.abs(d) <= SNAP ? d : 0);
    const move = (m) => {
      const dx = m.clientX - e.clientX, dy = m.clientY - e.clientY;
      if (!moved && Math.hypot(dx, dy) < 4) return;
      if (!moved) {
        moved = true;
        if (!edge && this.maximized) {
          const k = (e.clientX - start.x) / start.w;
          Object.assign(start, { x: e.clientX - this.frame0.w * k, y: a.y, w: this.frame0.w, h: this.frame0.h });
          this.maximized = false;
          this.maxButton.innerHTML = glyph('max');
        } else if (!edge && this.before) { Object.assign(start, { x: e.clientX - this.before.w * (e.clientX - start.x) / start.w, w: this.before.w, h: this.before.h }); this.before = null; }
        this.el.classList.add('held');
      }
      const f = { ...start };
      if (!edge) {
        f.x += dx; f.y = Math.max(a.y, f.y + dy);
        const l = snap(f.x, xs), r = snap(f.x + f.w, xs), t = snap(f.y, ys), b = snap(f.y + f.h, ys);
        f.x += pull(Math.abs(l) <= Math.abs(r) ? l : r);
        f.y += pull(Math.abs(t) <= Math.abs(b) ? t : b);
        f.y = Math.min(f.y, a.y + a.h - BAR);
        zone = !this.resizable ? null : m.clientY <= a.y + 2 ? 'full' : m.clientX <= 2 ? 'left' : m.clientX >= innerWidth - 3 ? 'right' : null;
        if (zone && zone !== 'full' && m.clientY < a.y + a.h / 4) zone += '-top';
        else if (zone && zone !== 'full' && m.clientY > a.y + a.h * .75) zone += '-bottom';
        desk.ghost.className = zone ? 'on ' + zone : '';
      } else {
        const [mw, mh] = [this.min[0], this.min[1] + BAR];
        if (edge.includes('e')) { f.w = f.w + dx; f.w += pull(snap(f.x + f.w, xs)); f.w = Math.max(mw, f.w); }
        if (edge.includes('s')) { f.h = f.h + dy; f.h += pull(snap(f.y + f.h, ys)); f.h = Math.max(mh, Math.min(f.h, a.y + a.h - f.y)); }
        if (edge.includes('w')) { let x = f.x + dx; x += pull(snap(x, xs)); x = Math.min(x, f.x + f.w - mw); f.w += f.x - x; f.x = x; }
        if (edge.includes('n')) { let y = Math.max(a.y, f.y + dy); y += pull(snap(y, ys)); y = Math.min(y, f.y + f.h - mh); f.h += f.y - y; f.y = y; }
        this.before = null;
      }
      this.frame0 = { x: Math.round(f.x), y: Math.round(f.y), w: Math.round(f.w), h: Math.round(f.h) };
      this.place();
    };
    const up = () => {
      target.removeEventListener('pointermove', move);
      target.removeEventListener('pointerup', up);
      target.removeEventListener('pointercancel', up);
      desk.shield.className = '';
      desk.ghost.className = '';
      this.el.classList.remove('held');
      if (zone === 'full') { this.frame0 = { ...start }; this.toggleMax(true); }
      else if (zone) { this.before = { ...start }; this.tile(zone); }
      else if (moved) desk.changed(this);
    };
    target.addEventListener('pointermove', move);
    target.addEventListener('pointerup', up);
    target.addEventListener('pointercancel', up);
  }
  /** A page of our own in the window, shown once it is there and dressed for one; `file` is dropped on it. */
  load(url, file) {
    const f = this.frame = $('iframe', '', { src: url, title: this.title, allow: 'fullscreen; clipboard-write; autoplay; xr-spatial-tracking', loading: 'eager' });
    this.el.classList.add('loading');
    let dressed = null;
    const dress = () => {
      let d;
      try { d = f.contentDocument; } catch { return true; }
      if (!d?.body || d === dressed || d.URL === 'about:blank' || d.readyState === 'loading') return false;
      dressed = d;
      this.desk.watch(f.contentWindow, 1 + (this.id % 7));
      d.documentElement.classList.add('in-window');
      d.addEventListener('pointerdown', () => { if (this.desk.active !== this) this.desk.activate(this); }, true);
      f.contentWindow.addEventListener('keydown', (e) => { if (e.key === 'Meta') this.desk.key(e); });
      // Other sites open beside the desk, not in its windows.
      d.addEventListener('click', (e) => { const a = e.target.closest?.('a[href]'); if (a && /^http/.test(a.protocol) && a.origin !== location.origin) a.target = '_blank'; }, true);
      const show = () => this.el.classList.remove('loading');
      if (!this.entry.css) { show(); return true; }
      const link = Object.assign(d.createElement('link'), { rel: 'stylesheet', href: asset(this.entry.css) });
      link.onload = link.onerror = show;
      d.head.append(link);
      return true;
    };
    const early = () => { if (!dress() && f.isConnected && !dressed) requestAnimationFrame(early); };
    f.addEventListener('load', () => {
      dress();
      this.el.classList.remove('loading');
    });
    // A page says something to the desk once its first picture is up; then it can take a file.
    if (file) addEventListener('message', function first(e) { if (e.source !== f.contentWindow) return; removeEventListener('message', first); give(); });
    const give = () => this.give(file);
    this.body.append(f);
    early();
  }
  give(uri) {
    const path = decodeURIComponent(uri.replace(/^file:\/\//, '')), page = this.frame.contentWindow, dataTransfer = new page.DataTransfer();
    dataTransfer.items.add(new page.File([files.read(path)], path.split('/').pop()));
    page.document.body.dispatchEvent(new page.DragEvent('drop', { dataTransfer, bubbles: true, cancelable: true }));
  }
  focusFrame() { if (this.part?.focus) this.part.focus(); else if (this.frame && document.activeElement !== this.frame && !small()) this.frame.focus({ preventScroll: true }); }
  /** What this is and how to have it: a small card under the button. */
  home(button) {
    const open = this.el.querySelector('.home');
    if (open) { open.remove(); return; }
    const h = this.entry.home;
    const card = $('div', 'home own-keys');
    card.append($('p', '', { textContent: this.entry.comment }));
    for (const [label, href, note] of h) {
      const a = $('a', '', { href, textContent: label, target: '_blank', rel: 'noopener' });
      if (note) a.append($('small', '', { textContent: note }));
      card.append(a);
    }
    this.el.append(card);
    appear(card, 'fade');
    card.querySelector('a')?.focus({ preventScroll: true });
    const shut = (e) => { if (e.type === 'keydown' ? e.key !== 'Escape' : card.contains(e.target) || button.contains(e.target)) return; card.remove(); removeEventListener('pointerdown', shut, true); removeEventListener('keydown', shut, true); removeEventListener('blur', shut); };
    addEventListener('pointerdown', shut, true);
    addEventListener('keydown', shut, true);
    addEventListener('blur', shut);
  }
}

// ------------------------------------------------------------------- motion

const MOTION = {
  scale: [[{ opacity: 0, scale: .8 }, { opacity: 1, scale: 1 }], 200, 'cubic-bezier(.2,.8,.3,1)'],
  slide: [[{ opacity: 0, translate: '0 24px' }, { opacity: 1, translate: '0 0' }], 200, 'cubic-bezier(.2,.8,.3,1)'],
  fade: [[{ opacity: 0 }, { opacity: 1 }], 150, 'linear'],
};
function appear(el, how) {
  if (calm.matches) return;
  const [frames, duration, easing] = MOTION[how];
  el.animate(frames, { duration, easing });
}
function vanish(el, duration, how = 'fade') {
  if (!duration || calm.matches) { el.remove(); return; }
  const last = how === 'scale' ? { opacity: 0, scale: .8 } : { opacity: 0 };
  const done = () => el.remove();
  el.animate([{ opacity: 1 }, last], { duration, easing: 'ease-in', fill: 'forwards' }).finished.then(done, done);
}
