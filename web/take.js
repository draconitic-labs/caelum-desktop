// This computer's window: where the desktop itself is.

const HOME = 'https://github.com/draconitic-labs/caelum-desktop';

export default async function (w) {
  const box = Object.assign(document.createElement('div'), { className: 'steps own-keys' });
  box.innerHTML = `<img src="/computer/icons/start.svg" alt="">
<p>Caelum, a desktop for Linux.</p>
<p><a href="${HOME}#install" target="_blank" rel="noopener">Install it</a> <small>Fedora 44</small> · <a href="${HOME}" target="_blank" rel="noopener">Source</a> <small>GitHub</small></p>`;
  w.body.append(box);
  return null;
}
