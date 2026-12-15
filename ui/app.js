const $ = id => document.getElementById(id);
const SWITCHES = ['replay', 'balance', 'autostart', 'sounds', 'popups'];
const SLIDERS = ['clip_secs', 'mbps', 'mic_volume', 'discord_volume', 'game_volume'];
let cfg = null, setup = null, learning = null, prev = null, rate = 0;
let clipsKey = '', appsKey = '', screensKey = '';

/* ---- talking to the recorder ---- */

const native = !!window.ipc;
const waiting = {};
let seq = 0;
function ask(m) {
  if (!native) return Promise.resolve(mock(m));
  return new Promise((ok, no) => {
    const id = ++seq;
    waiting[id] = [ok, no];
    window.ipc.postMessage(JSON.stringify({ ...m, id }));
  });
}
window.reply = (id, r) => {
  const w = waiting[id];
  delete waiting[id];
  if (!w) return;
  if (r && r.error) w[1](new Error(r.error)); else w[0](r);
};

let sayTimer;
function say(t) {
  $('say').textContent = t;
  $('say').classList.add('on');
  clearTimeout(sayTimer);
  sayTimer = setTimeout(() => $('say').classList.remove('on'), 2600);
}
const fail = e => say(e.message || String(e));

/* ---- words ---- */

const KEYS = { 8: 'Backspace', 9: 'Tab', 13: 'Enter', 19: 'Pause', 20: 'Caps Lock', 32: 'Space', 33: 'Page Up', 34: 'Page Down', 35: 'End', 36: 'Home', 37: 'Left', 38: 'Up', 39: 'Right', 40: 'Down', 44: 'Print Screen', 45: 'Insert', 46: 'Delete', 106: 'Num *', 107: 'Num +', 109: 'Num -', 110: 'Num .', 111: 'Num /', 144: 'Num Lock', 145: 'Scroll Lock', 186: ';', 187: '=', 188: ',', 189: '-', 190: '.', 191: '/', 192: '`', 219: '[', 220: '\\', 221: ']', 222: "'" };
function keyName(k) {
  const v = k.vk;
  if (!v) return 'Set a key';
  const n = KEYS[v] || (v >= 112 && v <= 135 ? 'F' + (v - 111) : v >= 96 && v <= 105 ? 'Num ' + (v - 96) : v >= 48 && v <= 90 ? String.fromCharCode(v) : 'Key ' + v);
  return [k.ctrl && 'Ctrl', k.alt && 'Alt', k.shift && 'Shift', n].filter(Boolean).join('+');
}
const two = n => String(n).padStart(2, '0');
function clock(s) {
  s = Math.round(s);
  const h = Math.floor(s / 3600), m = Math.floor(s / 60) % 60;
  return h ? `${h}:${two(m)}:${two(s % 60)}` : `${m}:${two(s % 60)}`;
}
const span = s => s < 60 ? `${s} s` : s % 60 ? `${Math.floor(s / 60)} min ${s % 60} s` : `${s / 60} min`;
function when(w) {
  const [d, t] = w.split(' ');
  const day = x => `${x.getFullYear()}-${two(x.getMonth() + 1)}-${two(x.getDate())}`;
  const now = new Date();
  if (d === day(now)) return `Today ${t}`;
  if (d === day(new Date(now - 864e5))) return `Yesterday ${t}`;
  return new Date(d + 'T00:00').toLocaleDateString(undefined, { day: 'numeric', month: 'short' }) + ' ' + t;
}

/* ---- settings ---- */

async function put(change) {
  try { cfg = (await ask({ cmd: 'config', config: { ...cfg, ...change } })).config } catch (e) { fail(e) }
  fill();
}

