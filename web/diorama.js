// Diorama's window: the scenes, and the one behind the windows now.

import { Wall } from './wall.js';

export default async function (w, { desk }) {
  const box = Object.assign(document.createElement('div'), { className: 'scenes own-keys' });
  w.body.append(box);
  const all = await Wall.all(), wall = desk.wall;
  const mark = () => { for (const b of box.children) b.setAttribute('aria-pressed', String(b.name === wall.scene)); };
  for (const s of all) {
    const b = Object.assign(document.createElement('button'), { type: 'button', name: s.name });
    b.append(Object.assign(document.createElement('img'), { src: s.card, alt: '', loading: 'lazy' }), Object.assign(document.createElement('span'), { textContent: s.title }));
    b.addEventListener('click', () => { wall.show(s.name); mark(); });
    box.append(b);
  }
  mark();
  return null;
}
