'use strict';
// Artemis UI - zero framework. Talks to Rust through window.__TAURI__ (app.withGlobalTauri = true).
const { invoke, convertFileSrc } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const dialog = window.__TAURI__.dialog;
const appWindow = window.__TAURI__.window.getCurrentWindow();

const $ = (s, r = document) => r.querySelector(s);
const $$ = (s, r = document) => [...r.querySelectorAll(s)];
const esc = s => String(s ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
const base = p => String(p || '').split(/[\\/]/).filter(Boolean).pop() || '';

const THEMES = [
  { id: 'midnight-amber', name: 'Midnight Amber', bg: '#100d0a', surface: '#191510', elevated: '#241e17', border: '#3b3024', accent: '#e7a83e' },
  { id: 'steam-slate', name: 'Steam Slate', bg: '#0b111a', surface: '#111b27', elevated: '#1a2736', border: '#2b3b4e', accent: '#66a8ff' },
  { id: 'cyberpunk-neon', name: 'Cyberpunk Neon', bg: '#100d18', surface: '#191526', elevated: '#241e35', border: '#403354', accent: '#00e5ff' },
  { id: 'oled-pitch-black', name: 'OLED Pitch Black', bg: '#000000', surface: '#080808', elevated: '#111111', border: '#424242', accent: '#8ab4ff' },
];
const ACCENTS = [
  { name: 'Amber', color: '#f4b740' }, { name: 'Sky Blue', color: '#48a9ff' },
  { name: 'Emerald', color: '#34d399' }, { name: 'Violet', color: '#a78bfa' },
  { name: 'Crimson', color: '#ef4444' }, { name: 'Rose', color: '#f472b6' },
];
const validAccent = color => /^#[\da-f]{6}$/i.test(color || '');
const themeById = id => THEMES.find(theme => theme.id === id) || THEMES[0];
function accentForeground(color) {
  const channels = [1, 3, 5].map(i => parseInt(color.slice(i, i + 2), 16) / 255)
    .map(value => value <= .04045 ? value / 12.92 : ((value + .055) / 1.055) ** 2.4);
  return channels[0] * .2126 + channels[1] * .7152 + channels[2] * .0722 > .179 ? '#111111' : '#ffffff';
}
function applyAppearance(theme, accent, ambientGlow) {
  const root = document.documentElement;
  const activeTheme = themeById(theme);
  root.dataset.theme = activeTheme.id;
  root.style.setProperty('--accent-foreground', accentForeground(validAccent(accent) ? accent : activeTheme.accent));
  $('meta[name="theme-color"]')?.setAttribute('content', activeTheme.bg);
  if (validAccent(accent)) root.style.setProperty('--accent', accent);
  else root.style.removeProperty('--accent');
  root.classList.toggle('ambient-glow', ambientGlow !== false);
  if (ambientGlow === false) {
    clearAmbientGlow(activeGlowCard);
    root.classList.remove('glow-active');
  }
}
function applyUIStyle(style) {
  document.body.dataset.uiStyle = style === 'classic' ? 'classic' : 'modern';
}

const VIEWS = ['library', 'favorites', 'recent', 'stats', 'downloads'];
const ACTIVE = ['queued', 'probing', 'downloading', 'waiting_network', 'extracting'];
const QUEUE_PENDING = [...ACTIVE, 'paused', 'paused_disk_full'];
const S = {
  games: [], jobs: [], settings: {}, running: new Map(), rev: {}, q: '', collection: null,
  view: VIEWS.includes(localStorage.view) ? localStorage.view : 'library',
  sort: localStorage.sort || 'title',
  // running: game id -> session start in ms (this window's clock)
  playSessions: [],
  drawer: null, // { id, size } while the details drawer is open
  ctxId: null,  // game id for the right-click context menu
  disk: { sig: '', status: 'idle', bytes: 0, counted: 0, games: [] },
};
let queueCycleActive = false, queueCycleClean = false, queueCompletedAtStart = new Set();
let shutdownCountdownTimer = null, shutdownDeadline = 0;
const byId = id => S.games.find(g => g.id === id);

// ---------- formatting ----------
const fmtBytes = n => {
  if (n == null) return '-';
  const u = ['B', 'KB', 'MB', 'GB', 'TB']; let i = 0;
  while (n >= 1024 && i < 4) { n /= 1024; i++; }
  return n.toFixed(i === 0 ? 0 : n < 10 ? 2 : 1) + ' ' + u[i];
};
const fmtEta = s => s >= 3600 ? `${Math.floor(s / 3600)}h ${Math.floor(s % 3600 / 60)}m` : s >= 60 ? `${Math.floor(s / 60)}m ${Math.floor(s % 60)}s` : `${Math.ceil(s)}s`;
const fmtPlay = s => s < 60 ? 'Not played yet' : s < 3600 ? `${Math.floor(s / 60)} min played` : `${(s / 3600).toFixed(s < 36000 ? 1 : 0)} h played`;
/** Poster card subtitle: always playtime, never a date. */
const fmtPoster = g => {
  const s = g.playtime_seconds || 0;
  if (s >= 3600) return `${Number((s / 3600).toFixed(1))} hrs played`;
  if (s >= 60) return `${Math.floor(s / 60)} min played`;
  return g.last_played > 0 ? 'Under 1 min played' : 'Not played yet';
};
const fmtPlayShort = s => !s || s < 60 ? '0 min' : s < 3600 ? `${Math.floor(s / 60)} min` : `${(s / 3600).toFixed(s < 36000 ? 1 : 0)} h`;
const fmtAgo = t => {
  if (!t) return 'Never';
  const d = Date.now() / 1000 - t;
  if (d < 60) return 'Just now';
  if (d < 3600) return `${Math.floor(d / 60)} min ago`;
  if (d < 86400) return `${Math.floor(d / 3600)} h ago`;
  if (d < 2592000) return `${Math.floor(d / 86400)} days ago`;
  return new Date(t * 1000).toLocaleDateString();
};

/** Calendar-day label for the Continue Playing shelf: Today / Yesterday / 3 days ago / a date. */
const fmtDay = t => {
  if (!t) return 'Never';
  const d = new Date(t * 1000), now = new Date();
  const days = Math.round((new Date(now.getFullYear(), now.getMonth(), now.getDate()) - new Date(d.getFullYear(), d.getMonth(), d.getDate())) / 86400000);
  if (days <= 0) return 'Today';
  if (days === 1) return 'Yesterday';
  if (days < 30) return `${days} days ago`;
  return d.toLocaleDateString(undefined, { year: 'numeric', month: 'short', day: 'numeric' });
};
const fmtPlayedLabel = s => !s || s < 60 ? 'Under 1 min played' : `${fmtPlayShort(s)} played`;

// ---------- plumbing ----------
function toast(msg, kind = '') {
  const t = document.createElement('div');
  t.className = 'toast ' + kind; t.textContent = msg;
  $('#toasts').append(t);
  setTimeout(() => t.classList.add('out'), 3800);
  setTimeout(() => t.remove(), 4300);
}
/** invoke() that toasts failures and returns undefined on error (null/value on success). */
async function call(cmd, args) {
  try { return await invoke(cmd, args); }
  catch (e) { toast(typeof e === 'string' ? e : (e?.message || 'Unexpected error'), 'err'); return undefined; }
}
let renderTimer;
const render = () => { clearTimeout(renderTimer); renderTimer = setTimeout(renderNow, 40); };
async function loadGames() { const g = await call('get_games'); if (g) S.games = g; render(); }
async function loadPlaySessions() {
  const sessions = await call('get_play_sessions');
  if (sessions) { S.playSessions = sessions; if (S.view === 'stats') render(); }
}

function modal(html, cls = '') {
  closeCtxMenu();
  const bg = document.createElement('div');
  bg.className = 'modal-bg';
  bg.innerHTML = `<div class="modal ${cls}" role="dialog">${html}</div>`;
  bg.addEventListener('mousedown', e => { if (e.target === bg) closeModal(bg); });
  $('#modal-root').append(bg);
  $('input:not([type=checkbox]):not([type=range]), .btn.primary', bg)?.focus();
  return bg;
}

function releaseImageSources(root) {
  $$('img', root).forEach(img => {
    img.onload = null;
    img.onerror = null;
    img.removeAttribute('src');
    img.removeAttribute('srcset');
  });
  $$('[style]', root).forEach(element => element.style.removeProperty('--img'));
}
function closeModal(m) {
  releaseImageSources(m);
  m.remove();
}

// ---------- card grid zoom ----------
const cardSizeLabel = px => px <= 150 ? 'Small' : px >= 200 ? 'Large' : 'Medium';
function applyCardSize(px) {
  const val = Math.min(230, Math.max(130, Math.round(Number(px) || 170)));
  document.documentElement.style.setProperty('--card-w', `${val}px`);
  const slider = $('#zoom'), lbl = $('#zoom-lbl');
  if (slider) slider.value = String(val);
  if (lbl) lbl.textContent = cardSizeLabel(val);
  return val;
}

// ---------- library ----------
const artUrl = g => g.cover_path ? `${convertFileSrc(g.cover_path)}?v=${S.rev[g.id] || 0}` : '';
const logoUrl = g => g.logo_path ? `${convertFileSrc(g.logo_path)}?v=${S.rev['l' + g.id] || 0}` : '';
const hueOf = t => [...t].reduce((h, c) => (h * 31 + c.charCodeAt(0)) % 360, 7);
const posterColorCache = new Map();
const attemptedHeroFetches = new Set();
let activeGlowCard = null;
let hoveredAmbientGameId = null, ambientLayerIndex = 0, ambientBackdropSrc = null, ambientBackdropRequest = 0;
let ambientBackdropTimer = null;
function updateAmbientBackdrop(gameId = null) {
  if (document.body.dataset.uiStyle !== 'modern' || document.body.classList.contains('eco-paused')) return;
  const preferred = gameId ? byId(gameId) : null;
  const recent = sorted(S.games.filter(g => g.last_played > 0 && g.cover_path), 'recent')[0];
  const game = preferred?.cover_path ? preferred : recent;
  const src = game ? artUrl(game) : '';
  if (src === ambientBackdropSrc) return;
  ambientBackdropSrc = src;
  const request = ++ambientBackdropRequest;
  const backdrop = $('#ambient-backdrop'), layers = $$('.ambient-layer', backdrop);
  if (!src) {
    layers.forEach(layer => layer.classList.remove('active'));
    return;
  }
  const nextIndex = 1 - ambientLayerIndex, nextLayer = layers[nextIndex], img = $('img', nextLayer);
  let settled = false;
  const show = () => {
    if (settled || request !== ambientBackdropRequest) return;
    settled = true;
    nextLayer.classList.add('active');
    layers[ambientLayerIndex].classList.remove('active');
    ambientLayerIndex = nextIndex;
  };
  img.onload = show;
  img.onerror = () => {
    if (settled || request !== ambientBackdropRequest) return;
    settled = true;
    layers.forEach(layer => layer.classList.remove('active'));
  };
  img.src = src;
  if (img.complete && img.naturalWidth) show();
}
function scheduleAmbientBackdrop(gameId = null, delay = 140) {
  clearTimeout(ambientBackdropTimer);
  ambientBackdropTimer = setTimeout(() => {
    ambientBackdropTimer = null;
    updateAmbientBackdrop(gameId);
  }, delay);
}
function releaseAmbientBackdrop() {
  ambientBackdropRequest++;
  ambientBackdropSrc = null;
  $$('.ambient-layer', $('#ambient-backdrop')).forEach(layer => {
    layer.classList.remove('active');
    const img = $('img', layer);
    img.onload = null;
    img.onerror = null;
    img.removeAttribute('src');
    img.removeAttribute('srcset');
  });
}
function updateEcoMode() {
  const shouldPause = document.hidden || S.running.size > 0;
  const wasPaused = document.body.classList.contains('eco-paused');
  document.body.classList.toggle('eco-paused', shouldPause);
  if (shouldPause) {
    clearTimeout(ambientBackdropTimer);
    ambientBackdropTimer = null;
    if (!wasPaused) {
      clearAmbientGlow(activeGlowCard);
      document.documentElement.classList.remove('glow-active');
      releaseAmbientBackdrop();
    }
    return;
  }
  if (wasPaused) scheduleAmbientBackdrop(hoveredAmbientGameId, 0);
}
function samplePosterColor(img) {
  if (!img) return Promise.resolve(null);
  const src = img.currentSrc || img.src;
  if (posterColorCache.has(src)) return Promise.resolve(posterColorCache.get(src));
  return new Promise(resolve => {
    const sample = () => {
      let color = null;
      if (img.naturalWidth) {
        try {
          const canvas = document.createElement('canvas'), ctx = canvas.getContext('2d', { willReadFrequently: true });
          canvas.width = 20; canvas.height = 30;
          ctx.drawImage(img, 0, 0, canvas.width, canvas.height);
          const pixels = ctx.getImageData(0, 0, canvas.width, canvas.height).data, buckets = new Map();
          for (let i = 0; i < pixels.length; i += 4) {
            const r = pixels[i], g = pixels[i + 1], b = pixels[i + 2], a = pixels[i + 3];
            if (a < 160 || (r + g + b) / 3 < 26 || (r + g + b) / 3 > 248) continue;
            const key = `${r >> 5},${g >> 5},${b >> 5}`;
            const bucket = buckets.get(key) || { count: 0, r: 0, g: 0, b: 0 };
            bucket.count++; bucket.r += r; bucket.g += g; bucket.b += b;
            buckets.set(key, bucket);
          }
          const dominant = [...buckets.values()].sort((a, b) => b.count - a.count)[0];
          if (dominant) color = `rgb(${Math.round(dominant.r / dominant.count)}, ${Math.round(dominant.g / dominant.count)}, ${Math.round(dominant.b / dominant.count)})`;
        } catch (_) {
          color = null;
        }
      }
      posterColorCache.set(src, color);
      resolve(color);
    };
    if (img.complete) sample();
    else {
      img.addEventListener('load', sample, { once: true });
      img.addEventListener('error', () => { posterColorCache.set(src, null); resolve(null); }, { once: true });
    }
  });
}
function clearAmbientGlow(card) {
  if (!card || activeGlowCard !== card) return;
  activeGlowCard = null;
  document.documentElement.classList.remove('glow-active');
  card.style.removeProperty('--poster-glow');
  $('#view').style.removeProperty('--poster-glow');
  $('#view').style.removeProperty('--glow-x');
}
async function setAmbientGlow(card, event) {
  activeGlowCard = card;
  document.documentElement.classList.add('glow-active');
  card.style.setProperty('--poster-glow', 'var(--acc)');
  const view = $('#view'), rect = view.getBoundingClientRect();
  view.style.setProperty('--glow-x', `${Math.max(0, Math.min(100, ((event?.clientX ?? rect.left + rect.width / 2) - rect.left) / rect.width * 100))}%`);
  view.style.setProperty('--poster-glow', 'var(--acc)');
  const color = await samplePosterColor($('img', card));
  if (activeGlowCard === card && document.documentElement.classList.contains('ambient-glow') && color) {
    card.style.setProperty('--poster-glow', color);
    view.style.setProperty('--poster-glow', color);
  }
}

// ---------- running games: badge + live session timer ----------
const fmtSession = ms => {
  const m = Math.floor(ms / 60000);
  return m < 1 ? '<1m' : m < 60 ? `${m}m` : `${Math.floor(m / 60)}h ${String(m % 60).padStart(2, '0')}m`;
};
const runLabel = id => `● Running (${fmtSession(Date.now() - (S.running.get(id) ?? Date.now()))})`;
const runInd = (id, cls = '') => `<span class="run-ind ${cls}" data-session="${id}">${runLabel(id)}</span>`;
const RUN_BADGE = '<span class="run-badge">● Running</span>';
/** Refresh every visible session timer in place (no re-render, so nothing flickers or loses focus). */
function tickSessions() {
  $$('[data-session]').forEach(el => { if (S.running.has(el.dataset.session)) el.textContent = runLabel(el.dataset.session); });
}
let sessionTimer = null;
function scheduleSessionTick() {
  clearTimeout(sessionTimer);
  sessionTimer = setTimeout(() => {
    tickSessions();
    scheduleSessionTick();
  }, document.hidden ? 15000 : 1000);
}
document.addEventListener('visibilitychange', () => {
  updateEcoMode();
  if (!document.hidden) tickSessions();
  scheduleSessionTick();
});
scheduleSessionTick();

function coverInner(g) {
  const src = artUrl(g);
  return src ? `<img src="${src}" alt="" loading="lazy" decoding="async" draggable="false">` : `<span class="gen-t">${esc(g.title)}</span>`;
}
function poster(g) {
  const src = artUrl(g), run = S.running.has(g.id);
  const dblHint = S.settings.quick_launch_dblclick ? ' title="Double-click to quick launch"' : '';
  return `<article class="card ${run ? 'running' : ''}" data-id="${g.id}" tabindex="0"${dblHint}>
    <div class="cover" style="--h:${hueOf(g.title)};${src ? `--img:url('${src}')` : ''}">
      ${coverInner(g)}
      ${g.missing_files ? '<span class="missing-badge">Missing Files</span>' : ''}
      <button class="info" data-act="detail" title="Details" aria-label="Details">i</button>
      <button class="fav ${g.favorite ? 'on' : ''}" data-act="fav" title="Favorite">★</button>
      ${run ? RUN_BADGE : '<div class="over"><button class="play" data-act="play">▶ Play</button></div>'}
    </div>
    <div class="meta"><div class="t" title="${esc(g.title)}">${esc(g.title)}</div><div class="s">${fmtPoster(g)}</div></div>
  </article>`;
}
/** Continue Playing shelf: the 3 most recently played games as horizontal cards. */
function cpCard(g) {
  const src = artUrl(g), run = S.running.has(g.id);
  return `<article class="cp-card ${run ? 'running' : ''}" data-id="${g.id}" tabindex="0" title="Open details">
    <div class="cover cp-cover" style="--h:${hueOf(g.title)};${src ? `--img:url('${src}')` : ''}">${coverInner(g)}${run ? RUN_BADGE : ''}</div>
    <div class="cp-info">
      <div class="cp-title" title="${esc(g.title)}">${esc(g.title)}</div>
      <div class="cp-when">${fmtDay(g.last_played)}</div>
      <div class="cp-meta">${fmtPlayedLabel(g.playtime_seconds)}</div>
    </div>
    ${run ? runInd(g.id) : '<button class="cp-play" data-act="play">▶ Play</button>'}
  </article>`;
}
function continueShelf() {
  if (S.settings.show_continue_playing === false) return '';
  const list = sorted(S.games.filter(g => g.last_played > 0), 'recent').slice(0, 3);
  if (!list.length) return '';
  return `<section class="cp-shelf" aria-label="Continue playing"><h2 class="h">Continue playing</h2><div class="cp-row">${list.map(cpCard).join('')}</div></section>`;
}
function hero(g) {
  const src = artUrl(g);
  return `<section class="hero" data-id="${g.id}" style="${src ? `--img:url('${src}')` : ''}">
    <div class="hero-bg"></div>${src ? `<img class="hero-art" src="${src}" alt="" loading="lazy" decoding="async">` : ''}
    <div class="hero-body"><div class="muted">Continue playing</div><h1>${esc(g.title)}</h1>
      <p class="muted">${fmtPlay(g.playtime_seconds)} · last played ${fmtAgo(g.last_played)}</p>
      <div class="row">${S.running.has(g.id) ? runInd(g.id, 'lg') : '<button class="btn primary lg" data-act="play">▶ Play</button>'}<button class="btn lg" data-act="detail">Details</button></div>
    </div></section>`;
}
function sorted(list, by) {
  const t = (a, b) => a.title.localeCompare(b.title, undefined, { numeric: true, sensitivity: 'base' });
  const f = {
    title: t,
    recent: (a, b) => b.last_played - a.last_played || t(a, b),
    playtime: (a, b) => b.playtime_seconds - a.playtime_seconds || t(a, b),
    added: (a, b) => b.added_at - a.added_at || t(a, b),
  }[by] || t;
  return list.sort(f);
}
function visibleGames() {
  let g = S.games.slice();
  const tokens = normalizeSearchText(S.q).split(' ').filter(Boolean);
  if (S.view === 'favorites') g = g.filter(x => x.favorite);
  if (S.view === 'recent') g = g.filter(x => x.last_played > 0);
  if (S.collection) g = g.filter(x => x.collections.some(c => c.toLowerCase() === S.collection.toLowerCase()));
  if (tokens.length) g = g.filter(game => {
    const searchable = normalizeSearchText([
      game.title,
      game.developer,
      ...(game.genres || []),
    ].filter(Boolean).join(' '));
    return tokens.every(token => searchable.includes(token));
  });
  return sorted(g, S.view === 'recent' ? 'recent' : S.sort);
}
function normalizeSearchText(text) {
  return String(text ?? '').toLocaleLowerCase()
    .replace(/[\p{P}\p{S}]/gu, '')
    .replace(/\s+/g, ' ')
    .trim();
}
let diskReqId = 0;
const diskSig = games => games.map(g => `${g.id}\0${g.install_dir}\0${g.exe_path}`).join('\n');
function summaryDiskText() {
  if (S.disk.status === 'loading' || S.disk.status === 'idle') return 'Calculating...';
  if (S.disk.status === 'error') return 'Unavailable';
  return S.disk.counted ? fmtBytes(S.disk.bytes) : 'Unknown';
}
function updateSummaryBar() {
  const gEl = $('#sum-games'), pEl = $('#sum-play'), dEl = $('#sum-disk');
  if (!gEl) return;
  gEl.textContent = String(S.games.length);
  pEl.textContent = fmtPlayShort(S.games.reduce((acc, g) => acc + (g.playtime_seconds || 0), 0));
  dEl.textContent = summaryDiskText();
}
function syncDiskUsage() {
  if (!S.games.length) {
    S.disk = { sig: '', status: 'ready', bytes: 0, counted: 0, games: [] };
    return;
  }
  const sig = diskSig(S.games);
  if (S.disk.sig === sig && S.disk.status !== 'idle') return;
  const reqId = ++diskReqId;
  S.disk = { ...S.disk, sig, status: 'loading' };
  invoke('get_library_disk_usage')
    .then(res => {
      if (reqId !== diskReqId) return;
      S.disk = { sig, status: 'ready', bytes: res?.total_bytes ?? 0, counted: res?.counted_games ?? 0, games: res?.games ?? [] };
      if (S.view === 'stats') render(); else updateSummaryBar();
    })
    .catch(() => {
      if (reqId !== diskReqId) return;
      S.disk = { sig, status: 'error', bytes: 0, counted: 0, games: [] };
      if (S.view === 'stats') render(); else updateSummaryBar();
    });
}
function summaryBar() {
  const totalPlay = S.games.reduce((acc, g) => acc + (g.playtime_seconds || 0), 0);
  return `<section class="lib-summary" aria-label="Library summary">
    <div class="sum-item"><span>Total games</span><b id="sum-games">${S.games.length}</b></div>
    <div class="sum-item"><span>Total playtime</span><b id="sum-play">${fmtPlayShort(totalPlay)}</b></div>
    <div class="sum-item"><span>Disk space used</span><b id="sum-disk">${summaryDiskText()}</b></div>
  </section>`;
}
const formatHours = seconds => `${((Number(seconds) || 0) / 3600).toFixed(1)} h`;
const formatGb = bytes => `${((Number(bytes) || 0) / 1_000_000_000).toFixed(2)} GB`;
function formatSessionDuration(seconds) {
  const duration = Math.max(0, Number(seconds) || 0);
  if (duration < 60) return `${Math.max(1, Math.floor(duration))} sec`;
  if (duration < 3600) return `${Math.floor(duration / 60)} min`;
  return `${(duration / 3600).toFixed(1)} hr`;
}
function renderStats() {
  syncDiskUsage();
  const view = $('#view');
  const totalPlay = S.games.reduce((sum, game) => sum + (game.playtime_seconds || 0), 0);
  const played = S.games.filter(game => (game.playtime_seconds || 0) > 0)
    .slice().sort((a, b) => b.playtime_seconds - a.playtime_seconds);
  const mostPlayed = played[0];
  const diskTotal = S.disk.status === 'ready'
    ? (S.disk.counted || !S.games.length ? formatGb(S.disk.bytes) : 'Unknown')
    : S.disk.status === 'error' ? 'Unavailable' : 'Calculating…';
  const chart = played.slice(0, 10);
  const chartRows = chart.length ? chart.map(game => {
    const share = totalPlay ? Math.min(100, game.playtime_seconds / totalPlay * 100) : 0;
    const src = artUrl(game);
    return `<div class="play-chart-row">
      <div class="play-thumb">${src ? `<img src="${esc(src)}" alt="" loading="lazy" decoding="async">` : `<span>${esc(game.title.slice(0, 1))}</span>`}</div>
      <div class="play-chart-info">
        <div class="play-chart-heading"><b title="${esc(game.title)}">${esc(game.title)}</b><span>${formatHours(game.playtime_seconds)} · ${share.toFixed(1)}%</span></div>
        <div class="stats-track" role="progressbar" aria-label="${esc(game.title)} playtime share" aria-valuenow="${share.toFixed(1)}" aria-valuemin="0" aria-valuemax="100"><i style="width:${share}%"></i></div>
      </div>
    </div>`;
  }).join('') : '<p class="stats-empty">Play some games to see your most-played titles here.</p>';

  const genreMap = new Map();
  let taggedGames = 0, taggedPlaytime = 0;
  for (const game of S.games) {
    const seen = new Set();
    const genres = (game.genres || []).map(name => String(name).trim()).filter(name => {
      const key = name.toLowerCase();
      if (!name || seen.has(key)) return false;
      seen.add(key); return true;
    });
    if (!genres.length) continue;
    taggedGames++;
    taggedPlaytime += game.playtime_seconds || 0;
    for (const name of genres) {
      const key = name.toLowerCase(), genre = genreMap.get(key) || { name, games: 0, playtime: 0 };
      genre.games++; genre.playtime += game.playtime_seconds || 0;
      genreMap.set(key, genre);
    }
  }
  const genres = [...genreMap.values()].sort((a, b) => b.games - a.games || b.playtime - a.playtime);
  const genreRows = genres.length ? genres.map(genre => {
    const gameShare = taggedGames ? genre.games / taggedGames * 100 : 0;
    const timeShare = taggedPlaytime ? genre.playtime / taggedPlaytime * 100 : 0;
    return `<div class="genre-row">
      <div class="genre-heading"><b>${esc(genre.name)}</b><span>${genre.games} ${genre.games === 1 ? 'game' : 'games'} · ${formatHours(genre.playtime)}</span></div>
      <div class="genre-metrics">
        <div><span>Game share ${gameShare.toFixed(0)}%</span><div class="stats-track"><i style="width:${gameShare}%"></i></div></div>
        <div><span>Playtime share ${timeShare.toFixed(0)}%</span><div class="stats-track"><i style="width:${timeShare}%"></i></div></div>
      </div>
    </div>`;
  }).join('') : '<p class="stats-empty">Refresh Steam info on a game to add genre data.</p>';

  const sessions = S.playSessions.slice(0, 12);
  const sessionRows = sessions.length ? sessions.map(session => {
    const started = new Date(Number(session.started_at) * 1000);
    const startedLabel = Number.isFinite(started.getTime()) ? started.toLocaleString() : 'Unknown date';
    return `<li class="session-row"><span class="session-mark" aria-hidden="true"></span>
      <div><b>${esc(session.game_title)}</b><span>${esc(startedLabel)}</span></div>
      <strong>${formatSessionDuration(session.duration_seconds)}</strong></li>`;
  }).join('') : '<li class="stats-empty">Completed play sessions will appear here.</li>';

  const storage = (S.disk.games || []).map(entry => ({
    ...entry,
    title: byId(entry.id)?.title || entry.title,
  })).sort((a, b) => (b.install_size_bytes ?? -1) - (a.install_size_bytes ?? -1));
  const maxSize = Math.max(1, ...storage.map(entry => entry.install_size_bytes || 0));
  const storageRows = storage.map(entry => {
    const size = entry.install_size_bytes, installed = size !== null && size !== undefined && !!entry.install_dir;
    const width = installed ? Math.min(100, size / maxSize * 100) : 0;
    return `<tr>
      <td><b>${esc(entry.title)}</b><code class="storage-path" title="${esc(entry.install_dir || 'Not installed')}">${esc(entry.install_dir || 'Not installed')}</code></td>
      <td class="storage-size">${installed ? formatGb(size) : 'Unavailable'}</td>
      <td><div class="stats-track storage-track"><i style="width:${width}%"></i></div></td>
      <td class="storage-actions">
        <button class="btn" data-act="storage-open" data-id="${esc(entry.id)}" ${installed ? '' : 'disabled'}>Open Folder</button>
        <button class="btn danger" data-act="storage-uninstall" data-id="${esc(entry.id)}" ${installed ? '' : 'disabled'}>Uninstall / Delete Files</button>
      </td>
    </tr>`;
  }).join('');
  const storageContent = S.disk.status === 'loading' || S.disk.status === 'idle'
    ? '<p class="stats-empty">Calculating install folder sizes…</p>'
    : S.disk.status === 'error'
      ? '<div class="stats-error"><span>Disk usage could not be calculated.</span><button class="btn" data-act="stats-retry">Retry</button></div>'
      : storageRows
        ? `<div class="storage-table-wrap"><table class="storage-table"><thead><tr><th>Game / Install folder</th><th>Size</th><th>Relative usage</th><th>Actions</th></tr></thead><tbody>${storageRows}</tbody></table></div>`
        : '<p class="stats-empty">Add games to manage their install folders.</p>';

  view.innerHTML = `<div class="stats-page">
    <header class="stats-header"><div><h1>Stats &amp; Storage</h1><p>Play history, library insights, and install folder management.</p></div></header>
    <section class="stats-kpis" aria-label="Library statistics">
      <article class="stats-kpi"><span>Total Games</span><b>${S.games.length}</b><small>In your library</small></article>
      <article class="stats-kpi"><span>Total Playtime</span><b>${formatHours(totalPlay)}</b><small>Across all games</small></article>
      <article class="stats-kpi"><span>Total Disk Footprint</span><b>${diskTotal}</b><small>${S.disk.counted} install folders measured</small></article>
      <article class="stats-kpi"><span>Most Played Game</span><b title="${esc(mostPlayed?.title || 'No playtime yet')}">${mostPlayed ? esc(mostPlayed.title) : '—'}</b><small>${mostPlayed ? formatHours(mostPlayed.playtime_seconds) : 'No playtime yet'}</small></article>
    </section>
    <div class="stats-columns">
      <section class="stats-panel"><div class="stats-panel-heading"><h2>Most Played Games</h2><span>Top ${chart.length}</span></div>
        <div class="play-chart">${chartRows}</div></section>
      <section class="stats-panel"><div class="stats-panel-heading"><h2>Favorite Genres Breakdown</h2><span>${genres.length} genres</span></div>
        <div class="genre-list">${genreRows}</div></section>
    </div>
    <section class="stats-panel"><div class="stats-panel-heading"><h2>Recent Play Sessions</h2><span>Latest ${sessions.length} of 50 saved</span></div>
      <ol class="session-list">${sessionRows}</ol></section>
    <section class="stats-panel"><div class="stats-panel-heading"><h2>Storage Manager</h2><div class="stats-panel-tools"><span>${S.disk.status === 'ready' ? `${S.disk.counted} folders` : ''}</span><button class="btn" data-act="stats-retry">Refresh sizes</button></div></div>
      ${storageContent}</section>
  </div>`;
}
function renderLibrary() {
  const v = $('#view');
  if (!S.games.length) {
    syncDiskUsage();
    v.innerHTML = `<div class="empty"><div class="moon">☾</div><h2>Your library is empty</h2>
      <p>Scan a folder of installed games, add one by hand, or download straight from a URL.</p>
      <div class="row c"><button class="btn primary lg" data-add="scan">Scan a folder</button>
      <button class="btn lg" data-add="game">Add a game</button><button class="btn lg" data-add="dl">Download</button></div></div>`;
    return;
  }
  syncDiskUsage();
  const list = visibleGames();
  const last = sorted(S.games.filter(g => g.last_played > 0), 'recent')[0];
  const title = S.collection || { library: 'Library', favorites: 'Favorites', recent: 'Recently played' }[S.view];
  const home = S.view === 'library' && !S.q && !S.collection;
  const shelf = home ? continueShelf() : '';
  // the shelf replaces the big "Continue playing" hero; with the shelf switched off the hero comes back
  v.innerHTML = shelf + summaryBar() +
    (home && !shelf && last ? hero(last) : '') +
    `<h2 class="h">${esc(title)}<span class="muted">${list.length}</span></h2>` +
    (list.length ? `<div class="grid">${list.map(poster).join('')}</div>` : `<div class="empty small">No games match.</div>`);
}
function renderNav() {
  $$('#nav .nav').forEach(b => b.classList.toggle('on', b.dataset.view === S.view && !S.collection));
  $('#n-lib').textContent = S.games.length || '';
  const cm = new Map();
  S.games.forEach(g => g.collections.forEach(c => cm.set(c.toLowerCase(), cm.get(c.toLowerCase()) || c)));
  const cols = [...cm.values()].sort((a, b) => a.localeCompare(b));
  $('#collections').innerHTML = cols.map(c =>
    `<button class="nav ${S.collection && S.collection.toLowerCase() === c.toLowerCase() ? 'on' : ''}" data-col="${esc(c)}"><span class="ic">▸</span>${esc(c)}</button>`
  ).join('') || '<div class="muted small" style="padding:0 12px">Group games from the Edit dialog.</div>';
}
function renderNow() {
  renderNav();
  if (S.view === 'downloads') renderDownloadsView();
  else if (S.view === 'stats') renderStats();
  else renderLibrary();
  hoveredAmbientGameId = $('#view').querySelector('.card:hover, .cp-card:hover')?.dataset.id || null;
  scheduleAmbientBackdrop(hoveredAmbientGameId);
  paintDrawerTop();
}
// landscape artwork (Steam header fallback) gets letterboxed over a blurred copy of itself
document.addEventListener('load', e => {
  const i = e.target, host = i.tagName === 'IMG' ? i.closest('.card, .cp-card') : null;
  if (host && i.naturalWidth > i.naturalHeight) host.classList.add('wide');
}, true);

// ---------- right-click card context menu ----------
function closeCtxMenu() {
  const menu = $('#ctx-menu');
  if (!menu || menu.hidden) return;
  menu.hidden = true;
  menu.innerHTML = '';
  S.ctxId = null;
}

function openCtxMenu(id, x, y) {
  const g = byId(id); if (!g) return;
  $('#add-menu').hidden = true;
  S.ctxId = id;
  const run = S.running.has(id);
  const menu = $('#ctx-menu');
  menu.innerHTML = `
    <button class="ctx-item" data-ctx="play" role="menuitem" ${run ? 'disabled' : ''}><span class="ic">▶</span>${run ? '● Running' : 'Play'}</button>
    <button class="ctx-item" data-ctx="detail" role="menuitem"><span class="ic">i</span>Details &amp; Edit</button>
    <button class="ctx-item" data-ctx="folder" role="menuitem"><span class="ic">▤</span>Open Install Folder</button>
    <button class="ctx-item" data-ctx="shortcut" role="menuitem"><span class="ic">⧉</span>Create Desktop Shortcut</button>
    <button class="ctx-item" data-ctx="fav" role="menuitem"><span class="ic">${g.favorite ? '★' : '☆'}</span>${g.favorite ? 'Remove from Favorites' : 'Add to Favorites'}</button>
    <div class="ctx-sep"></div>
    <button class="ctx-item danger" data-ctx="del" role="menuitem"><span class="ic">✕</span>Remove from Library</button>`;
  menu.hidden = false;
  const r = menu.getBoundingClientRect();
  const left = Math.max(8, Math.min(x, window.innerWidth - r.width - 8));
  const top = Math.max(8, Math.min(y, window.innerHeight - r.height - 8));
  menu.style.left = `${left}px`;
  menu.style.top = `${top}px`;
}

// ---------- downloads (keyed DOM patching: no flicker, buttons stay clickable) ----------
const LABEL = { queued: 'Queued', probing: 'Connecting', downloading: 'Downloading', waiting_network: 'Waiting for Network...', extracting: 'Extracting', paused: 'Paused', paused_disk_full: 'Paused (Disk Full)', completed: 'Completed', failed: 'Failed', cancelled: 'Cancelled' };
const BTNS = { downloading: ['pause', 'cancel'], waiting_network: ['pause', 'cancel'], probing: ['pause', 'cancel'], queued: ['start_now', 'pause', 'cancel'], extracting: ['cancel'], paused: ['resume', 'cancel'], paused_disk_full: ['resume', 'cancel'], failed: ['resume', 'remove'], completed: ['open', 'remove'], cancelled: ['remove'] };
const BTN_TEXT = { start_now: 'Start Now', pause: 'Pause', resume: 'Resume', cancel: 'Cancel', remove: 'Remove', open: 'Show in folder' };

function renderDownloadsView() {
  if (!$('#dl-list')) {
    const completionAction = ['nothing', 'notify', 'sleep', 'shutdown'].includes(S.settings.download_completion_action)
      ? S.settings.download_completion_action : 'nothing';
    $('#view').innerHTML = `<div class="dl-head"><div class="dl-heading">
      <h2 class="h">Downloads <span class="muted" id="dl-total"></span></h2>
      <label class="queue-action-select">When all downloads finish:
        <select id="download-completion-action">
          <option value="nothing" ${completionAction === 'nothing' ? 'selected' : ''}>Do nothing</option>
          <option value="notify" ${completionAction === 'notify' ? 'selected' : ''}>Play chime &amp; notify</option>
          <option value="sleep" ${completionAction === 'sleep' ? 'selected' : ''}>Put PC to Sleep</option>
          <option value="shutdown" ${completionAction === 'shutdown' ? 'selected' : ''}>Shut down PC (60s countdown)</option>
        </select>
      </label></div>
      <div class="row"><label class="lim">Speed limit <input id="lim" type="number" min="0" step="0.5" value="${S.settings.speed_limit_mbps || 0}"> MB/s (0 = unlimited)</label>
      <button class="btn" data-act="pause_all">Pause all</button><button class="btn" data-act="resume_all">Resume all</button>
      <button class="btn" data-act="clear_finished">Clear finished</button></div></div><div id="dl-list"></div>`;
  } else {
    const lim = $('#lim');
    if (lim && document.activeElement !== lim) lim.value = S.settings.speed_limit_mbps || 0;
    const action = $('#download-completion-action');
    if (action && document.activeElement !== action) action.value = S.settings.download_completion_action || 'nothing';
  }
  updateDownloads();
}
function subline(j) {
  const p = [LABEL[j.status]];
  if (j.status === 'extracting') { if (j.progress != null) p.push(Math.round(j.progress * 100) + '%'); }
  else if (j.status === 'queued' && !j.downloaded_bytes && !j.total_bytes) {
    p.push('Waiting in queue');
  } else {
    if (j.progress != null && j.status !== 'completed') p.push(Math.round(j.progress * 100) + '%');
    p.push(fmtBytes(j.downloaded_bytes) + (j.total_bytes ? ' of ' + fmtBytes(j.total_bytes) : ''));
    if (j.status === 'downloading') {
      p.push(fmtBytes(j.speed_bps) + '/s');
      if (j.eta_seconds != null) p.push('about ' + fmtEta(j.eta_seconds) + ' left');
      if (j.supports_resume === false) p.push('single connection');
    }
  }
  return p.join(' · ');
}
function makeJobEl(j) {
  const el = document.createElement('div');
  el.className = 'dl'; el.dataset.id = j.id;
  el.innerHTML = `<div><div class="dl-name" data-r="name"></div><div class="dl-sub" data-r="sub"></div>
    <div class="bar"><i data-r="bar"></i></div><div class="chunks" data-r="chunks"></div><div class="dl-note" data-r="note"></div></div>
    <div class="dl-act" data-r="act"></div>`;
  return el;
}
function updateDownloads() {
  const list = $('#dl-list'); if (!list) return;
  const ids = new Set(S.jobs.map(j => j.id));
  $$('.dl', list).forEach(el => { if (!ids.has(el.dataset.id)) el.remove(); });
  $('.empty', list)?.remove();
  if (!S.jobs.length) { list.innerHTML = '<div class="empty small">No downloads yet. Use + Add, then Download from a URL.</div>'; return; }
  for (const j of S.jobs) {
    let el = list.querySelector(`.dl[data-id="${j.id}"]`);
    if (!el) { el = makeJobEl(j); list.prepend(el); }
    const r = k => el.querySelector(`[data-r=${k}]`);
    r('name').textContent = j.title || j.filename;
    r('name').title = j.title ? j.filename : '';
    r('sub').textContent = subline(j);
    const indet = j.progress == null && (j.status === 'downloading' || j.status === 'waiting_network' || j.status === 'extracting');
    r('bar').style.width = (j.progress == null ? 0 : j.progress * 100) + '%';
    r('bar').parentElement.classList.toggle('indet', indet);
    const done = j.status === 'completed' && !!j.summary;
    r('note').textContent = done ? j.summary : (j.error || j.notice || '');
    r('note').classList.toggle('err', !!j.error);
    r('note').classList.toggle('disk-full', j.status === 'paused_disk_full');
    r('note').classList.toggle('ok', done);
    const ch = r('chunks');
    const show = j.chunks.length && ['downloading', 'waiting_network', 'paused', 'paused_disk_full', 'probing'].includes(j.status);
    ch.hidden = !show;
    if (ch.children.length !== j.chunks.length) ch.innerHTML = j.chunks.map(() => '<i></i>').join('');
    j.chunks.forEach((c, i) => ch.children[i].style.setProperty('--p', Math.min(1, Math.max(0, (c.pos - c.start) / (c.end - c.start + 1)))));
    if (el.dataset.st !== j.status) {
      el.dataset.st = j.status;
      r('act').innerHTML = BTNS[j.status].map(a =>
        `<button class="btn${a === 'start_now' ? ' primary' : ''}" data-act="dl-${a}">${a === 'resume' && j.status === 'failed' ? 'Retry' : BTN_TEXT[a]}</button>`).join('');
    }
  }
}
function onJobs() {
  trackDownloadCompletion(S.jobs);
  const n = S.jobs.filter(j => ACTIVE.includes(j.status)).length;
  $('#n-dl').hidden = !n; $('#n-dl').textContent = n;
  if (S.view === 'downloads') {
    updateDownloads();
    const speed = S.jobs.reduce((a, j) => a + (j.status === 'downloading' ? j.speed_bps : 0), 0);
    const t = $('#dl-total'); if (t) t.textContent = speed ? fmtBytes(speed) + '/s' : '';
  }
}

function trackDownloadCompletion(jobs) {
  const pending = jobs.filter(job => QUEUE_PENDING.includes(job.status)).length;
  if (pending > 0 && shutdownCountdownTimer !== null) {
    cancelShutdownCountdown('Shutdown countdown canceled because more downloads were queued.');
  }
  if (!queueCycleActive && pending > 0) {
    queueCycleActive = true;
    queueCycleClean = false;
    queueCompletedAtStart = new Set(jobs.filter(job => job.status === 'completed').map(job => job.id));
  }
  if (!queueCycleActive) return;
  if (jobs.some(job => job.status === 'completed' && !job.error && !queueCompletedAtStart.has(job.id))) {
    queueCycleClean = true;
  }
  if (pending === 0) {
    const finishedCleanly = queueCycleClean;
    queueCycleActive = false;
    queueCycleClean = false;
    queueCompletedAtStart = new Set();
    if (finishedCleanly) void runDownloadCompletionAction();
  }
}

async function playCompletionChime() {
  const AudioContextClass = window.AudioContext || window.webkitAudioContext;
  if (!AudioContextClass) throw new Error('Web Audio is unavailable.');
  const context = new AudioContextClass();
  await context.resume();
  const now = context.currentTime;
  [[880, 0], [1174, .16]].forEach(([frequency, offset]) => {
    const oscillator = context.createOscillator(), gain = context.createGain();
    oscillator.type = 'sine';
    oscillator.frequency.setValueAtTime(frequency, now + offset);
    gain.gain.setValueAtTime(.0001, now + offset);
    gain.gain.exponentialRampToValueAtTime(.12, now + offset + .025);
    gain.gain.exponentialRampToValueAtTime(.0001, now + offset + .38);
    oscillator.connect(gain); gain.connect(context.destination);
    oscillator.start(now + offset); oscillator.stop(now + offset + .4);
  });
  await new Promise(resolve => setTimeout(resolve, 650));
  await context.close();
}

async function runDownloadCompletionAction() {
  const action = S.settings.download_completion_action || 'nothing';
  if (action === 'nothing') return;
  const saved = await saveSettings({ download_completion_action: 'nothing' });
  const selector = $('#download-completion-action');
  if (saved === undefined) {
    S.settings.download_completion_action = action;
    if (selector) selector.value = action;
    toast('Could not reset the one-shot finish action; no action was run.', 'err');
    return;
  }
  if (selector) selector.value = 'nothing';
  if (action === 'notify') {
    try { await playCompletionChime(); }
    catch (error) { toast(`The completion chime could not play: ${error.message || error}`, 'err'); }
    if (await call('notify_download_queue_finished') !== undefined) toast('All downloads completed successfully.', 'ok');
  } else if (action === 'sleep') {
    toast('All downloads completed. Putting the PC to sleep.', 'ok');
    await call('system_power_action', { action: 'sleep' });
  } else if (action === 'shutdown') {
    startShutdownCountdown();
  }
}

function startShutdownCountdown() {
  const root = $('#queue-action-root');
  shutdownDeadline = Date.now() + 60000;
  root.innerHTML = `<div class="queue-action-banner" role="status">
    <span><b>Shutting down in <strong data-shutdown-seconds>60</strong> seconds.</b> Save your work or cancel.</span>
    <button class="btn" type="button" data-cancel-shutdown>Cancel shutdown</button>
  </div>`;
  const tick = async () => {
    const remaining = Math.max(0, Math.ceil((shutdownDeadline - Date.now()) / 1000));
    const seconds = $('[data-shutdown-seconds]', root);
    if (seconds) seconds.textContent = String(remaining);
    if (!remaining) {
      shutdownCountdownTimer = null;
      root.replaceChildren();
      if (await call('system_power_action', { action: 'shutdown' }) !== undefined) toast('Shutting down the PC.', 'ok');
      return;
    }
    shutdownCountdownTimer = setTimeout(tick, 1000);
  };
  void tick();
}

function cancelShutdownCountdown(message = 'Shutdown canceled.') {
  if (shutdownCountdownTimer !== null) clearTimeout(shutdownCountdownTimer);
  shutdownCountdownTimer = null;
  $('#queue-action-root').replaceChildren();
  if (message) toast(message);
}
async function saveSettings(patch) {
  S.settings = { ...S.settings, ...patch };
  const {
    speed_limit_mbps = 0,
    max_concurrent = 1,
    download_dir = '',
    extractor = 'auto',
    delete_archive = false,
    auto_import = true,
    minimize_to_tray = false,
    notify_on_complete = true,
    card_size = 170,
    quick_launch_dblclick = false,
    show_continue_playing = true,
    theme = 'midnight-amber',
    accent_color = '',
    ambient_poster_glow = true,
    ui_style = 'modern',
    download_completion_action = 'nothing',
    global_hotkey = true,
    steamgriddb_api_key = '',
  } = S.settings;
  const r = await call('save_settings', {
    v: {
      speed_limit_mbps,
      max_concurrent,
      download_dir,
      extractor,
      delete_archive,
      auto_import,
      minimize_to_tray,
      notify_on_complete,
      card_size,
      quick_launch_dblclick,
      show_continue_playing,
      theme,
      accent_color,
      ambient_poster_glow,
      ui_style,
      download_completion_action,
      global_hotkey,
      steamgriddb_api_key,
    },
  });
  if (patch.extractor !== undefined || patch.global_hotkey !== undefined) await reloadSettings(); // also refreshes hotkey_error // refreshes which tool is "selected"
  return r;
}
async function reloadSettings() {
  const s = await call('get_settings');
  if (s) { S.settings = s; renderExtStatus(); }
}

// ---------- archive extractors (WinRAR / 7-Zip) ----------
const EXT_LABEL = { winrar: 'WinRAR', sevenzip: '7-Zip' };
function renderExtStatus() {
  const x = S.settings.extractors, el = $('#ext-status');
  if (!x || !el) return;
  el.innerHTML = ['winrar', 'sevenzip'].map(k =>
    `<span class="${x[k] ? 'on' : ''}" title="${esc(x[k] || 'Not found')}">${EXT_LABEL[k]}</span>`).join('');
}
/** Mirror of engine::pick_extractor, so the Settings dialog can preview the choice before saving. */
function pickExtractor(pref, x) {
  const w = !!x.winrar, z = !!x.sevenzip;
  const kind = pref === 'sevenzip' ? (z ? 'sevenzip' : w ? 'winrar' : null) : (w ? 'winrar' : z ? 'sevenzip' : null);
  const fellBack = (pref === 'winrar' && !w && z) || (pref === 'sevenzip' && !z && w);
  return { kind, fellBack };
}
function extractorSummary(pref, x) {
  const { kind, fellBack } = pickExtractor(pref, x);
  if (!kind) return 'Neither WinRAR nor 7-Zip was found. .zip files still extract; .rar and .7z stay as archives.';
  if (fellBack) return `${EXT_LABEL[pref]} is not installed, so ${EXT_LABEL[kind]} will be used instead.`;
  return `.rar and .7z archives will be extracted with ${EXT_LABEL[kind]}.`;
}

// ---------- game details drawer ----------
const BIN_DIRS = new Set(['bin', 'x64', 'x86', 'win64', 'win32', 'binaries']);
const dirOf = p => {
  let d = String(p || '').replace(/[\\/][^\\/]*$/, '');
  while (d && !/^[a-zA-Z]:$/.test(d)) {
    const seg = d.split(/[\\/]/).pop() || '';
    if (!BIN_DIRS.has(seg.toLowerCase())) break;
    const up = d.replace(/[\\/][^\\/]*$/, '');
    if (!up || up === d || /^[a-zA-Z]:$/.test(up)) break;
    d = up;
  }
  return d;
};
const heroUrl = g => g.hero_path ? `${convertFileSrc(g.hero_path)}?v=${S.rev['h' + g.id] || 0}` : '';
const IMG_FILTER = [{ name: 'Image', extensions: ['png', 'jpg', 'jpeg', 'webp'] }];

function openDetail(id) {
  const g = byId(id); if (!g) return;
  closeCtxMenu();
  $$('.drawer-bg').forEach(x => { releaseImageSources(x); x.remove(); });
  S.drawer = { id, size: undefined, moveBusy: false, moveProgress: null };
  const bg = document.createElement('div');
  bg.className = 'drawer-bg';
  bg.innerHTML = `<aside class="drawer" data-id="${id}" role="dialog" aria-label="Game details">
    <div class="d-top"></div>
    <section class="edit">
      <div class="d-notes">
        <div class="d-notes-heading"><h3>Personal Notes</h3><span data-notes-status aria-live="polite">Saved</span></div>
        <textarea name="notes" rows="5" placeholder="Controller mappings, graphics tweaks, mod load order, commands…">${esc(g.notes || '')}</textarea>
      </div>
      <h3>Edit details</h3>
      <label>Display title<input name="title" value="${esc(g.title)}"></label>
      <label>Launch executable<div class="pick"><input name="exe_path" value="${esc(g.exe_path)}" placeholder="C:\\Games\\MyGame\\Game.exe" spellcheck="false"><button class="btn" data-dpick="exe">Browse</button><button class="btn" data-dpick="auto">Find</button></div></label>
      <label>Install folder<div class="pick"><input name="install_dir" value="${esc(g.install_dir)}" spellcheck="false"><button class="btn" data-dpick="dir">Browse</button></div></label>
      <label>Launch arguments<input name="launch_args" value="${esc(g.launch_args || '')}" placeholder='-windowed -dx11 "-profile=My Profile"' spellcheck="false"></label>
      <p class="muted small field-note">Passed to the game's .exe when it starts. Put "double quotes" around anything with spaces.</p>
      <label>Installed build / version<div class="pick"><input name="installed_build" value="${esc(g.installed_build || '')}" placeholder="e.g. 26494769 or 2.12" spellcheck="false"><button class="btn" data-dpick="build" title="Detect from the folder name or the exe's version info">Detect</button></div></label>
      <label>Installed build date<input name="installed_build_date" value="${esc(g.installed_build_date || '')}" placeholder="e.g. 2 December 2026" spellcheck="false"></label>
      <label>Collections (comma separated)<input name="collections" value="${esc(g.collections.join(', '))}"></label>
      <div class="row end"><button class="btn primary" data-dsave>Save changes</button></div>

      <h3>Hero banner</h3>
      <button class="btn" data-act="custom-hero">Set Custom Hero</button>
      <p class="muted small">Choose a local JPG or PNG banner. It is copied into Artemis' artwork cache.</p>

      <h3>Cover art</h3>
      <div class="tabs"><button class="on" data-tab="steam">Steam search</button><button data-tab="url">Image URL</button><button data-tab="file">Local file</button></div>
      <div class="pane" data-pane="steam">
        <div class="pick"><input name="q" value="${esc(g.title)}" placeholder="Search Steam"><button class="btn" data-dsteam>Search</button><button class="btn ghost" data-dauto title="Re-fetch cover using Steam 600x900, optional SteamGridDB, then Steam header">Re-fetch Cover</button></div>
        <div class="hits" id="d-hits"></div>
      </div>
      <div class="pane" data-pane="url" hidden>
        <div class="pick"><input name="url" placeholder="https://example.com/poster.jpg" spellcheck="false"><button class="btn" data-durl>Download</button></div>
        <p class="muted small">The image is downloaded and saved in Artemis' local cover cache.</p>
      </div>
      <div class="pane" data-pane="file" hidden>
        <button class="btn" data-dfile>Choose an image...</button>
        <p class="muted small">PNG, JPG or WebP. It is copied into the cover cache, so the original can be moved or deleted.</p>
      </div>
    </section></aside>`;
  bg.addEventListener('mousedown', e => { if (e.target === bg) closeDetail(); });
  bg.addEventListener('click', onDrawerClick);
  bg.addEventListener('keydown', e => {
    if (e.key !== 'Enter') return;
    if (e.target.name === 'q') $('[data-dsteam]', bg).click();
    if (e.target.name === 'url') $('[data-durl]', bg).click();
  });
  const notesField = $('textarea[name=notes]', bg), notesStatus = $('[data-notes-status]', bg);
  let notesTimer = null, notesRevision = 0, notesQueue = Promise.resolve();
  let lastSavedNotes = g.notes || '', queuedNotesValue = lastSavedNotes;
  const saveNotes = () => {
    clearTimeout(notesTimer);
    const revision = ++notesRevision;
    const value = notesField.value.trim() ? notesField.value : null;
    const normalized = value || '';
    if (normalized === lastSavedNotes && normalized === queuedNotesValue) {
      notesStatus.textContent = 'Saved';
      return;
    }
    queuedNotesValue = normalized;
    notesStatus.textContent = 'Saving…';
    notesQueue = notesQueue.then(async () => {
      const result = await call('save_game_notes', { id, notes: value });
      if (revision !== notesRevision || !bg.isConnected || S.drawer?.id !== id) return;
      if (result === undefined) {
        queuedNotesValue = lastSavedNotes;
        notesStatus.textContent = 'Save failed';
        return;
      }
      lastSavedNotes = normalized;
      const game = byId(id);
      if (game) game.notes = value;
      notesStatus.textContent = 'Saved';
    });
  };
  notesField.addEventListener('input', () => {
    clearTimeout(notesTimer);
    notesRevision++;
    notesStatus.textContent = 'Unsaved';
    notesTimer = setTimeout(saveNotes, 650);
  });
  notesField.addEventListener('blur', saveNotes);
  $('#drawer-root').append(bg);
  paintDrawerTop();
  requestAnimationFrame(() => bg.classList.add('open'));
  loadSize(id); loadHero(id);
}
function closeDetail() {
  S.drawer = null;
  const bg = $('.drawer-bg'); if (!bg) return;
  bg.classList.remove('open');
  setTimeout(() => { releaseImageSources(bg); bg.remove(); }, 240);
}
/* The extras are best-effort: the drawer works fine without them, so failures stay silent. */
function loadSize(id) {
  if (S.drawer?.id === id) S.drawer.size = undefined;
  invoke('get_install_size', { id }).catch(() => null).then(v => {
    if (S.drawer?.id !== id) return;
    S.drawer.size = v ?? null;
    const label = S.drawer.size === null ? 'Unknown' : fmtBytes(S.drawer.size);
    const size = $('[data-install-size]', $('.drawer'));
    if (size) size.textContent = label;
  });
}
function loadHero(id) {
  if (S.drawer?.id !== id) return;
  const game = byId(id); if (!game) return;
  const attemptKey = `${id}:${game.steam_appid || 0}`;
  if (attemptedHeroFetches.has(attemptKey)) return;
  attemptedHeroFetches.add(attemptKey);
  invoke('fetch_game_hero_assets', { id }).then(assets => {
    const current = byId(id); if (!current || !assets) return;
    current.hero_path = assets.hero_path || '';
    current.logo_path = assets.logo_path || '';
    current.steam_appid = assets.steam_appid || current.steam_appid;
    attemptedHeroFetches.add(`${id}:${current.steam_appid || 0}`);
    S.rev['h' + id] = (S.rev['h' + id] || 0) + 1;
    S.rev['l' + id] = (S.rev['l' + id] || 0) + 1;
    updateDrawerHeroAssets(current);
  }).catch(() => {});
}
// ---------- version status pill + popover card ----------
const buildKind = v => /^\d+$/.test(v) ? 'build' : 'ver';
const fmtBuild = v => !v ? 'Unknown' : buildKind(v) === 'build' ? v : `v${v}`;
function cmpBuild(a, b) {
  const x = a.split('.').map(n => parseInt(n, 10) || 0), y = b.split('.').map(n => parseInt(n, 10) || 0);
  for (let i = 0; i < Math.max(x.length, y.length); i++) { const d = (x[i] || 0) - (y[i] || 0); if (d) return d < 0 ? -1 : 1; }
  return 0;
}
/** key: ok | old | unknown | unchecked */
function verState(g) {
  const i = (g.installed_build || '').trim(), l = (g.latest_build || '').trim();
  if (!l) return { key: 'unchecked', label: 'Check Version', banner: 'Not checked yet - press ↻ to ask Steam' };
  if (!i) return { key: 'unknown', label: 'Version Unknown', banner: 'Set your installed build in Edit details to compare' };
  if (i === l) return { key: 'ok', label: 'Updated', banner: '✓ Running the latest public build' };
  if (buildKind(i) !== buildKind(l)) return { key: 'unknown', label: "Can't Compare", banner: 'Build id and version number formats differ - compare by hand' };
  return cmpBuild(i, l) >= 0
    ? { key: 'ok', label: 'Updated', banner: '✓ Running the latest public build' }
    : { key: 'old', label: 'Update Available', banner: '⬆ Newer build available on Steam' };
}
function verBar(g) {
  const st = verState(g), open = !!S.drawer?.verOpen, busy = !!S.drawer?.verBusy;
  const card = !open ? '' : `<div class="ver-card" role="dialog" aria-label="Version status">
      <div class="ver-row"><span class="ver-k">Installed Build</span><span class="ver-v"><b>${esc(fmtBuild(g.installed_build))}</b><span>${esc(g.installed_build_date || '-')}</span></span></div>
      <div class="ver-row"><span class="ver-k">Steam Latest</span><span class="ver-v"><b>${esc(g.latest_build ? fmtBuild(g.latest_build) : 'Unknown')}</b><span>${esc(g.latest_build_date || '-')}</span></span></div>
      <div class="ver-banner ${st.key}">${esc(st.banner)}</div>
      <div class="ver-caption">Last checked: ${esc(g.last_version_check || 'never')}</div>
      <button class="btn ver-steamdb" data-act="ver-steamdb">View on SteamDB</button>
    </div>`;
  return `<div class="d-verbar">
    <button class="ver-pill ${st.key}" data-act="ver-toggle" aria-expanded="${open}">● ${st.label} <span class="chev">${open ? '⌃' : '⌄'}</span></button>
    <button class="ver-refresh" data-act="ver-check" title="Check Steam for the latest build" aria-label="Check version" ${busy ? 'disabled' : ''}>${busy ? '…' : '↻'}</button>
    ${card}
  </div>`;
}

/** Steam store info block: genre pills, developer / publisher / release date, description. */
function drawerMeta(g) {
  const busy = !!S.drawer?.metaBusy;
  const genres = (g.genres || []).map(x => `<span>${esc(x)}</span>`).join('');
  const credits = [['Developer', g.developer], ['Publisher', g.publisher], ['Released', g.release_date]]
    .filter(([, v]) => v).map(([k, v]) => `<span>${k}: <b>${esc(v)}</b></span>`).join('');
  return `<section class="d-meta">
    ${verBar(g)}
    ${genres ? `<div class="genres">${genres}</div>` : ''}
    ${credits ? `<div class="d-credits">${credits}</div>` : ''}
    ${g.description ? `<p class="d-desc">${esc(g.description)}</p>` : ''}
    ${genres || credits || g.description ? '' : '<p class="muted small">No store information yet. Pull it from Steam with Refresh info.</p>'}
    <button class="btn" data-act="meta" ${busy ? 'disabled' : ''}>${busy ? 'Refreshing…' : '↻ Refresh info'}</button>
  </section>`;
}
function updateGameRecord(updated) {
  if (!updated?.id) return;
  let game = byId(updated.id);
  const previousAppId = game?.steam_appid || 0;
  if (game) Object.assign(game, updated);
  else { S.games.push(updated); game = updated; }
  if (S.drawer?.id === game.id) {
    const top = $('.drawer .d-top'), meta = $('.d-meta', top);
    if (meta) meta.outerHTML = drawerMeta(game);
  }
  if (S.drawer?.id === game.id && previousAppId !== (game.steam_appid || 0)) loadHero(game.id);
}
function updateDrawerHeroAssets(game) {
  if (S.drawer?.id !== game.id) return;
  const top = $('.drawer .d-top'), hero = $('.d-hero', top);
  if (!hero) return;
  const banner = $('.d-hero-banner', hero), logo = $('.d-logo', hero);
  const heroSrc = heroUrl(game), logoSrc = logoUrl(game);
  hero.classList.toggle('has-hero', !!heroSrc);
  hero.classList.toggle('from-poster', !heroSrc);
  if (banner) {
    banner.onerror = () => {
      banner.hidden = true;
      hero.classList.remove('has-hero');
      hero.classList.add('from-poster');
    };
    if (heroSrc) { banner.src = heroSrc; banner.hidden = false; }
    else { banner.removeAttribute('src'); banner.hidden = true; }
  }
  if (logo) {
    logo.onerror = () => { logo.hidden = true; };
    if (logoSrc) { logo.src = logoSrc; logo.hidden = false; }
    else { logo.removeAttribute('src'); logo.hidden = true; }
  }
}
function updateCoverInPlace(game) {
  const src = artUrl(game);
  if (!src) return;
  const updateCover = cover => {
    let img = $('img', cover);
    if (!img) {
      img = document.createElement('img');
      img.alt = '';
      img.loading = 'lazy';
      img.decoding = 'async';
      img.draggable = false;
      $('span.gen-t', cover)?.remove();
      cover.prepend(img);
    }
    img.src = src;
    cover.style.setProperty('--img', `url("${src}")`);
  };
  $$('article.card, article.cp-card').filter(card => card.dataset.id === game.id)
    .forEach(card => { const cover = $('.cover', card); if (cover) updateCover(cover); });
  const drawerCover = $('.d-thumb .cover', $('.drawer'));
  if (S.drawer?.id === game.id && drawerCover) {
    updateCover(drawerCover);
    const hero = $('.d-hero', $('.drawer .d-top'));
    if (hero && !hero.classList.contains('has-hero')) hero.style.setProperty('--img', `url("${src}")`);
  }
  if (hoveredAmbientGameId === game.id) scheduleAmbientBackdrop(game.id);
}
/** Hero, actions and stats. The edit form below is never re-rendered, so typing is never lost. */
function paintDrawerTop() {
  if (!S.drawer) return;
  const top = $('.drawer .d-top'); if (!top) return;
  const g = byId(S.drawer.id); if (!g) return closeDetail();
  const run = S.running.has(g.id), hero = heroUrl(g), back = hero || artUrl(g);
  const sz = S.drawer.size, size = sz === undefined ? 'Calculating...' : sz == null ? 'Unknown' : fmtBytes(sz);
  const move = S.drawer.moveProgress;
  const moveProgress = S.drawer.moveBusy && move
    ? `<div class="install-move-progress" role="status"><b>Moving install folder · ${move.percent || 0}%</b>
        <progress max="100" value="${move.percent || 0}"></progress>
        <span>${fmtBytes(move.copied_bytes || 0)} of ${fmtBytes(move.total_bytes || 0)}</span></div>`
    : '';
  const last = g.last_played ? `${new Date(g.last_played * 1000).toLocaleDateString(undefined, { year: 'numeric', month: 'short', day: 'numeric' })}` : 'Never';
  top.innerHTML = `
    <div class="d-hero ${hero ? 'has-hero' : 'from-poster'}" style="--h:${hueOf(g.title)};${back ? `--img:url('${back}')` : ''}">
      <div class="d-hero-bg"></div>
      <img class="d-hero-banner" ${hero ? `src="${hero}"` : ''} loading="lazy" decoding="async" alt="" ${hero ? '' : 'hidden'}>
      <button class="d-x" data-act="close" aria-label="Close">✕</button>
      <div class="d-hero-body">
        <div class="d-thumb"><div class="cover" style="--h:${hueOf(g.title)}">${coverInner(g)}</div></div>
        <div class="d-head"><img class="d-logo" ${g.logo_path ? `src="${logoUrl(g)}"` : ''} loading="lazy" decoding="async" alt="" ${g.logo_path ? '' : 'hidden'}><h2>${esc(g.title)}</h2><div class="chips">${g.collections.map(c => `<span>${esc(c)}</span>`).join('')}</div></div>
      </div>
    </div>
    <div class="d-actions">
      ${g.missing_files
        ? '<button class="btn primary lg" data-act="locate-folder">Locate Folder</button>'
        : run ? runInd(g.id, 'lg') : '<button class="btn primary lg" data-act="play">▶ Play</button>'}
      <button class="btn" data-act="folder">Open install folder</button>
      ${g.install_dir ? `<button class="btn" data-act="move-install" ${g.missing_files || run || S.drawer.moveBusy ? 'disabled' : ''}>${S.drawer.moveBusy ? 'Moving…' : 'Move Install Folder'}</button>` : ''}
      <button class="btn" data-act="fav">${g.favorite ? '★ Favorited' : '☆ Favorite'}</button>
      <button class="btn" data-act="shortcut">Create desktop shortcut</button>
      <button class="btn danger" data-act="del">Remove from library</button>
      ${moveProgress}
    </div>
    ${drawerMeta(g)}
    <div class="stats">
      <div class="stat"><span>Total playtime</span><b>${g.playtime_seconds >= 60 ? fmtPlay(g.playtime_seconds).replace(' played', '') : 'None yet'}</b></div>
      <div class="stat"><span>Last played</span><b title="${esc(fmtAgo(g.last_played))}">${last}</b></div>
      <div class="stat"><span>Install size</span><b data-install-size>${size}</b></div>
      <div class="stat full"><span>Install path</span><b class="mono">${esc(g.install_dir || dirOf(g.exe_path) || 'Not set')}</b></div>
    </div>`;
}
async function afterCover(id, msg) {
  S.rev[id] = (S.rev[id] || 0) + 1;
  await loadGames();
  toast(msg, 'ok');
  loadHero(id); // a different Steam page means a different backdrop
}
async function onDrawerClick(e) {
  const b = e.target.closest('button'); if (!b || !S.drawer) return;
  const id = S.drawer.id, d = $('.drawer'), f = n => $(`[name=${n}]`, d);
  if (b.dataset.act === 'locate-folder') {
    const folder = await dialog.open({ directory: true, title: 'Locate game folder' });
    if (!folder) return;
    const game = await call('locate_game_folder', { gameId: id, folder });
    if (game !== undefined) {
      await loadGames();
      loadSize(id);
      toast('Game folder located', 'ok');
    }
  } else if (b.dataset.act === 'move-install') {
    if (S.drawer.moveBusy) return;
    const game = byId(id);
    if (!game?.install_dir) return toast('No install folder is set for this game', 'err');
    const parent = await dialog.open({ directory: true, title: 'Move install folder to' });
    if (!parent) return;
    S.drawer.moveBusy = true;
    S.drawer.moveProgress = { phase: 'copying', percent: 0, copied_bytes: 0, total_bytes: 0 };
    paintDrawerTop();
    const result = await call('move_game_install_dir', { gameId: id, newParentDir: parent });
    if (S.drawer?.id === id) {
      S.drawer.moveBusy = false;
      if (result !== undefined) {
        S.drawer.moveProgress = null;
        await loadGames();
        loadSize(id);
        toast('Install folder moved', 'ok');
      } else {
        S.drawer.moveProgress = null;
        paintDrawerTop();
      }
    }
  } else if (b.dataset.tab) {
    $$('.tabs button', d).forEach(x => x.classList.toggle('on', x === b));
    $$('.pane', d).forEach(p => { p.hidden = p.dataset.pane !== b.dataset.tab; });
  } else if (b.dataset.dpick === 'exe') {
    const p = await dialog.open({ filters: [{ name: 'Executable', extensions: ['exe'] }], defaultPath: f('install_dir').value.trim() || undefined });
    if (p) f('exe_path').value = p;
  } else if (b.dataset.dpick === 'dir') {
    const p = await dialog.open({ directory: true, title: 'Game install folder' }); if (!p) return;
    f('install_dir').value = p;
    if (!f('exe_path').value.trim()) { const x = await call('detect_exe', { folder: p }); if (x) f('exe_path').value = x; }
  } else if (b.dataset.dpick === 'build') {
    const exePath = f('exe_path').value.trim(), installDir = f('install_dir').value.trim();
    if (!exePath && !installDir) return toast('Set the executable or install folder first', 'err');
    b.disabled = true;
    const r = await call('detect_build_info', { exePath, installDir });
    b.disabled = false;
    if (r?.build) f('installed_build').value = r.build;
    if (r?.date) f('installed_build_date').value = r.date;
    if (r) toast(r.build ? `Detected build ${r.build}` : 'No build or version found in the folder name or exe - type it in', r.build ? 'ok' : '');
  } else if (b.dataset.dpick === 'auto') {
    const folder = f('install_dir').value.trim() || dirOf(f('exe_path').value);
    const x = folder ? await call('detect_exe', { folder }) : null;
    if (x) f('exe_path').value = x; else toast('No .exe found in that folder');
  } else if (b.dataset.act === 'custom-hero') {
    const src = await dialog.open({ filters: [{ name: 'Hero banner', extensions: ['jpg', 'jpeg', 'png'] }], title: 'Choose a custom hero banner' });
    if (!src) return;
    const updated = await call('set_custom_hero', { id, src });
    if (updated) {
      updateGameRecord(updated);
      attemptedHeroFetches.add(`${id}:${updated.steam_appid || 0}`);
      S.rev['h' + id] = (S.rev['h' + id] || 0) + 1;
      updateDrawerHeroAssets(updated);
      toast('Custom hero banner set', 'ok');
    }
  } else if (b.dataset.dsave !== undefined) {
    const title = f('title').value.trim();
    if (!title) return toast('The title cannot be empty', 'err');
    const collections = f('collections').value.split(',').map(x => x.trim()).filter(Boolean);
    const r = await call('edit_game', { id, title, exePath: f('exe_path').value.trim(), installDir: f('install_dir').value.trim(), collections, launchArgs: f('launch_args').value.trim(), installedBuild: f('installed_build').value.trim(), installedBuildDate: f('installed_build_date').value.trim() });
    if (r === undefined) return;
    await loadGames(); loadSize(id); toast('Changes saved', 'ok');
  } else if (b.dataset.dsteam !== undefined) {
    const q = f('q').value.trim(); if (!q) return;
    const box = $('#d-hits', d); box.innerHTML = '<div class="muted small">Searching Steam...</div>';
    const res = await call('search_steam', { query: q });
    box.innerHTML = !res ? '' : res.length
      ? res.map(h => `<button class="hit" data-appid="${h.id}" data-name="${esc(h.name)}"><span>${esc(h.name)}</span><em>Steam app ${h.id}</em></button>`).join('')
      : '<div class="muted small">No matches. Try a shorter search.</div>';
  } else if (b.dataset.appid) {
    toast('Downloading artwork...');
    if (await call('apply_steam_cover', { id, appid: +b.dataset.appid, name: b.dataset.name }) !== undefined) afterCover(id, `Cover set from "${b.dataset.name}"`);
  } else if (b.dataset.dauto !== undefined) {
    toast('Re-fetching cover...');
    const r = await call('refetch_cover', { id }); if (!r) return;
    if (r.path) {
      const label = r.matched ? `"${r.matched}"` : 'game title';
      const msg = r.source === 'steamgriddb'
        ? `Cover fetched from SteamGridDB for ${label}`
        : `Matched ${label}`;
      afterCover(id, msg);
    } else toast(r.error || 'No cover match found', 'err');
  } else if (b.dataset.durl !== undefined) {
    const url = f('url').value.trim(); if (!url) return toast('Paste an image URL first', 'err');
    toast('Downloading image...');
    if (await call('set_cover_url', { id, url }) !== undefined) { f('url').value = ''; afterCover(id, 'Cover updated from URL'); }
  } else if (b.dataset.dfile !== undefined) {
    const src = await dialog.open({ filters: IMG_FILTER, title: 'Choose cover art' });
    if (src && await call('set_custom_cover', { id, src }) !== undefined) afterCover(id, 'Cover updated');
  }
}

// ---------- dialogs ----------
function openEditor(g) {
  const m = modal(`<h2>${g ? 'Edit game' : 'Add a game'}</h2>
    <label>Title<input name="title" value="${esc(g?.title)}"></label>
    <label>Install folder<div class="pick"><input name="install_dir" value="${esc(g?.install_dir)}"><button class="btn" data-pick="dir">Browse</button></div></label>
    <label>Executable<div class="pick"><input name="exe_path" value="${esc(g?.exe_path)}"><button class="btn" data-pick="exe">Browse</button><button class="btn" data-pick="auto">Find</button></div></label>
    <label>Collections (comma separated)<input name="collections" value="${esc((g?.collections || []).join(', '))}"></label>
    <div class="row end"><button class="btn" data-close>Cancel</button><button class="btn primary" data-save>Save</button></div>`);
  const f = n => $(`[name=${n}]`, m);
  const detect = async () => { const x = f('install_dir').value && await call('detect_exe', { folder: f('install_dir').value }); if (x) f('exe_path').value = x; else toast('No .exe found in that folder'); };
  m.addEventListener('click', async e => {
    const b = e.target.closest('button'); if (!b) return;
    if (b.dataset.close !== undefined) closeModal(m);
    if (b.dataset.pick === 'dir') {
      const p = await dialog.open({ directory: true, title: 'Game install folder' }); if (!p) return;
      f('install_dir').value = p;
      if (!f('title').value) f('title').value = await invoke('clean_name', { raw: base(p) });
      if (!f('exe_path').value) { const x = await call('detect_exe', { folder: p }); if (x) f('exe_path').value = x; }
    }
    if (b.dataset.pick === 'exe') { const p = await dialog.open({ filters: [{ name: 'Executable', extensions: ['exe'] }] }); if (p) f('exe_path').value = p; }
    if (b.dataset.pick === 'auto') detect();
    if (b.dataset.save !== undefined) {
      const title = f('title').value.trim();
      if (!title) return toast('Give the game a title', 'err');
      const cols = f('collections').value.split(',').map(s => s.trim()).filter(Boolean);
      const a = { title, installDir: f('install_dir').value.trim(), exePath: f('exe_path').value.trim() };
      let id = g?.id;
      if (!g) { const ng = await call('add_game', a); if (!ng) return; id = ng.id; }
      if (g || cols.length) if (await call('edit_game', { id, ...a, collections: cols }) === undefined) return;
      closeModal(m); closeDetail(); await loadGames();
      if (!g) invoke('fetch_missing_covers');
    }
  });
}

async function openScan() {
  const p = await dialog.open({ directory: true, title: 'Pick the folder that contains your game folders' });
  if (!p) return;
  toast('Scanning...');
  const res = await call('scan_folder', { parent: p });
  if (!res) return;
  if (!res.length) return toast('No new game folders found there');
  const m = modal(`<h2>Found ${res.length} new folders</h2><p class="muted small">Untick anything that is not a game.</p>
    <div class="scan-list">${res.map((r, i) => `<label class="scan-row"><input type="checkbox" data-i="${i}" checked>
      <span>${esc(r.title)}</span><span class="muted mono">${r.exe ? esc(base(r.exe)) : 'no .exe found'}</span></label>`).join('')}</div>
    <div class="row end"><button class="btn" data-close>Cancel</button><button class="btn primary" data-go>Import selected</button></div>`, 'wide');
  m.addEventListener('click', async e => {
    const b = e.target.closest('button'); if (!b) return;
    if (b.dataset.close !== undefined) closeModal(m);
    if (b.dataset.go !== undefined) {
      const items = $$('input[data-i]:checked', m).map(i => res[+i.dataset.i]).map(r => ({ title: r.title, folder: r.folder, exe: r.exe }));
      if (!items.length) return;
      closeModal(m);
      const n = await call('import_games', { items });
      if (n !== undefined) { toast(`Imported ${n} games. Fetching covers...`, 'ok'); await loadGames(); invoke('fetch_missing_covers'); }
    }
  });
}

function openDownload() {
  const m = modal(`<h2>Download from a URL</h2>
    <label>URL<input name="url" placeholder="https://example.com/Game.zip" spellcheck="false"></label>
    <label>Game title (optional)<input name="title" placeholder="Auto-detected from the download"></label>
    <p class="muted small field-note" id="dl-detect">Leave it blank and Artemis names the game from the real file name the server sends.</p>
    <label>Save to<div class="pick"><input name="dir" value="${esc(S.settings.download_dir)}"><button class="btn" data-pick>Browse</button></div></label>
    <p class="muted small field-note mono" id="dl-preview">A subfolder named after the game is created inside this folder.</p>
    <div id="dl-space" class="dl-space" aria-live="polite"></div>
    <div class="grid2"><label>Connections<input name="conn" type="number" min="1" max="32" value="8"></label>
      <div><label class="chk" title="${S.settings.auto_import ? 'Always on: Settings > Auto-import extracted games' : ''}"><input type="checkbox" name="install" ${S.settings.auto_import ? 'checked disabled' : ''}>Add to library when finished</label>
      <label class="chk"><input type="checkbox" name="extract" checked>Extract .zip / .rar / .7z</label>
      ${S.settings.extractors && !S.settings.extractors.selected ? '<div class="muted small">No WinRAR or 7-Zip found: only .zip will be extracted.</div>' : ''}</div></div>
    <details><summary>Request headers</summary><label>One per line, like Referer: https://host/<textarea name="headers" rows="3" spellcheck="false"></textarea></label></details>
    <div class="row end"><button class="btn" data-close>Cancel</button><button class="btn primary" data-go>Start download</button></div>`);
  const f = n => $(`[name=${n}]`, m);

  // ---- auto-detect game title + folder as soon as a valid URL is in the box ----
  const DETECT_HINT = $('#dl-detect', m).textContent;
  const validUrl = v => { try { const u = new URL(v); return /^https?:$/.test(u.protocol) && !!u.hostname; } catch { return false; } };
  const formatGB = bytes => `${(bytes / (1024 ** 3)).toFixed(1)} GB`;
  const folderOf = t => { // mirrors engine::safe_folder_name (the backend value wins when we have it)
    let n = t.replace(/[<>:"/\\|?*\u0000-\u001f]/g, ' ').split(/\s+/).filter(Boolean).join(' ').replace(/^[ .]+|[ .]+$/g, '').slice(0, 80).replace(/^[ .]+|[ .]+$/g, '');
    if (!n) return 'Download';
    if (/^(CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9])$/i.test(n.split('.')[0])) n += '_';
    return n;
  };
  let userTitle = false, detectedFolder = '', lastProbed = '', probeSeq = 0, probeTimer = null;
  let probeInfo = null, driveInfo = null, spaceSeq = 0, spaceTimer = null;
  const setDetect = (text, cls = '') => { const el = $('#dl-detect', m); el.textContent = text; el.style.color = cls === 'err' ? 'var(--err)' : ''; };
  const updateSpace = () => {
    const el = $('#dl-space', m);
    if (!el) return;
    const size = probeInfo && probeInfo.content_length_bytes;
    const free = driveInfo && driveInfo.free_bytes;
    const root = driveInfo && driveInfo.drive_root;
    const bestRoot = driveInfo && driveInfo.best_drive_root;
    const bestFree = driveInfo && driveInfo.best_drive_free_bytes;
    const short = size != null && free != null && free < size * 2;
    const parts = [size != null ? `Download: ${formatGB(size)}` : 'Download size unavailable'];
    parts.push(free != null ? `Free${root ? ` on ${root}` : ''}: ${formatGB(free)}` : 'Free space unavailable');
    const canSwitch = bestRoot && bestFree != null && bestRoot.toLowerCase() !== (root || '').toLowerCase();
    el.className = `dl-space${short ? ' warning' : ''}`;
    el.innerHTML = `<span>${esc(parts.join(' • '))}</span>${canSwitch
      ? `<button type="button" class="btn" data-switch-drive="${esc(bestRoot)}">Switch to ${esc(bestRoot.replace(/[\\/]+$/, ''))} (${formatGB(bestFree)} free)</button>`
      : ''}`;
  };
  const refreshDriveInfo = async () => {
    const seq = ++spaceSeq;
    const result = await call('get_drive_space_info', { targetPath: f('dir').value.trim() });
    if (seq !== spaceSeq || !m.isConnected || result === undefined) return;
    driveInfo = result;
    updateSpace();
  };
  const scheduleDriveInfo = () => {
    clearTimeout(spaceTimer);
    spaceSeq++;
    driveInfo = null;
    updateSpace();
    spaceTimer = setTimeout(refreshDriveInfo, 220);
  };
  const updatePreview = () => {
    const el = $('#dl-preview', m), base = f('dir').value.trim().replace(/[\\/]+$/, '');
    const title = f('title').value.trim();
    const folder = userTitle && title ? folderOf(title) : (detectedFolder || (title ? folderOf(title) : ''));
    if (!base || !folder) { el.textContent = 'A subfolder named after the game is created inside this folder.'; return; }
    const sep = base.includes('/') && !base.includes('\\') ? '/' : '\\';
    el.textContent = `Will save to: ${base}${sep}${folder}`;
  };
  async function detect() {
    const url = f('url').value.trim();
    if (!validUrl(url) || url === lastProbed) return;
    lastProbed = url;
    const seq = ++probeSeq;
    const targetPath = f('dir').value.trim(), driveSeq = spaceSeq;
    setDetect('Detecting game name…');
    try {
      const r = await invoke('probe_download_url', { url, targetPath });
      if (seq !== probeSeq || !m.isConnected) return; // a newer URL was pasted, or the dialog closed
      probeInfo = r;
      if (driveSeq === spaceSeq) driveInfo = r;
      detectedFolder = r.folder;
      if (!userTitle) f('title').value = r.title; // never overwrite a title the user typed
      setDetect(userTitle ? `Detected "${r.title}" (keeping your title)` : `Detected from ${r.filename}`);
    } catch (e) {
      if (seq !== probeSeq || !m.isConnected) return;
      lastProbed = ''; detectedFolder = '';
      setDetect('Could not detect a name yet - it will be detected when the download starts.', 'err');
    }
    updateSpace();
    updatePreview();
  }
  const scheduleDetect = (ms = 0) => { clearTimeout(probeTimer); probeTimer = setTimeout(detect, ms); };
  f('url').addEventListener('paste', () => scheduleDetect(0));          // value is not updated until after the event
  f('url').addEventListener('input', () => {
    const url = f('url').value.trim();
    if (url !== lastProbed) {
      probeSeq++; probeInfo = null; updateSpace();
      if (!validUrl(url)) { setDetect(DETECT_HINT); }
    }
    scheduleDetect(650);                                                 // "finished typing"
  });
  f('url').addEventListener('change', () => scheduleDetect(0));
  f('url').addEventListener('blur', () => scheduleDetect(0));
  f('title').addEventListener('input', () => { userTitle = f('title').value.trim() !== ''; updatePreview(); if (!userTitle && validUrl(f('url').value.trim())) { lastProbed = ''; scheduleDetect(0); } });
  f('dir').addEventListener('input', () => { updatePreview(); scheduleDriveInfo(); });
  updatePreview();
  updateSpace();
  void refreshDriveInfo();

  m.addEventListener('click', async e => {
    const b = e.target.closest('button'); if (!b) return;
    if (b.dataset.close !== undefined) closeModal(m);
    if (b.dataset.pick !== undefined) { const p = await dialog.open({ directory: true, title: 'Download folder' }); if (p) { f('dir').value = p; updatePreview(); scheduleDriveInfo(); } }
    if (b.dataset.switchDrive !== undefined) {
      f('dir').value = `${b.dataset.switchDrive}Artemis Games`;
      updatePreview();
      scheduleDriveInfo();
    }
    if (b.dataset.go !== undefined) {
      const headers = {};
      f('headers').value.split('\n').forEach(l => { const i = l.indexOf(':'); if (i > 0) headers[l.slice(0, i).trim()] = l.slice(i + 1).trim(); });
      const req = { url: f('url').value.trim(), title: f('title').value.trim(), install: f('install').checked, extract: f('extract').checked,
        connections: +f('conn').value || 8, directory: f('dir').value.trim(), headers };
      if (!req.url) return toast('Paste a download URL', 'err');
      if (await call('add_download', { req }) === undefined) return;
      closeModal(m); S.view = 'downloads'; S.collection = null; render();
    }
  });
}

function openSettings() {
  const s = S.settings;
  let appearanceTheme = themeById(s.theme).id, appearanceAccent = validAccent(s.accent_color) ? s.accent_color : '';
  let appearanceGlow = s.ambient_poster_glow !== false;
  let appearanceStyle = s.ui_style === 'classic' ? 'classic' : 'modern';
  const themeCards = THEMES.map(theme => `<button type="button" class="theme-card ${appearanceTheme === theme.id ? 'on' : ''}" data-theme-choice="${theme.id}" aria-pressed="${appearanceTheme === theme.id}">
    <span class="theme-preview" style="--preview-bg:${theme.bg};--preview-surface:${theme.surface};--preview-accent:${theme.accent}"><i></i><i></i><i></i></span><span class="theme-name">${theme.name}</span></button>`).join('');
  const accentChoices = `<button type="button" class="accent-choice theme-default ${appearanceAccent ? '' : 'on'}" data-accent-choice="" aria-pressed="${!appearanceAccent}"><span class="accent-dot"></span>Theme default</button>` +
    ACCENTS.map(accent => `<button type="button" class="accent-choice ${appearanceAccent.toLowerCase() === accent.color ? 'on' : ''}" data-accent-choice="${accent.color}" aria-pressed="${appearanceAccent.toLowerCase() === accent.color}"><span class="accent-dot" style="--swatch:${accent.color}"></span>${accent.name}</button>`).join('');
  const m = modal(`<h2>Settings</h2>
    <label>Default download folder<div class="pick"><input name="dir" value="${esc(s.download_dir)}"><button class="btn" data-pick>Browse</button></div></label>
    <div class="grid2"><label>Max concurrent downloads<input name="conc" type="number" min="1" max="10" value="${s.max_concurrent || 1}"></label>
      <label>Speed limit (MB/s, 0 = unlimited)<input name="lim" type="number" min="0" step="0.5" value="${s.speed_limit_mbps || 0}"></label></div>
    <label>Archive extractor
      <select name="extractor">
        <option value="auto">Auto (prefer WinRAR)</option><option value="winrar">WinRAR</option><option value="sevenzip">7-Zip</option>
      </select></label>
    <div class="xbox">
      <div class="xrow"><span class="pill" id="x-w">WinRAR</span><span class="mono muted" id="x-wp"></span></div>
      <div class="xrow"><span class="pill" id="x-z">7-Zip</span><span class="mono muted" id="x-zp"></span></div>
      <p class="muted small" id="x-sum"></p>
      <button class="btn" data-rescan style="margin-top:8px">Re-scan</button>
    </div>
    <h3 class="sub">After extraction</h3>
    <label class="chk"><input type="checkbox" name="auto_import" ${s.auto_import !== false ? 'checked' : ''}>Auto-import extracted games to Library</label>
    <label class="chk"><input type="checkbox" name="delete_archive" ${s.delete_archive ? 'checked' : ''}>Delete archive after successful extraction</label>
    <p class="muted small">Archives are deleted only when the extractor exits with code 0. Warnings or errors always keep the archive.</p>
    <h3 class="sub">Library</h3>
    <label class="chk"><input type="checkbox" name="show_continue_playing" ${s.show_continue_playing !== false ? 'checked' : ''}>Show "Continue Playing" shelf in Library</label>
    <label class="chk"><input type="checkbox" name="quick_launch_dblclick" ${s.quick_launch_dblclick ? 'checked' : ''}>Quick launch game on poster double-click</label>
    <p class="muted small">When enabled, double-clicking a poster card launches the game directly; single-clicking still opens details.</p>
    <h3 class="sub">Appearance</h3>
    <label>Visual Style</label>
    <div class="ui-style-segment" role="group" aria-label="Visual Style">
      <button type="button" class="${appearanceStyle === 'modern' ? 'on' : ''}" data-ui-style-choice="modern" aria-pressed="${appearanceStyle === 'modern'}">Modern Glass</button>
      <button type="button" class="${appearanceStyle === 'classic' ? 'on' : ''}" data-ui-style-choice="classic" aria-pressed="${appearanceStyle === 'classic'}">Classic Solid</button>
    </div>
    <div class="theme-grid" aria-label="Color theme">${themeCards}</div>
    <label>Accent color</label>
    <div class="accent-row">${accentChoices}</div>
    <label class="accent-picker">Custom accent color <input name="accent_picker" type="color" value="${appearanceAccent || themeById(appearanceTheme).accent}" aria-label="Custom accent color"></label>
    <label class="chk"><input type="checkbox" name="ambient_poster_glow" ${appearanceGlow ? 'checked' : ''}>Enable ambient poster glow on hover</label>
    <h3 class="sub">System tray &amp; notifications</h3>
    <label class="chk"><input type="checkbox" name="minimize_to_tray" ${s.minimize_to_tray ? 'checked' : ''}>Minimize to tray when closing window</label>
    <label class="chk"><input type="checkbox" name="global_hotkey" ${s.global_hotkey !== false ? 'checked' : ''}>Enable global summon hotkey (Ctrl+Alt+A)</label>
    <p class="muted small field-note">Press it anywhere to bring Artemis to the front; press it again while Artemis is focused to hide it.</p>
    ${s.global_hotkey !== false && s.hotkey_error ? `<p class="small field-note" style="color:var(--err)">${esc(s.hotkey_error)}</p>` : ''}
    <label class="chk"><input type="checkbox" name="notify_on_complete" ${s.notify_on_complete !== false ? 'checked' : ''}>Show Windows notification when download or extraction finishes</label>
    <h3 class="sub">Advanced / Cover Art</h3>
    <label>SteamGridDB API Key (Optional)
      <div class="pick">
        <input name="steamgriddb_api_key" type="password" value="${esc(s.steamgriddb_api_key || '')}" placeholder="Leave blank for Steam-only" autocomplete="off" spellcheck="false">
        <button class="btn" type="button" data-toggle-sgdb>Show</button>
      </div>
    </label>
    <p class="muted small field-note">Optional: fills missing vertical posters for unreleased or non-Steam games.</p>
    <h3 class="sub">App updates</h3>
    <button class="btn" type="button" data-check-update>Check for App Update</button>
    <p class="muted small field-note">Updates are downloaded and installed automatically. Artemis will restart after an update.</p>
    <div class="row end"><button class="btn" data-close>Cancel</button><button class="btn primary" data-go>Save</button></div>`, 'settings-modal');
  const f = n => $(`[name=${n}]`, m);
  const restoreAppearance = () => {
    applyAppearance(s.theme, s.accent_color, s.ambient_poster_glow);
    applyUIStyle(s.ui_style);
    updateAmbientBackdrop(hoveredAmbientGameId);
  };
  const updateUIStyleChoices = () => {
    $$('[data-ui-style-choice]', m).forEach(button => {
      const selected = button.dataset.uiStyleChoice === appearanceStyle;
      button.classList.toggle('on', selected);
      button.setAttribute('aria-pressed', String(selected));
    });
  };
  updateUIStyleChoices();
  m.addEventListener('keydown', e => { if (e.key === 'Escape') restoreAppearance(); });
  const updateAccentChoices = () => {
    m.style.setProperty('--theme-default-accent', themeById(appearanceTheme).accent);
    $$('.accent-choice', m).forEach(button => {
      const selected = button.dataset.accentChoice === appearanceAccent;
      button.classList.toggle('on', selected);
      button.setAttribute('aria-pressed', String(selected));
    });
    f('accent_picker').value = appearanceAccent || themeById(appearanceTheme).accent;
  };
  updateAccentChoices();
  m.parentElement.addEventListener('mousedown', e => { if (e.target === m.parentElement) restoreAppearance(); }, true);
  f('accent_picker').addEventListener('input', e => {
    appearanceAccent = e.target.value;
    updateAccentChoices();
    applyAppearance(appearanceTheme, appearanceAccent, appearanceGlow);
  });
  f('ambient_poster_glow').addEventListener('change', e => {
    appearanceGlow = e.target.checked;
    applyAppearance(appearanceTheme, appearanceAccent, appearanceGlow);
  });
  f('extractor').value = s.extractor || 'auto';
  const paint = () => {
    const x = S.settings.extractors || {};
    $('#x-w', m).classList.toggle('on', !!x.winrar); $('#x-wp', m).textContent = x.winrar || 'not found';
    $('#x-z', m).classList.toggle('on', !!x.sevenzip); $('#x-zp', m).textContent = x.sevenzip || 'not found';
    $('#x-sum', m).textContent = extractorSummary(f('extractor').value, x);
  };
  paint();
  f('extractor').addEventListener('change', paint);
  m.addEventListener('click', async e => {
    const b = e.target.closest('button'); if (!b) return;
    if (b.dataset.close !== undefined) { restoreAppearance(); closeModal(m); return; }
    if (b.dataset.checkUpdate !== undefined) {
      b.disabled = true;
      b.textContent = 'Checking and installing...';
      try {
        const result = await call('check_for_app_update');
        if (result !== undefined) toast(result, 'ok');
      } finally {
        b.disabled = false;
        b.textContent = 'Check for App Update';
      }
      return;
    }
    if (b.dataset.uiStyleChoice !== undefined) {
      appearanceStyle = b.dataset.uiStyleChoice === 'classic' ? 'classic' : 'modern';
      updateUIStyleChoices();
      applyUIStyle(appearanceStyle);
      updateAmbientBackdrop(hoveredAmbientGameId);
      return;
    }
    if (b.dataset.themeChoice !== undefined) {
      appearanceTheme = themeById(b.dataset.themeChoice).id;
      $$('.theme-card', m).forEach(card => {
        const selected = card.dataset.themeChoice === appearanceTheme;
        card.classList.toggle('on', selected);
        card.setAttribute('aria-pressed', String(selected));
      });
      updateAccentChoices();
      applyAppearance(appearanceTheme, appearanceAccent, appearanceGlow);
      return;
    }
    if (b.dataset.accentChoice !== undefined) {
      appearanceAccent = b.dataset.accentChoice;
      updateAccentChoices();
      applyAppearance(appearanceTheme, appearanceAccent, appearanceGlow);
      return;
    }
    if (b.dataset.pick !== undefined) { const p = await dialog.open({ directory: true }); if (p) f('dir').value = p; }
    if (b.dataset.toggleSgdb !== undefined) {
      const inp = f('steamgriddb_api_key');
      const show = inp.type === 'password';
      inp.type = show ? 'text' : 'password';
      b.textContent = show ? 'Hide' : 'Show';
    }
    if (b.dataset.rescan !== undefined) {
      const info = await call('refresh_extractors');
      if (info) { S.settings.extractors = info; renderExtStatus(); paint(); toast(info.winrar || info.sevenzip ? 'Extractor list updated' : 'Still no WinRAR or 7-Zip found'); }
    }
    if (b.dataset.go !== undefined) {
      const saved = await saveSettings({
        download_dir: f('dir').value.trim(),
        max_concurrent: +f('conc').value || 1,
        speed_limit_mbps: Math.max(0, +f('lim').value || 0),
        extractor: f('extractor').value,
        auto_import: f('auto_import').checked,
        delete_archive: f('delete_archive').checked,
        quick_launch_dblclick: f('quick_launch_dblclick').checked,
        show_continue_playing: f('show_continue_playing').checked,
        ui_style: appearanceStyle,
        theme: appearanceTheme,
        accent_color: appearanceAccent,
        ambient_poster_glow: f('ambient_poster_glow').checked,
        minimize_to_tray: f('minimize_to_tray').checked,
        global_hotkey: f('global_hotkey').checked,
        notify_on_complete: f('notify_on_complete').checked,
        steamgriddb_api_key: f('steamgriddb_api_key').value.trim(),
      });
      render();
      closeModal(m); if (saved !== undefined) toast('Settings saved', 'ok'); // a hotkey clash is toasted by call()
    }
  });
}

function openUninstallConfirmation(id) {
  const game = byId(id), entry = S.disk.games.find(item => item.id === id);
  if (!game || !entry?.install_dir || entry.install_size_bytes == null) {
    return toast('This game has no measurable install folder to delete.', 'err');
  }
  const m = modal(`<h2>Uninstall ${esc(game.title)}?</h2>
    <p class="uninstall-warning">This permanently deletes every file in this folder. The game will remain in your library, marked as uninstalled.</p>
    <div class="uninstall-path"><span>Exact folder path</span><code>${esc(entry.install_dir)}</code></div>
    <p class="uninstall-size">Approximately <b>${formatGb(entry.install_size_bytes)}</b> will be freed.</p>
    <label class="confirm-entry">Type <b>${esc(game.title)}</b> to confirm
      <input name="confirm_title" autocomplete="off" spellcheck="false">
    </label>
    <div class="row end"><button class="btn" data-close>Cancel</button><button class="btn danger" data-confirm-uninstall disabled>Uninstall / Delete Files</button></div>`, 'uninstall-confirm');
  const field = $('[name=confirm_title]', m), confirm = $('[data-confirm-uninstall]', m);
  field.addEventListener('input', () => {
    confirm.disabled = field.value.trim().toLocaleLowerCase() !== game.title.trim().toLocaleLowerCase();
  });
  m.addEventListener('click', async e => {
    const button = e.target.closest('button');
    if (button?.dataset.close !== undefined) { closeModal(m); return; }
    if (button?.dataset.confirmUninstall === undefined) return;
    button.disabled = true;
    button.textContent = 'Deleting…';
    const updated = await call('uninstall_game_files', { gameId: id });
    if (!updated) { button.disabled = false; button.textContent = 'Uninstall / Delete Files'; return; }
    closeModal(m);
    S.disk = { ...S.disk, sig: '', status: 'idle' };
    await loadGames();
    toast(`${game.title} uninstalled · ${formatGb(entry.install_size_bytes)} freed`, 'ok');
  });
}

// ---------- actions ----------
const dl = action => async id => {
  const r = await call('dl_action', { action, id });
  if (r === 0 && action === 'pause') toast('This server does not support resuming, so the download cannot be paused. Cancel it instead.', 'err');
  if (r === 0 && action === 'resume') toast('That download cannot be resumed right now.', 'err');
};
const ACT = {
  async play(id) {
    const g = byId(id); if (!g) return;
    if (S.running.has(id)) return toast(`${g.title} is already running`);
    if (await call('launch_game', { id }) !== undefined) toast(`Launching ${g.title}`, 'ok');
  },
  async fav(id) { await call('toggle_favorite', { id }); await loadGames(); },
  detail: id => openDetail(id),
  close: () => closeDetail(),
  folder(id) {
    const g = byId(id); if (!g) return;
    const dir = g.install_dir || dirOf(g.exe_path);
    if (!dir) return toast('No install folder is set for this game', 'err');
    call('open_path', { path: dir, reveal: false });
  },
  'storage-open'(id) {
    const entry = S.disk.games.find(item => item.id === id);
    if (entry?.install_dir) call('open_path', { path: entry.install_dir, reveal: false });
  },
  'storage-uninstall'(id) { openUninstallConfirmation(id); },
  'stats-retry'() { S.disk = { ...S.disk, sig: '', status: 'idle' }; render(); },
  async del(id) {
    const g = byId(id);
    if (!g || !await dialog.ask(`Remove "${g.title}" from your library? Game files on disk are not deleted.`, { title: 'Remove game', kind: 'warning' })) return;
    closeDetail(); await call('remove_game', { id }); loadGames();
  },
  'ver-toggle'() { if (S.drawer) { S.drawer.verOpen = !S.drawer.verOpen; paintDrawerTop(); } },
  async 'ver-check'(id) {
    if (!S.drawer || S.drawer.id !== id || S.drawer.verBusy) return;
    S.drawer.verBusy = true; paintDrawerTop();
    const r = await call('check_game_version_status', { gameId: id });
    if (S.drawer?.id === id) S.drawer.verBusy = false;
    if (r) {
      updateGameRecord(r);
      toast(r.latest_build ? `Latest build on Steam: ${fmtBuild(r.latest_build)}` : 'Checked - Steam announcements for this game do not name a build or version');
    } else paintDrawerTop();
  },
  async 'ver-steamdb'(id) {
    const g = byId(id); if (!g) return;
    if (!g.steam_appid) return toast('No Steam page matched yet - use Refresh info or Check Version first', 'err');
    call('open_url', { url: `https://steamdb.info/app/${g.steam_appid}/patchnotes/` });
  },
  async shortcut(id) {
    const g = byId(id); if (!g) return;
    const r = await call('create_desktop_shortcut', { gameId: id });
    if (r !== undefined) toast(`Desktop shortcut created for ${g.title}`, 'ok');
  },
  async meta(id) {
    if (!S.drawer || S.drawer.id !== id || S.drawer.metaBusy) return;
    S.drawer.metaBusy = true; paintDrawerTop();
    const r = await call('refresh_game_metadata', { gameId: id });
    if (S.drawer?.id === id) S.drawer.metaBusy = false;
    if (r) { updateGameRecord(r); toast('Store info updated', 'ok'); } else paintDrawerTop();
  },
  'dl-start_now': dl('start_now'), 'dl-pause': dl('pause'), 'dl-resume': dl('resume'), 'dl-cancel': dl('cancel'), 'dl-remove': dl('remove'),
  'dl-open'(id) { const j = S.jobs.find(x => x.id === id); if (j) call('open_path', { path: j.final_path || j.directory, reveal: !!j.final_path }); },
  pause_all: dl('pause_all'), resume_all: dl('resume_all'), clear_finished: dl('clear_finished'),
};

let libraryUpdateCheckBusy = false;
async function checkLibraryUpdates() {
  if (libraryUpdateCheckBusy) return;
  const games = S.games.filter(game => Number(game.steam_appid) > 0);
  if (!games.length) {
    toast('No Steam-matched games are available to check.', 'err');
    return;
  }
  libraryUpdateCheckBusy = true;
  toast(`Checking Steam builds for ${games.length} games...`);
  let next = 0, checked = 0, failed = 0;
  let firstError = '';
  const workers = Array.from({ length: Math.min(3, games.length) }, async () => {
    while (next < games.length) {
      const game = games[next++];
      try {
        const result = await invoke('check_game_version_status', { gameId: game.id });
        if (result) { updateGameRecord(result); checked++; }
        else failed++;
      } catch (error) {
        failed++;
        if (!firstError) firstError = typeof error === 'string' ? error : (error?.message || 'Unknown error');
      }
    }
  });
  try {
    await Promise.all(workers);
    const updates = S.games.filter(game => Number(game.steam_appid) > 0 && verState(game).key === 'old');
    const names = updates.slice(0, 3).map(game => game.title);
    const extra = updates.length > names.length ? `, +${updates.length - names.length} more` : '';
    let summary = updates.length
      ? `${updates.length} update${updates.length === 1 ? '' : 's'} available: ${names.join(', ')}${extra}.`
      : `No updates found across ${checked} checked game${checked === 1 ? '' : 's'}.`;
    if (failed) summary += ` ${failed} check${failed === 1 ? '' : 's'} failed${firstError ? `: ${firstError.slice(0, 100)}` : '.'}`;
    toast(summary, failed ? 'err' : updates.length ? 'ok' : '');
  } finally {
    libraryUpdateCheckBusy = false;
  }
}

let cardClickTimer = null;
function setBrandMenuOpen(open) {
  $('#brand-menu').hidden = !open;
  $('#brand-button').setAttribute('aria-expanded', String(open));
}
function clearCardClick() {
  if (cardClickTimer) {
    clearTimeout(cardClickTimer);
    cardClickTimer = null;
  }
}

document.addEventListener('contextmenu', e => {
  clearCardClick();
  const card = e.target.closest('.card[data-id], .cp-card[data-id]');
  if (!card) {
    closeCtxMenu();
    return;
  }
  e.preventDefault();
  openCtxMenu(card.dataset.id, e.clientX, e.clientY);
});

document.addEventListener('dblclick', async e => {
  if (!S.settings.quick_launch_dblclick) return;
  if (e.target.closest('[data-act]')) return;
  const card = e.target.closest('.card');
  if (!card) return;
  clearCardClick();
  await ACT.play(card.dataset.id);
});

document.addEventListener('click', async e => {
  const t = e.target;
  const brandButton = t.closest('#brand-button');
  if (brandButton) {
    setBrandMenuOpen($('#brand-menu').hidden);
    return;
  }
  const brandAction = t.closest('[data-brand-action]');
  if (brandAction) {
    const action = brandAction.dataset.brandAction;
    setBrandMenuOpen(false);
    if (action === 'settings') openSettings();
    else if (action === 'stats' || action === 'downloads') {
      S.collection = null;
      S.view = action;
      localStorage.view = action;
      render();
    } else if (action === 'updates') await checkLibraryUpdates();
    else if (action === 'exit') await call('exit_app');
    return;
  }
  if (!t.closest('#brand-menu')) setBrandMenuOpen(false);
  if (t.closest('[data-cancel-shutdown]')) { cancelShutdownCountdown(); return; }
  const ctxItem = t.closest('#ctx-menu [data-ctx]');
  if (ctxItem) {
    const action = ctxItem.dataset.ctx, id = S.ctxId;
    closeCtxMenu();
    if (id) await ACT[action]?.(id);
    return;
  }
  if (!t.closest('#ctx-menu')) closeCtxMenu();
  if (!t.closest('#add-wrap')) $('#add-menu').hidden = true;
  if (S.drawer?.verOpen && !t.closest('.d-verbar')) { S.drawer.verOpen = false; paintDrawerTop(); } // click-away closes the card
  const nav = t.closest('[data-view],[data-col]');
  if (nav) {
    clearCardClick();
    S.collection = nav.dataset.col ?? null; S.view = nav.dataset.view || 'library';
    localStorage.view = S.view; render(); return;
  }
  const add = t.closest('[data-add]');
  if (add) { clearCardClick(); $('#add-menu').hidden = true; ({ scan: openScan, game: () => openEditor(null), dl: openDownload })[add.dataset.add](); return; }
  const a = t.closest('[data-act]');
  if (a) { clearCardClick(); await ACT[a.dataset.act]?.(a.closest('[data-id]')?.dataset.id); return; }
  const cp = t.closest('.cp-card'); // Play (data-act) was handled above; anywhere else opens the details drawer
  if (cp) { clearCardClick(); openDetail(cp.dataset.id); return; }
  const card = t.closest('.card');
  if (card) {
    const id = card.dataset.id;
    clearCardClick();
    if (S.settings.quick_launch_dblclick) {
      if (e.detail >= 2) return;
      cardClickTimer = setTimeout(() => { cardClickTimer = null; openDetail(id); }, 220);
    } else {
      openDetail(id);
    }
  }
});

document.addEventListener('keydown', e => {
  const typing = /INPUT|TEXTAREA|SELECT/.test(document.activeElement?.tagName);
  if (e.key === 'Escape') {
    if (!$('#ctx-menu').hidden) { closeCtxMenu(); return; }
    if (!$('#add-menu').hidden) { $('#add-menu').hidden = true; return; }
    if (!$('#brand-menu').hidden) { setBrandMenuOpen(false); return; }
    if (S.drawer?.verOpen) { S.drawer.verOpen = false; paintDrawerTop(); return; }
    const m = $$('.modal-bg').at(-1);
    if (m) closeModal(m);
    else if (S.drawer) closeDetail();
  } else if (e.key === '/' && !typing) {
    e.preventDefault();
    closeCtxMenu();
    $('#add-menu').hidden = true;
    $('#search').focus();
  } else if (e.key === 'Enter' && document.activeElement?.matches('.card, .cp-card')) {
    openDetail(document.activeElement.dataset.id);
  }
});

document.addEventListener('change', e => {
  if (e.target.id === 'lim') {
    const v = Math.max(0, +e.target.value || 0);
    saveSettings({ speed_limit_mbps: v }).then(() => toast(v ? `Speed limit ${v} MB/s` : 'Speed limit off', 'ok'));
  } else if (e.target.id === 'download-completion-action') {
    const action = ['nothing', 'notify', 'sleep', 'shutdown'].includes(e.target.value) ? e.target.value : 'nothing';
    e.target.value = action;
    saveSettings({ download_completion_action: action });
  }
});

window.addEventListener('resize', closeCtxMenu);
window.addEventListener('blur', closeCtxMenu);
$('#window-controls').addEventListener('click', async e => {
  const action = e.target.closest('[data-window-action]')?.dataset.windowAction;
  if (!action) return;
  try {
    if (action === 'minimize') await appWindow.minimize();
    else if (action === 'toggle-maximize') await appWindow.toggleMaximize();
    else if (action === 'close') await appWindow.close();
  } catch (error) {
    toast(typeof error === 'string' ? error : (error?.message || 'Window action failed'), 'err');
  }
});
$('#view').addEventListener('scroll', closeCtxMenu);
$('#view').addEventListener('pointerover', e => {
  const card = e.target.closest('.card[data-id], .cp-card[data-id]');
  if (!card || card.contains(e.relatedTarget)) return;
  hoveredAmbientGameId = card.dataset.id;
  scheduleAmbientBackdrop(hoveredAmbientGameId);
  if (!document.body.classList.contains('eco-paused')
    && document.documentElement.classList.contains('ambient-glow')
    && card !== activeGlowCard) setAmbientGlow(card, e);
});
$('#view').addEventListener('pointerout', e => {
  const card = e.target.closest('.card[data-id], .cp-card[data-id]');
  if (card && !card.contains(e.relatedTarget)) {
    clearAmbientGlow(card);
    const nextCard = e.relatedTarget instanceof Element ? e.relatedTarget.closest('.card[data-id], .cp-card[data-id]') : null;
    if (nextCard) {
      hoveredAmbientGameId = nextCard.dataset.id;
      scheduleAmbientBackdrop(hoveredAmbientGameId);
    } else if (hoveredAmbientGameId === card.dataset.id) {
      hoveredAmbientGameId = null;
      scheduleAmbientBackdrop();
    }
  }
});
$('#view').addEventListener('pointermove', e => {
  if (!activeGlowCard) return;
  const rect = $('#view').getBoundingClientRect();
  $('#view').style.setProperty('--glow-x', `${Math.max(0, Math.min(100, (e.clientX - rect.left) / rect.width * 100))}%`);
});

$('#zoom').addEventListener('input', e => applyCardSize(e.target.value));
$('#zoom').addEventListener('change', e => saveSettings({ card_size: applyCardSize(e.target.value) }));

$('#btn-add').onclick = () => { closeCtxMenu(); const m = $('#add-menu'); m.hidden = !m.hidden; };
$('#btn-settings').onclick = () => { closeCtxMenu(); openSettings(); };
$('#search').addEventListener('input', e => { S.q = e.target.value; if (S.view === 'downloads') S.view = 'library'; render(); });
$('#sort').value = S.sort;
$('#sort').addEventListener('change', e => { S.sort = localStorage.sort = e.target.value; render(); });

// ---------- boot ----------
async function boot() {
  await Promise.all([
    listen('downloads', e => { S.jobs = e.payload; onJobs(); }),
    listen('install-move-progress', e => {
      const progress = e.payload;
      if (S.drawer?.id === progress.game_id) {
        S.drawer.moveProgress = progress;
        paintDrawerTop();
      }
      const status = $('#install-move-status');
      if (status) {
        status.textContent = progress.phase === 'complete'
          ? 'Install folder move complete'
          : `Moving install folder: ${progress.percent}%`;
      }
    }),
    listen('library-changed', () => loadGames()),
    listen('game-metadata-updated', e => updateGameRecord(e.payload)),
    listen('cover-updated', e => {
      const { id, path } = e.payload, g = byId(id);
      if (g && path) { g.cover_path = path; S.rev[id] = (S.rev[id] || 0) + 1; updateCoverInPlace(g); }
    }),
    listen('game-started', e => {
      const { id, elapsed } = e.payload;
      S.running.set(id, Date.now() - (elapsed || 0) * 1000);
      updateEcoMode();
      render();
    }),
    listen('game-stopped', e => {
      S.running.delete(e.payload.id);
      updateEcoMode();
      render(); loadGames(); loadPlaySessions();
    }),
    listen('game-added', e => toast(`${e.payload.title} was added to your library`, 'ok')),
    listen('dl-event', e => {
      const ev = e.payload, name = S.jobs.find(j => j.url === ev.url)?.title || S.jobs.find(j => j.url === ev.url)?.filename || 'Download';
      if (ev.type === 'completed') toast(`${name} finished`, 'ok');
      else if (ev.type === 'failed') toast(`${name} failed: ${ev.error}`, 'err');
    }),
  ]);
  const [games, jobs, settings, running, playSessions] = await Promise.all([
    call('get_games'), call('get_downloads'), call('get_settings'), call('get_running_games'), call('get_play_sessions'),
  ]);
  S.games = games || []; S.jobs = jobs || []; S.settings = settings || {}; S.playSessions = playSessions || [];
  applyAppearance(S.settings.theme, S.settings.accent_color, S.settings.ambient_poster_glow);
  applyUIStyle(S.settings.ui_style);
  for (const [id, secs] of Object.entries(running || {})) S.running.set(id, Date.now() - secs * 1000); // games already running (e.g. after a UI reload)
  updateEcoMode();
  applyCardSize(S.settings.card_size ?? 170);
  render(); onJobs(); renderExtStatus();
  if (S.games.some(g => !g.cover_path && !g.cover_custom)) invoke('fetch_missing_covers');
}
boot();