function labels() {
  const secs = +$('clip_secs').value, mbps = +$('mbps').value;
  $('o_secs').textContent = span(secs);
  $('o_mbps').textContent = mbps + ' Mbps';
  for (const k of ['mic', 'discord', 'game']) $('o_' + k).textContent = $(k + '_volume').value + '%';
  $('balhint').textContent = $('balance').checked
    ? 'Each clip is set to these levels, however loud everything was. It gets one volume from start to end, so quiet and loud moments stay that way.'
    : 'These levels are applied as they are, without evening out loud and quiet clips.';
  const mb = (mbps + .8) * secs / 8;
  $('size').textContent = `About ${mb < 1000 ? Math.round(mb / 5) * 5 + ' MB' : (mb / 1000).toFixed(1) + ' GB'} per clip, and the same amount of memory while it runs.`;
  for (const id of SLIDERS) {
    const e = $(id);
    e.style.setProperty('--p', (e.value - e.min) / (e.max - e.min) * 100 + '%');
  }
}

const options = (el, list, val) => el.replaceChildren(...list.map(([v, t]) => new Option(t, v, false, v === val)));

function fill() {
  if (!cfg) return;
  for (const id of SWITCHES) $(id).checked = cfg[id];
  for (const id of SLIDERS) if (!$(id).matches(':active')) $(id).value = cfg[id];
  labels();
  if (![...$('fps').options].some(o => +o.value === cfg.fps)) $('fps').add(new Option(cfg.fps + ' fps', cfg.fps));
  $('fps').value = cfg.fps;

  const main = setup.monitors.find(m => m.primary);
  const mons = [['', main ? `Main monitor (${main.name})` : 'Main monitor'], ...setup.monitors.map(m => [m.id, `${m.name}, ${m.w} × ${m.h}`])];
  if (cfg.monitor && !setup.monitors.some(m => m.id === cfg.monitor.id)) mons.push([cfg.monitor.id, cfg.monitor.name + ' (not connected)']);
  options($('monitor'), mons, cfg.monitor ? cfg.monitor.id : '');
  const mon = cfg.monitor ? setup.monitors.find(m => m.id === cfg.monitor.id) : main;
  const top = mon ? mon.h : 1440;
  const heights = [1440, 1080, 720].filter(h => h < top || h === cfg.height);
  options($('height'), [['0', mon ? `Full (${top}p)` : 'Full'], ...heights.map(h => [String(h), h + 'p'])], String(cfg.height));

  const mics = setup.mics.map(m => [m.id, m.name]);
  let cur = '';
  if (cfg.mic) {
    const hit = setup.mics.find(m => m.id === cfg.mic.id) || setup.mics.find(m => m.name === cfg.mic.name);
    cur = hit ? hit.id : cfg.mic.id;
    if (!hit) mics.push([cfg.mic.id, cfg.mic.name + ' (not connected)']);
  }
  mics.push(['', "Don't record a mic"]);
  options($('mic'), mics, cur);
  $('michint').hidden = !cfg.mic;

  $('dir').textContent = cfg.save_dir;
  document.querySelectorAll('[data-key]').forEach(b => { if (learning !== b) b.textContent = keyName(cfg[b.dataset.key]) });
  screens(prev);
  $('clip').querySelector('kbd').textContent = keyName(cfg.clip_key);
  $('rec').querySelector('kbd').textContent = keyName(cfg.record_key);
}

/* ---- live view ---- */

function draw(id, vals, colour) {
  const c = $(id), r = devicePixelRatio || 1, w = c.clientWidth * r | 0, h = c.clientHeight * r | 0;
  if (c.width !== w || c.height !== h) { c.width = w; c.height = h }
  const g = c.getContext('2d');
  g.clearRect(0, 0, w, h);
  const step = w / vals.length, bw = Math.max(1, Math.round(step * .6));
  vals.forEach((v, i) => {
    const db = v > 0 ? 20 * Math.log10(v) : -99, k = Math.max(0, Math.min(1, (db + 60) / 60)), bh = Math.max(2 * r, k * h);
    g.fillStyle = k > 0 ? colour : '#3b3d44';
    g.fillRect(Math.round(i * step), (h - bh) / 2, bw, bh);
  });
}

function heading(s) {
  if (s.recording) return `Recording ${clock(s.recording)}`;
  if (s.kind === 'off') return 'Replay is off';
  if (!s.video.ok) return s.video.text ? 'Screen capture interrupted' : 'Starting';
  if (s.held >= cfg.clip_secs - 1.5) return `Last ${span(cfg.clip_secs)} ready to clip`;
  return `Last ${Math.floor(s.held)} s ready to clip`;
}

