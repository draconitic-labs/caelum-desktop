// Keeps the visitor's own files in this browser between visits.

const HOME = '/home/guest/';
const LIMIT = 40e6;

const done = (r) => new Promise((yes, no) => { r.onsuccess = () => yes(r.result); r.onerror = () => no(r.error); });

export async function keep(files) {
  let db;
  try {
    const r = indexedDB.open('desk', 1);
    r.onupgradeneeded = () => r.result.createObjectStore('files');
    db = await done(r);
    const store = db.transaction('files').objectStore('files');
    const [names, all] = await Promise.all([done(store.getAllKeys()), done(store.getAll())]);
    names.forEach((path, i) => (all[i] ? files.write(path, all[i]) : files.remove(path)));
  } catch { return; } // a private window: nothing is kept
  const changed = new Set();
  let wait = 0;
  const save = () => {
    wait = 0;
    const store = db.transaction('files', 'readwrite').objectStore('files');
    for (const path of changed) {
      const b = files.read(path);
      if (!b) store.put(null, path); // gone, and it stays gone
      else if (b.length < LIMIT) store.put(b.slice(), path);
    }
    changed.clear();
  };
  files.watch((path) => {
    if (!path.startsWith(HOME) || /^\.(cache|config\/caelum\/caelum\.toml)/.test(path.slice(HOME.length))) return;
    changed.add(path);
    wait ||= setTimeout(save, 500);
  });
  addEventListener('pagehide', () => { if (wait) { clearTimeout(wait); save(); } });
}
