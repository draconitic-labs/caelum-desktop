// The picture behind the windows: a still of the hour it is, then one of
// Diorama's scenes, live in a frame of its own.

import { asset } from './desk.js';

const SCENES = '/scenes/';
const calm = matchMedia('(prefers-reduced-motion: reduce)');

export class Wall {
  constructor(el, still) {
    this.el = el;
    this.scene = null;
    el.style.backgroundImage = `url("${still(this.hour())}")`;
    addEventListener('pointermove', (e) => this.lean(e), { capture: true, passive: true });
  }
  hour() { return Math.floor(new Date().getHours() / 6) * 6; }
  /** The scenes there are to choose from. */
  static async all() {
    return (await fetch(asset('scenes.json'))).json();
  }
  async show(name) {
    if (this.scene === name) return;
    this.scene = name;
    const old = this.frame;
    if (calm.matches || navigator.connection?.saveData) return;
    const f = this.frame = Object.assign(document.createElement('iframe'), { src: `${SCENES}embed/${name}/`, title: '', tabIndex: -1 });
    f.setAttribute('aria-hidden', 'true');
    f.style.opacity = 0;
    f.addEventListener('load', () => {
      f.style.opacity = 1;
      this.pause(this.paused);
      try { this.loaded?.(f.contentWindow); } catch {}
      setTimeout(() => old?.remove(), 900);
    }, { once: true });
    this.el.append(f);
  }
  /** Nothing of it can be seen: no need to draw it. */
  pause(on) {
    this.paused = on;
    // A frame that is not shown gets no turns to draw.
    if (this.frame) this.frame.hidden = !!on;
  }
  lean(e) {
    if (e.pointerType !== 'mouse' || this.paused || !this.frame) return;
    try {
      const w = this.frame.contentWindow, box = w.document.getElementById('show');
      box?.dispatchEvent(new w.PointerEvent('pointermove', { clientX: e.clientX, clientY: e.clientY, pointerType: 'mouse' }));
    } catch {}
  }
}