const text = (id, t) => { if ($(id).textContent !== t) $(id).textContent = t };

function show(s) {
  $('app').classList.toggle('recording', s.recording > 0);
  $('app').classList.toggle('off', s.kind === 'off');
  text('title', heading(s));
  if (prev && s.t > prev.t && s.frames >= prev.frames) {
    const f = (s.frames - prev.frames) / ((s.t - prev.t) / 1000);
    rate = rate ? rate * .85 + f * .15 : f;
  }
  prev = s;
  const mon = (cfg.monitor || setup.monitors.find(m => m.primary) || {}).name || '';
  const size = s.size[0] ? `${s.size[0]} × ${s.size[1]}${rate ? ` at ${Math.round(rate)} fps` : ''}` : '';
  text('sub', s.kind === 'off' ? 'Turn on instant replay to save clips.' : [s.now, mon, size].filter(Boolean).join(' · '));
  text('from', span(cfg.clip_secs) + ' ago');
  draw('c0', s.strip[0], '#d9d8d2');
  draw('c1', s.strip[1], '#9aa4ff');
  draw('c2', s.strip[2], '#ffc93c');

  const a = [];
  if (s.mic_gone && cfg.mic) a.push(`${s.mic.text || cfg.mic.name + ' is disconnected'}. Everything else is still being recorded, and the mic will be picked up again as soon as it's back.`);
  if (!s.video.ok && s.video.text && s.kind !== 'off') a.push(s.video.text[0].toUpperCase() + s.video.text.slice(1) + '. Snag keeps retrying.');
  $('alert').hidden = !a.length;
  text('alert', a.join(' '));
  text('keynote', s.hotkeys);
  $('keynote').hidden = !s.hotkeys;
  $('rec').querySelector('span').textContent = s.recording ? 'Stop' : 'Record';
  $('clip').disabled = s.saving || !cfg.replay;

  const sk = JSON.stringify((s.screens || []).map(x => [x.id, x.video]));
  if (sk !== screensKey && !learning) { screensKey = sk; screens(s) }
  const ck = JSON.stringify([s.clips.map(c => c.path), cfg.clip_key, cfg.clip_secs, new Date().getDate()]);
  if (ck !== clipsKey) { clipsKey = ck; clips(s.clips) }
  const ak = JSON.stringify([s.apps, cfg.folders]);
  if (ak !== appsKey && !$('apps').contains(document.activeElement)) { appsKey = ak; apps(s.apps) }
}

function el(tag, cls, txt) {
  const e = document.createElement(tag);
  if (cls) e.className = cls;
  if (txt != null) e.textContent = txt;
  return e;
}
const ICONS = {
  copy: '<rect x="5.5" y="5.5" width="8" height="8" rx="1.8"/><path d="M10.5 5.5V4A1.5 1.5 0 0 0 9 2.5H4A1.5 1.5 0 0 0 2.5 4v5A1.5 1.5 0 0 0 4 10.5h1.5"/>',
  show: '<path d="M2 11.8V4.3c0-.7.5-1.2 1.2-1.2h2.6l1.5 1.6h5.5c.7 0 1.2.5 1.2 1.2v5.900c0 .7-.5 1.200-1.200 1.200H3.200c-.7 0-1.200-.5-1.200-1.200z"/>',
};

