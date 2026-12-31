// A viewer for files: pictures, sound, films, and text you can change.

const PICTURES = { png: 'png', jpg: 'jpeg', jpeg: 'jpeg', gif: 'gif', webp: 'webp', avif: 'avif', svg: 'svg+xml', bmp: 'bmp', ico: 'x-icon' };
const SOUND = { mp3: 'mpeg', ogg: 'ogg', oga: 'ogg', opus: 'ogg', wav: 'wav', flac: 'flac', m4a: 'mp4' };
const FILM = { mp4: 'mp4', webm: 'webm', mov: 'mp4', ogv: 'ogg' };

const isText = (b) => { const s = b.subarray(0, 4000); if (s.includes(0)) return false; try { new TextDecoder('utf-8', { fatal: true }).decode(b.length > 4000 ? s.subarray(0, 3990) : s); return true; } catch { return b.length > 4000 && !s.includes(0); } };

export default function (w, { files, what }) {
  const path = decodeURIComponent((what[0] ?? '').replace(/^file:\/\//, ''));
  const name = path.split('/').pop(), end = name.split('.').pop().toLowerCase(), bytes = files.read(path);
  if (!bytes) return null;
  const kind = PICTURES[end] ? 'image/' + PICTURES[end] : SOUND[end] ? 'audio/' + SOUND[end] : FILM[end] ? 'video/' + FILM[end] : end === 'pdf' ? 'application/pdf' : isText(bytes) ? 'text/plain' : 'application/octet-stream';
  const address = URL.createObjectURL(new Blob([bytes.slice()], { type: kind }));
  const box = Object.assign(document.createElement('div'), { className: 'view own-keys' });
  w.body.append(box);
  w.rename(name);
  const part = { closed: () => URL.revokeObjectURL(address), opened: () => box.firstElementChild?.focus?.() };
  const add = (tag, more) => { const el = Object.assign(document.createElement(tag), more); box.append(el); return el; };
  if (kind.startsWith('image/')) add('img', { src: address, alt: name });
  else if (kind.startsWith('audio/')) add('audio', { src: address, controls: true, autoplay: true });
  else if (kind.startsWith('video/')) add('video', { src: address, controls: true, autoplay: true, playsInline: true });
  else if (kind === 'text/plain') {
    const t = add('textarea', { value: new TextDecoder().decode(bytes), spellcheck: false });
    t.setAttribute('aria-label', name);
    let wait;
    const save = () => { clearTimeout(wait); wait = 0; files.write(path, t.value); };
    t.addEventListener('input', () => { clearTimeout(wait); wait = setTimeout(save, 400); });
    part.closed = () => { if (wait) save(); URL.revokeObjectURL(address); };
  } else add('a', { href: address, download: name, textContent: 'Save ' + name });
  return part;
}