function clips(list) {
  const box = $('clips');
  if (!list.length) {
    box.style.display = 'block';
    box.replaceChildren(el('p', 'empty', `Nothing yet. Press ${keyName(cfg.clip_key)} to save the last ${span(cfg.clip_secs)}.`));
    return;
  }
  box.style.display = '';
  box.replaceChildren(...list.map(c => {
    const card = el('div', 'clip'), pic = el('button', 'pic'), img = new Image();
    pic.title = 'Play';
    pic.setAttribute('aria-label', `Play ${c.folder}, ${when(c.when)}`);
    pic.onclick = () => ask({ cmd: 'open', path: c.path }).catch(fail);
    img.alt = '';
    img.loading = 'lazy';
    img.onerror = () => img.remove();
    img.src = native ? '/thumb/' + encodeURIComponent(c.path) : c.thumb;
    pic.append(img, el('span', 'len num', clock(c.secs)));
    if (c.mic === 'missing' || c.mic === 'silent') pic.append(el('span', 'nomic', c.mic === 'missing' ? 'Mic dropped out' : 'Mic silent'));
    const meta = el('div', 'meta'), name = el('div'), acts = el('div', 'mini');
    name.append(el('strong', '', c.folder), el('small', 'num', when(c.when)));
    for (const [cmd, label, done] of [['copy', 'Copy, to paste into Discord', 'Copied. Paste it anywhere.'], ['show', 'Show in folder']]) {
      const b = el('button');
      b.title = label;
      b.setAttribute('aria-label', label);
      b.innerHTML = `<svg viewBox="0 0 16 16">${ICONS[cmd]}</svg>`;
      b.onclick = () => ask({ cmd, path: c.path }).then(() => done && say(done)).catch(fail);
      acts.append(b);
    }
    meta.append(name, acts);
    card.append(pic, meta);
    return card;
  }));
}

function apps(seen) {
  const list = seen.slice(0, 5).map(a => [a.exe, a.folder]);
  for (const [exe, folder] of Object.entries(cfg.folders)) if (!list.some(a => a[0].toLowerCase() === exe)) list.push([exe, folder]);
  $('apps').replaceChildren(...(list.length ? [el('p', 'hint', 'Recently on screen. Edit a name to change which folder it uses.')] : []), ...list.map(([exe, folder]) => {
    const row = el('label', 'app-row'), i = el('input'), name = el('span', '', exe);
    name.title = exe;
    i.type = 'text';
    i.value = folder;
    i.spellcheck = false;
    i.onkeydown = e => { if (e.key === 'Enter') i.blur() };
    i.onchange = () => {
      const f = { ...cfg.folders }, v = i.value.trim();
      if (v) f[exe.toLowerCase()] = v; else delete f[exe.toLowerCase()];
      appsKey = '';
      put({ folders: f });
    };
    row.append(name, i);
    return row;
  }));
}

/* ---- controls ---- */

for (const id of SWITCHES) $(id).onchange = e => put({ [id]: e.target.checked });
for (const id of SLIDERS) {
  $(id).oninput = labels;
  $(id).onchange = e => put({ [id]: +e.target.value });
}
$('fps').onchange = e => put({ fps: +e.target.value });
$('height').onchange = e => put({ height: +e.target.value });
const device = (list, id) => { const m = list.find(m => m.id === id); return m ? { id: m.id, name: m.name } : null };
$('monitor').onchange = e => {
  const d = device(setup.monitors, e.target.value);
  const main = d || setup.monitors.find(m => m.primary) || {};
  put({ monitor: d, height: 0, screens: cfg.screens.filter(s => s.monitor.id !== main.id) });
};
$('mic').onchange = e => put({ mic: device(setup.mics, e.target.value) });
$('clip').onclick = () => ask({ cmd: 'clip' }).catch(fail);
$('rec').onclick = () => ask({ cmd: 'record' }).catch(fail);
$('folder').onclick = () => ask({ cmd: 'folder', path: cfg.save_dir }).catch(fail);
$('dir').onclick = async () => {
  const r = await ask({ cmd: 'pick' });
  if (r.path) put({ save_dir: r.path });
};

// Every key in use, by what it does, so a new one can't clash.
const allKeys = () => [['clip_key', cfg.clip_key], ['record_key', cfg.record_key], ...cfg.screens.map((s, i) => ['screen' + i, s.key])];

/** Wait for the next key pressed. Returns it if it's usable for `slot`, otherwise says why and returns nothing. */
async function learnKey(b, slot) {
  if (learning) return;
  learning = b;
  b.classList.add('wait');
  b.textContent = 'Press a key';
  let got;
  try {
    const end = Date.now() + 8000;
    await ask({ cmd: 'learn' });
    while (got === undefined && Date.now() < end) {
      await new Promise(r => setTimeout(r, 80));
      const r = await ask({ cmd: 'learn' });
      if (r.done) got = r.key;
    }
    if (got === undefined) await ask({ cmd: 'learn', stop: true });
  } catch (e) { fail(e) }
  learning = null;
  b.classList.remove('wait');
  b.blur();
  const bare = got && !(got.ctrl || got.alt || got.shift);
  if (bare && ((got.vk >= 48 && got.vk <= 90) || [8, 9, 13, 32].includes(got.vk))) say('Add Ctrl, Alt or Shift, or it will go off while you type.');
  else if (got && allKeys().some(([s, k]) => s !== slot && k.vk && keyName(k) === keyName(got))) say('That key is already used for something else.');
  else if (got) return got;
  fill();
}

document.querySelectorAll('[data-key]').forEach(b => b.onclick = async () => {
  const got = await learnKey(b, b.dataset.key);
  if (got) put({ [b.dataset.key]: got });
});

const pixels = m => m ? m.w * m.h : 0;
function screens(status) {
  const main = cfg.monitor ? setup.monitors.find(m => m.id === cfg.monitor.id) : setup.monitors.find(m => m.primary);
  const live = id => ((status || {}).screens || []).find(x => x.id === id);
  $('screens').replaceChildren(...cfg.screens.map((s, i) => {
    const row = el('div', 'scr'), name = el('span', '', s.monitor.name), key = el('button', 'key'), x = el('button', 'x', '×');
    const m = setup.monitors.find(m => m.id === s.monitor.id), l = live(s.monitor.id);
    const note = !m ? ['Not connected', true] : l && !l.video.ok && l.video.text ? [l.video.text, true] : [`${m.w} × ${m.h}`, false];
    name.append(el('small', note[1] ? 'warn' : '', note[0]));
    key.textContent = learning && learning.dataset.screen === String(i) ? 'Press a key' : keyName(s.key);
    key.dataset.screen = i;
    key.setAttribute('aria-label', `Change the key that saves a clip of ${s.monitor.name}`);
    key.onclick = async () => {
      const got = await learnKey(key, 'screen' + i);
      if (got) put({ screens: cfg.screens.map((t, j) => j === i ? { ...t, key: got } : t) });
    };
    x.title = x.ariaLabel = `Stop keeping a replay of ${s.monitor.name}`;
    x.onclick = () => put({ screens: cfg.screens.filter((_, j) => j !== i) });
    row.append(name, key, x);
    return row;
  }));
  const free = setup.monitors.filter(m => m !== main && !cfg.screens.some(s => s.monitor.id === m.id));
  $('addscreen').hidden = !free.length;
  options($('addscreen'), [['', cfg.screens.length ? 'Add another monitor' : 'Add a monitor'], ...free.map(m => [m.id, `${m.name}, ${m.w} × ${m.h}`])], '');
  const extra = cfg.screens.reduce((t, s) => t + Math.min(1, pixels(setup.monitors.find(m => m.id === s.monitor.id)) / (pixels(main) || 1)), 0);
  const mb = cfg.mbps * extra * cfg.clip_secs / 8;
  $('screenhint').textContent = !setup.monitors.length || (setup.monitors.length < 2 && !cfg.screens.length)
    ? 'Only one monitor is connected.'
    : cfg.screens.length
      ? `Each one keeps its own replay and saves with its own key. Sound is the same as the main clip. Uses about ${Math.round(mb / 5) * 5} MB more memory.`
      : 'Keep a replay of another monitor too, saved with its own key.';
}

$('addscreen').onchange = async e => {
  const m = setup.monitors.find(m => m.id === e.target.value);
  if (!m) return;
  await put({ screens: [...cfg.screens, { monitor: { id: m.id, name: m.name }, key: { ctrl: false, alt: false, shift: false, vk: 0 } }] });
  const b = document.querySelector(`[data-screen="${cfg.screens.length - 1}"]`);
  if (b) b.click();
};

addEventListener('keydown', e => {
  if (learning || e.key === 'F5' || (e.ctrlKey && ['r', 'p', 'f'].includes(e.key.toLowerCase()))) e.preventDefault();
}, true);
addEventListener('contextmenu', e => e.preventDefault());

async function poll() {
  try {
    if (!cfg) { setup = await ask({ cmd: 'setup' }); cfg = setup.config; fill() }
    if (!document.hidden) show(await ask({ cmd: 'status' }));
  } catch (e) {
    console.error(e);
    text('title', "Snag isn't running");
    text('sub', 'Open it again from the Start menu.');
    cfg = null;
  }
  setTimeout(poll, cfg ? 250 : 1000);
}

// Mics and monitors come and go, so refresh those lists now and then.
setInterval(async () => {
  if (!cfg || document.hidden || learning || document.activeElement.tagName === 'SELECT') return;
  try {
    const s = await ask({ cmd: 'setup' }), was = JSON.stringify(setup);
    setup = s;
    cfg = s.config;
    if (JSON.stringify(s) !== was) fill();
  } catch { /* poll() reports it */ }
}, 4000);

/* ---- sample data, so the page also opens in a normal browser while working on it ---- */

function mock(m) {
  const M = mock, t = performance.now(), bad = location.hash === '#bad';
  M.cfg ??= { replay: true, clip_key: { alt: true, vk: 119 }, record_key: { alt: true, vk: 118 }, monitor: null, clip_secs: 45, mbps: 45, fps: 60, height: 0, mic: { id: 'q', name: 'Microphone (USB Mic)' }, mic_volume: 100, discord_volume: 100, game_volume: 100, balance: true, save_dir: 'C:\\Users\\you\\Videos\\Clips', autostart: true, sounds: true, popups: true, folders: {}, screens: [] };
  if (m.cmd === 'config') M.cfg = m.config;
  if (m.cmd === 'record') M.rec = M.rec ? 0 : Date.now();
  if (m.cmd === 'setup' || m.cmd === 'config') return {
    config: M.cfg,
    mics: [{ id: 'q', name: 'Microphone (USB Mic)' }, { id: 'n', name: 'Headset Microphone (Headset)' }],
    monitors: [{ id: 'a', name: 'Monitor A', primary: true, w: 2560, h: 1440 }, { id: 'b', name: 'Monitor B', w: 2560, h: 1440 }, { id: 'c', name: 'Monitor C', w: 1080, h: 1920 }],
  };
  if (m.cmd !== 'status') return {};
  const k = Math.floor(t / 375), w = (i, s) => Math.abs(Math.sin((i + k) * s) * Math.cos((i + k) * s * .37));
  const talk = (s, v) => Array.from({ length: 120 }, (_, i) => w(i, s) > .5 ? .3 * w(i, v) : .0005);
  const clip = (folder, when, secs, mic, h) => ({ folder, when, secs, mic, path: folder + when, thumb: `data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 16 9'><rect width='16' height='9' fill='hsl(${h} 25%25 32%25)'/></svg>` });
  return {
    kind: M.rec ? 'recording' : !M.cfg.replay ? 'off' : bad ? 'bad' : 'ready',
    held: 45, frames: t * .06, t, size: [2560, 1440], video: { ok: true, text: 'on' },
    mic: { ok: !bad, text: bad ? 'Microphone (USB Mic) is disconnected' : 'on' }, mic_gone: bad,
    recording: M.rec ? (Date.now() - M.rec) / 1000 + .01 : 0, saving: false, now: 'Valorant',
    strip: [Array.from({ length: 120 }, (_, i) => .02 + .5 * w(i, .71)), talk(.09, 1.7), Array.from({ length: 120 }, (_, i) => bad && i > 80 ? 0 : w(i, .13) > .55 ? .3 * w(i, 1.9) : .0005)],
    clips: [clip('Valorant', '2026-12-14 23:38', 45, 'ok', 350), clip('Rocket League', '2026-12-14 22:10', 45, 'ok', 215), clip('Desktop', '2026-12-13 01:12', 38, 'missing', 40), clip("Tom Clancy's Rainbow Six  Siege", '2026-12-12 20:47', 754, 'ok', 190)],
    apps: [{ exe: 'VALORANT-Win64-Shipping.exe', folder: 'Valorant' }, { exe: 'brave.exe', folder: 'Desktop' }],
    screens: M.cfg.screens.map(s => ({ id: s.monitor.id, name: s.monitor.name, video: { ok: true, text: 'on' }, size: [2560, 1440], held: 45, dropped: 0 })),
    hotkeys: bad ? 'Clip key is also used by another app. It still works here, but that app will react too.' : '',
  };
}
poll();
