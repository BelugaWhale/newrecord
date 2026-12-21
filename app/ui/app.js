/* newrecord app UI (NEON v4 design, variant A "Arena light" with variant B's Markers menu). Everything comes from the Rust side through Tauri's invoke; no network. */
'use strict';

/* =====================================================================================================
   Tauri bridge
   ===================================================================================================== */
const TAURI = window.__TAURI__ && window.__TAURI__.core;
const invoke = (cmd, args) => TAURI ? TAURI.invoke(cmd, args) : Promise.reject(new Error('newrecord UI is not running inside the app'));
const fileSrc = p => TAURI ? TAURI.convertFileSrc(p) : p;
const videoPath = en => en.folder + '\\' + en.info.video;

/* =====================================================================================================
   settings for the look and the timeline
   ===================================================================================================== */
const CFG = {
  champBase: 'assets/champions/',      /* <lowercase name, letters only>.webp, e.g. kaisa, jarvaniv */
  markers: {rest: 8},                  /* px between neighbouring markers where a fight crowds them: they alternate above and below the line (a little smaller), so markers in one row are twice that apart */
  /* ultimates (the recorder's R icon detector, core/src/ult.rs); false hides them everywhere (markers, filters, lists, counts) */
  showUlts: true,
  /* ArenaSweats overlay on replays: the app's nrov protocol serves ArenaSweats Desktop's own OBS overlay page, laid out
     for a 1920x1080 canvas, and answers its /state polls with the state saved at overlay_time's position */
  overlay: {url: 'http://nrov.localhost/overlay.html', w: 1920, h: 1080, syncMs: 200, key: 'newrecord.overlay'},
  /* key presses on replays: a key appears at the right end of the row when it goes down, solid red while held, then
     lingers and fades; each new one moves the others left. Sizes are pixels of a 1920x1080 picture; the row sits in
     the gap between League's item bar (its right edge is `left`) and the minimap. Times in seconds */
  keys: {key: 'newrecord.keys', right: 1580, left: 1238, base: 1060, h: 54, gap: 5, font: 58, fade: 1.6, slide: .09, slant: 16},
  pollMs: 1000, pollRecMs: 250,        /* status poll; faster while the Recording screen shows live meters */
  /* ambient light: the game view's margins and glass bars glow with the current frame. A 64x36 copy is drawn about
     8 times a second while playing, each draw blended over the last (mix) so colour drifts instead of flickering.
     blur (CSS px at the glow's on-screen size) and tone are the look; app.js bakes them into a small canvas */
  ambient: {on: true, everyMs: 120, mix: .28, blur: 60, tone: 'saturate(1.55) brightness(1.05)'},
  /* the Library / Recording / Settings backdrop: a frame of the newest game, baked once into a small blurred canvas */
  backdrop: {w: 320, h: 180, blur: 12, tone: 'saturate(1.15) brightness(.78)'},
  /* prio: which marker sits on top where they overlap (a multikill counts one more than a kill).
     win: seconds before / after the moment a clip of this event covers (the same as the recorder's Kind::window) */
  types: [
    {k: 'kill', lab: 'Kills', one: 'Kill', prio: 10, win: [12, 8]},
    {k: 'death', lab: 'Deaths', one: 'Death', prio: 8, win: [12, 3]},
    {k: 'assist', lab: 'Assists', one: 'Assist', prio: 2, win: [12, 8]},
    {k: 'ult', lab: 'Ults', one: 'Ult', prio: 4, win: [5, 5]},
    {k: 'close', lab: 'Close calls', one: 'Close call', prio: 7, win: [12, 6]},
    {k: 'flash', lab: 'Flash', one: 'Flash', prio: 3, win: [5, 5]},
    {k: 'obj', lab: 'Objectives', one: 'Objective', prio: 5, win: [10, 5]},
    {k: 'bookmark', lab: 'Bookmarks', one: 'Bookmark', prio: 6, win: [20, 0]},
    {k: 'round', lab: 'Rounds', one: 'Round', prio: 0}],
  endPrio: 12, endWin: [10, 1],
  /* Rust event kinds to timeline types; round_start, round_end and game_start are not markers */
  kinds: {kill: 'kill', death: 'death', assist: 'assist', ultimate: 'ult', close_call: 'close', flash: 'flash', multikill: 'kill', first_blood: 'kill',
    ace: 'obj', dragon: 'obj', herald: 'obj', baron: 'obj', turret: 'obj', inhibitor: 'obj',
    victory: 'victory', defeat: 'defeat', bookmark: 'bookmark'},
  trackWhat: {Mix: 'everything below, mixed', Game: 'League only', Desktop: 'everything else (Discord, music)', Mic: 'your microphone'},
  meterDb: 60                          /* meters show the last 60 dB */
};
if (!CFG.showUlts) CFG.types = CFG.types.filter(T => T.k !== 'ult');
const TYPE = Object.fromEntries(CFG.types.map(T => [T.k, T]));

/* =====================================================================================================
   helpers
   ===================================================================================================== */
const $ = (s, r = document) => r.querySelector(s);
const $$ = (s, r = document) => [...r.querySelectorAll(s)];
const fmt = t => { t = Math.max(0, Math.round(t || 0)); const h = Math.floor(t / 3600), m = Math.floor(t / 60) % 60, s = String(t % 60).padStart(2, '0');
  return h ? `${h}:${String(m).padStart(2, '0')}:${s}` : `${m}:${s}`; };
const toS = s => { const p = String(s).trim().split(':').map(Number); return p.some(isNaN) ? null : p.reduce((a, b) => a * 60 + b, 0); };
const esc = s => String(s == null ? '' : s).replace(/[&<>"']/g, c => ({'&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;'}[c]));
const svg = (id, cls = 'i') => `<svg class="${cls}"><use href="#${id}"/></svg>`;
const kbd = combo => String(combo || '').split('+').filter(Boolean).map(x => `<b>${esc(x)}</b>`).join('');
const GIB = 1 << 30;
const bytesParts = b => b >= GIB ? [(b / GIB).toFixed(b >= 10 * GIB ? 1 : 2), 'GB'] : [Math.max(0, b / (1 << 20)).toFixed(0), 'MB'];
const fmtBytes = b => bytesParts(b || 0).join(' ');
const sizeHTML = b => { const [v, u] = bytesParts(b || 0); return `${v}<small>${u}</small>`; };
const errText = e => String(e && e.message ? e.message : e);
/* teams as champion icons: own champion first with a gold ring; the name is the hover title */
const champSlug = n => String(n || '').toLowerCase().replace(/[^a-z]/g, '');
const champHTML = (n, own) => `<img class="champ${own ? ' own' : ''}" src="${CFG.champBase}${champSlug(n)}.webp" alt="${esc(n)}" title="${esc(n)}" onerror="this.style.visibility='hidden'">`;
const teamHTML = (names, ownFirst = true) => `<span class="team">${names.filter(Boolean).map((n, i) => champHTML(n, ownFirst && i === 0)).join('')}</span>`;
const teamOf = g => [g.champion, ...(g.teammates || [])].filter(Boolean);
let toastT;
function toast(msg, ms = 3200){ const t = $('#toast'); t.textContent = msg; t.classList.add('on'); clearTimeout(toastT); toastT = setTimeout(() => t.classList.remove('on'), ms); }

/* =====================================================================================================
   state
   ===================================================================================================== */
const S = {games: [], storage: {used_bytes: 0, quota_bytes: 0, deleted: []}, settings: null,
  status: {state: 'idle', mode: '', champion: '', elapsed: 0, kda: [0, 0, 0], rounds: 0, folder: '', last_saved: null, error: null, peaks: [0, 0, 0, 0], bytes: 0},
  lastSaved: undefined, loaded: false};

function parseStart(s){
  const m = /^(\d{4})-(\d\d)-(\d\d)[ T](\d\d):(\d\d)(?::(\d\d))?/.exec(s || '');
  return m ? new Date(+m[1], m[2] - 1, +m[3], +m[4], +m[5], +(m[6] || 0)) : new Date(NaN);
}
function gameOf(en){
  const i = en.info || {}, started = parseStart(i.started), rounds = i.rounds || [], evs = i.events || [];
  const firstKill = evs.find(e => e.kind === 'kill');
  return {id: en.folder, en, info: i, champion: i.champion || '', teammates: i.teammates || [], mode: i.mode || 'League',
    started, day: isNaN(started) ? '' : started.toDateString(), time: isNaN(started) ? '' : started.toTimeString().slice(0, 5),
    len: i.duration || 0, result: i.result || '', kda: i.kda || [0, 0, 0], favorite: !!i.favorite, bytes: en.video_bytes || i.size_bytes || 0,
    w: rounds.filter(r => r.result === 'W').length, l: rounds.filter(r => r.result === 'L').length, nRounds: rounds.length,
    url: fileSrc(videoPath(en)), thumbT: firstKill ? firstKill.t : (i.duration || 0) * 0.4};
}

/* =====================================================================================================
   router
   ===================================================================================================== */
const SCREENS = ['library', 'game', 'recording', 'settings'];
let current = '';
function go(name){
  if (!SCREENS.includes(name)) name = 'library';
  // The Game screen shows the most recent game until another one is picked.
  if (name === 'game' && !G && S.games.length) return openGame(S.games[0].id);
  if (current === 'game' && name !== 'game') setPlaying(false);
  const gameView = (current === 'game') !== (name === 'game');
  current = name; document.body.dataset.screen = name;
  if (gameView){ syncOverlay(false); syncKeys(); }
  SCREENS.forEach(s => $('#s-' + s).classList.toggle('on', s === name));
  $$('.rail button').forEach(b => b.dataset.go === name ? b.setAttribute('aria-current', 'page') : b.removeAttribute('aria-current'));
  $('#main').scrollTop = 0;
  if (name === 'game') requestAnimationFrame(() => { if (G){ layoutMarkers(); ambient(1); } });
  if (name === 'library') requestAnimationFrame(moveInk);
  if (name === 'recording') renderRec();
  schedulePoll(0);
}
document.addEventListener('click', e => { const g = e.target.closest('[data-go]'); if (g) go(g.dataset.go); });

/* =====================================================================================================
   shared renderers
   ===================================================================================================== */
const resultWord = r => r === 'Win' ? 'Win' : r === 'Lose' ? 'Loss' : r;
function placeHTML(result){
  if (!result) return '<div class="place none"></div>';
  const m = /^(\d)(st|nd|rd|th)$/.exec(result);
  if (m) return `<div class="place p${m[1]}" aria-label="${m[1]}${m[2]} place"><span class="pn">${m[1]}</span><span class="ps">${m[2]}</span></div>`;
  return `<div class="place word ${result === 'Win' ? 'win' : 'lose'}">${esc(resultWord(result))}</div>`;
}
const kdaHTML = k => `<span class="kda">${k[0]}<span class="s">/</span><span class="d">${k[1]}</span><span class="s">/</span><span class="a">${k[2]}</span></span>`;
function roundsHTML(g){
  if (!g.w && !g.l) return g.nRounds ? `<span class="rnd">${g.nRounds}</span>` : '<span class="muted">—</span>';
  return `<span class="rnd">W${g.w}<span class="l">L${g.l}</span></span>`;
}

/* =====================================================================================================
   LIBRARY
   ===================================================================================================== */
const LIB = {tab: 'all', q: '', first: true};
function libTabs(){
  const G0 = S.games, modes = [...new Set(G0.map(g => g.mode))];
  const tabs = [{k: 'all', lab: 'All games', n: G0.length},
    ...modes.map(m => ({k: 'mode:' + m, lab: m, n: G0.filter(g => g.mode === m).length})),
    {k: 'fav', lab: 'Favourites', n: G0.filter(g => g.favorite).length}];
  if (S.storage.deleted.length || LIB.tab === 'deleted') tabs.push({k: 'deleted', lab: 'Recently deleted', n: S.storage.deleted.length});
  return tabs;
}
function renderTabs(){
  const ink = $('#libInk'), tabs = libTabs();
  if (!tabs.some(t => t.k === LIB.tab)) LIB.tab = 'all';
  $('#libTabs').innerHTML = tabs.map(t => `<button class="tab" role="tab" data-tab="${esc(t.k)}" aria-selected="${LIB.tab === t.k}">${esc(t.lab)} <i>${t.n}</i></button>`).join('');
  $('#libTabs').appendChild(ink);
  moveInk();
}
function moveInk(){
  const b = $('#libTabs [aria-selected="true"]'), ink = $('#libInk'); if (!b || !ink) return;
  ink.style.width = (b.offsetWidth - 16) + 'px'; ink.style.transform = `translateX(${b.offsetLeft + 8}px)`;
}
function dayLabel(d){
  if (isNaN(d)) return ['Undated', ''];
  const a = new Date(); a.setHours(0, 0, 0, 0); const b = new Date(d); b.setHours(0, 0, 0, 0);
  const n = Math.round((a - b) / 864e5);
  const lab = n === 0 ? 'Today' : n === 1 ? 'Yesterday' : d.toLocaleDateString('en-GB', {weekday: 'long'});
  return [lab, d.toLocaleDateString('en-GB', {weekday: n > 1 ? undefined : 'long', day: 'numeric', month: 'long', year: 'numeric'})];
}
/* the game's rounds as a thin strip along the bottom of its picture, placed in time like the replay's timeline */
function tileHTML(g, i){
  const reveal = LIB.first ? 'reveal' : '';
  const clips = (g.en.clips || []).length;
  return `<article class="tile ${reveal}" style="--i:${Math.min(i, 14)}" data-id="${esc(g.id)}" role="button" tabindex="0" aria-label="${esc(teamOf(g).join(', '))}, ${esc(g.mode)}${g.result ? ', ' + esc(resultWord(g.result)) : ''}">
    <div class="t-art"><video class="thumb" muted preload="none" playsinline data-src="${esc(g.url)}#t=${g.thumbT.toFixed(1)}"></video><span class="t-len">${fmt(g.len)}</span>
      ${clips ? `<span class="nclips">${clips} ${clips === 1 ? 'clip' : 'clips'}</span>` : ''}
      <button class="del" data-del="${esc(g.id)}" title="Move to Recently deleted" aria-label="Delete">${svg('i-trash')}</button>
      <button class="fav" aria-pressed="${g.favorite}" data-fav="${esc(g.id)}" title="${g.favorite ? 'Favourite: never removed by the storage limit' : 'Mark as favourite'}">${svg('i-star')}</button></div>
    <div class="t-body">
      <div class="t-head">${placeHTML(g.result)}<div class="t-name">${teamHTML(teamOf(g))}
        <div class="t-meta"><span class="chip ${g.mode === 'Arena' ? 'arena' : ''}">${esc(g.mode)}</span><span class="mono">${esc(g.time)}</span></div></div></div>
      <dl class="t-stats"><div><dt>K / D / A</dt><dd>${kdaHTML(g.kda)}</dd></div><div><dt>Rounds</dt><dd>${roundsHTML(g)}</dd></div><div><dt>Size</dt><dd>${sizeHTML(g.bytes)}</dd></div></dl>
    </div></article>`;
}
function liveTileHTML(i){
  const s = S.status, reveal = LIB.first ? 'reveal' : '';
  return `<article class="tile live ${reveal}" style="--i:${i}" data-live="1" role="button" tabindex="0" aria-label="Recording now">
    <div class="t-art"><div class="live-in"><span class="dot pulse"></span><span class="lt js-elapsed">${fmt(s.elapsed)}</span><span class="lr js-round">${s.rounds ? 'Round ' + s.rounds : 'Recording'}</span></div></div>
    <div class="t-body">
      <div class="t-head"><div class="place rec"><span class="dot pulse"></span>REC</div><div class="t-name">${s.champion ? teamHTML([s.champion]) : ''}
        <div class="t-meta"><span class="chip ${s.mode === 'Arena' ? 'arena' : ''}">${esc(s.mode || 'League')}</span><span class="rec-txt">Recording now</span></div></div></div>
      <dl class="t-stats"><div><dt>K / D / A</dt><dd class="js-kda">${kdaHTML(s.kda)}</dd></div><div><dt>Length</dt><dd class="js-elapsed">${fmt(s.elapsed)}</dd></div><div><dt>Size</dt><dd class="js-bytes">${sizeHTML(s.bytes)}</dd></div></dl>
    </div></article>`;
}
function emptyHTML(){
  const st = S.status.state, root = S.settings ? S.settings.root : '';
  const line = st === 'recording' ? 'Recording now' : st === 'waiting' ? 'League is loading a match' : 'Waiting for League';
  return `<div class="empty-state reveal" style="--i:2"><svg class="mark" aria-hidden="true"><use href="#logo-2"/></svg><h2>No games yet</h2>
    <p>newrecord records by itself when a League match starts. Finished games show up here, newest first.</p>
    <div class="stat-line"><span class="dot ${st === 'idle' ? '' : 'pulse'}" style="${st === 'idle' ? 'background:var(--c-tx-4)' : ''}"></span>${esc(line)}${root ? ` · saves to <span class="mono">${esc(root)}</span>` : ''}</div></div>`;
}
function deletedHTML(){
  const del = S.storage.deleted;
  if (!del.length) return '<p class="empty">Nothing in Recently deleted.</p>';
  const days = S.settings ? S.settings.keep_days : 3;
  return `<p class="note" style="margin-top:22px">Deleted games stay here for ${days} ${days === 1 ? 'day' : 'days'}, then they are removed for good.</p><div class="del-list">` + del.map(en => {
    const g = gameOf(en), exp = en.expires_at ? new Date(en.expires_at * 1000) : null;
    return `<div class="del-row">${placeHTML(g.result)}${teamHTML(teamOf(g))}<div class="what"><b>${esc(g.mode)} · ${esc(g.champion)}</b><small>${isNaN(g.started) ? '' : esc(g.started.toLocaleString('en-GB', {weekday: 'short', day: 'numeric', month: 'short', hour: '2-digit', minute: '2-digit'}))} · ${fmt(g.len)} · ${fmtBytes(g.bytes)}</small></div>
      <span class="exp">${exp ? 'Removed ' + esc(exp.toLocaleDateString('en-GB', {weekday: 'short', day: 'numeric', month: 'short'})) : ''}</span>
      <span class="acts"><button class="btn" data-restore="${esc(en.folder)}">${svg('i-undo')}Restore</button><button class="btn ghost danger" data-forever="${esc(en.folder)}">Delete forever</button></span></div>`;
  }).join('') + '</div>';
}
function renderLib(){
  const q = LIB.q.trim().toLowerCase(), tab = LIB.tab;
  $('.lib .tools').style.display = !S.games.length && !S.storage.deleted.length ? 'none' : '';
  if (tab === 'deleted'){ $('#libList').innerHTML = deletedHTML(); LIB.first = false; return; }
  const live = S.status.state === 'recording';
  if (!S.games.length && !live){ $('#libList').innerHTML = emptyHTML(); LIB.first = false; return; }
  const games = S.games.filter(g => (tab === 'all' || (tab === 'fav' ? g.favorite : tab === 'mode:' + g.mode)) &&
    (!q || [...teamOf(g), g.mode].join(' ').toLowerCase().includes(q)));
  const liveShown = live && !q && (tab === 'all' || tab === 'mode:' + S.status.mode);
  const groups = [];
  games.forEach(g => { let grp = groups.find(x => x.day === g.day); if (!grp) groups.push(grp = {day: g.day, d: g.started, items: []}); grp.items.push(g); });
  const todayKey = new Date().toDateString();
  if (liveShown && !groups.some(g => g.day === todayKey)) groups.unshift({day: todayKey, d: new Date(), items: []});
  let i = 2, html = '';
  groups.forEach(grp => {
    const [lab, dt] = dayLabel(grp.d), isToday = grp.day === todayKey;
    const count = grp.items.length + (isToday && liveShown ? 1 : 0);
    html += `<section class="day"><header class="day-h ${LIB.first ? 'reveal' : ''}" style="--i:${Math.min(i++, 14)}"><span class="slash"></span><h2>${esc(lab)}</h2><span class="date">${esc(dt)}</span><span class="rule"></span><span class="n">${count} ${count === 1 ? 'game' : 'games'}</span></header><div class="tiles">`;
    if (isToday && liveShown) html += liveTileHTML(i++);
    grp.items.forEach(g => html += tileHTML(g, i++));
    html += '</div></section>';
  });
  if (!groups.length) html = '<p class="empty">No games match. Try another tab or clear the search.</p>';
  dropThumbs();
  $('#libList').innerHTML = html;
  LIB.first = false;
  observeThumbs();
}
function renderLibHead(){
  const days = new Set(S.games.map(g => g.day)).size, used = S.storage.used_bytes, quota = S.storage.quota_bytes || 1;
  $('#libKicker').textContent = S.games.length ? `${S.games.length} ${S.games.length === 1 ? 'game' : 'games'} over ${days} ${days === 1 ? 'day' : 'days'}` : '';
  const [uv] = bytesParts(used), qv = (quota / GIB).toFixed(0);
  const pct = Math.min(100, used / quota * 100);
  $('#libQuota').innerHTML = `<div class="row"><span class="caps">Storage</span><span class="v">${uv}<small>${used >= GIB ? '' : 'MB '}of ${qv} GB</small></span></div>
    <div class="bar"><i style="width:${pct.toFixed(1)}%"></i></div><p class="rule-txt">Over the limit, the oldest games that are not favourites move to Recently deleted.</p>`;
  renderHero();
  setBackdrop(S.games[0]);
}
/* the page backdrop: one frame of the newest game. A video element that is not on the page seeks to the frame, it is
   copied into a 320x180 canvas and the video is let go (no decoder kept open); the blur and tone are then baked into the
   shown canvas, which the browser only scales up (object-fit: cover). Was: a paused <video> under a live CSS blur over
   the whole window. The blur is in canvas pixels, so it is baked again when the backdrop's size changes. */
const BD = {key: '', gen: 0, sharp: null, k: 0};
function setBackdrop(g){
  const bd = $('#libBackdrop');
  if (!g){ bd.innerHTML = ''; Object.assign(BD, {key: '', sharp: null, k: 0}); BD.gen++; return; }
  const key = g.url + '#' + g.thumbT.toFixed(1);
  if (BD.key === key) return;
  BD.key = key; const gen = ++BD.gen, v = document.createElement('video');
  const free = () => { v.removeAttribute('src'); v.load(); };
  const grab = () => {
    if (gen === BD.gen){
      const c = document.createElement('canvas'); c.width = CFG.backdrop.w; c.height = CFG.backdrop.h;
      try { c.getContext('2d').drawImage(v, 0, 0, c.width, c.height); BD.sharp = c; BD.k = 0; paintBackdrop(); } catch (e){ /* not decodable */ }
    }
    free();
  };
  v.muted = true; v.preload = 'auto'; v.playsInline = true;
  v.addEventListener('loadedmetadata', () => { v.currentTime = Math.max(0, Math.min(g.thumbT, (v.duration || 1) - 0.1)); }, {once: true});
  v.addEventListener('seeked', () => v.readyState >= 2 ? grab() : v.addEventListener('loadeddata', grab, {once: true}), {once: true});
  v.addEventListener('error', free, {once: true});
  v.src = g.url;
}
function paintBackdrop(){
  const bd = $('#libBackdrop'), W = bd.clientWidth, H = bd.clientHeight;
  if (!BD.sharp || !W || !H) return;                        /* hidden on the game screen: baked when it shows again */
  const k = Math.max(W / BD.sharp.width, H / BD.sharp.height);   /* object-fit: cover */
  if (BD.k && Math.abs(k / BD.k - 1) < 0.04) return;
  let c = bd.querySelector('canvas');
  if (!c){ c = document.createElement('canvas'); bd.replaceChildren(c); }
  c.width = BD.sharp.width; c.height = BD.sharp.height;
  const ctx = c.getContext('2d');
  ctx.filter = `blur(${(CFG.backdrop.blur / k).toFixed(2)}px) ${CFG.backdrop.tone}`;
  ctx.drawImage(BD.sharp, 0, 0);
  ctx.filter = 'none'; BD.k = k;
}
new ResizeObserver(paintBackdrop).observe($('#libBackdrop'));
/* the library opens on the game you just played: its result at hero size, the team, K/D/A, its rounds, and one
   button to watch it. The page backdrop is a frame of the same game. No games: the plain Library title. */
function heroWord(g){
  const m = /^(\d)(st|nd|rd|th)$/.exec(g.result || '');
  if (m) return `<span class="hero-word p${m[1]}">${m[1]}<small>${m[2]}</small></span>`;
  return g.result ? `<span class="hero-word ${g.result === 'Win' ? 'won' : 'lost'}">${g.result === 'Win' ? 'Victory' : 'Defeat'}</span>` : `<span class="hero-word">${esc(g.mode)}</span>`;
}
function renderHero(){
  const g = S.games[0], el = $('#libHero');
  if (!g){ el.classList.remove('on'); el.dataset.html = ''; el.innerHTML = `<p class="kicker"><span class="slash"></span><span>newrecord</span></p><h1 class="h1">Library</h1><p class="sub">Your recorded games, newest first. Open one to jump straight to its rounds, kills and deaths.</p>`; return; }
  const [day] = dayLabel(g.started), rounds = g.w || g.l ? `<span class="dmd"></span>Rounds <b class="rnd">W${g.w}<span class="l">L${g.l}</span></b>` : '';
  el.classList.add('on');
  const html = `<p class="kicker"><span class="slash"></span><span>Last game · ${esc(day)}${g.time ? ', ' + esc(g.time) : ''}</span></p>
    <div class="hero-main">${heroWord(g)}<div class="hero-facts">${teamHTML(teamOf(g))}
      <p class="hero-meta"><span class="chip ${g.mode === 'Arena' ? 'arena' : ''}">${esc(g.mode)}</span><span class="mono">${fmt(g.len)}</span><span class="dmd"></span>K/D/A ${kdaHTML(g.kda)}${rounds}</p></div></div>
    <div class="hero-acts"><button class="btn primary" data-open="${esc(g.id)}">${svg('i-play', 'i f')}Watch</button><span class="note">or pick any game below</span></div>`;
  if (el.dataset.html !== html){ el.dataset.html = html; el.innerHTML = html; }
}
$('#libHero').addEventListener('click', e => { const b = e.target.closest('[data-open]'); if (b) openGame(b.dataset.open); });

/* tile thumbnails: the frame at the first kill (or 40% in), loaded only when the tile scrolls into view. The video
   only fetches that one frame: it is copied into a canvas the size of the tile and let go, so the library holds a
   picture per game rather than a media player per game. Pictures are kept for the next render. */
const STILLS = new Map();
function still(v, scale, done){
  const grab = () => {
    if (v.readyState < 2 || v.seeking || !v.videoWidth || !v.isConnected) return;
    v.removeEventListener('loadeddata', grab); v.removeEventListener('seeked', grab);
    const dpr = window.devicePixelRatio || 1, box = v.parentElement.clientWidth || innerWidth;
    const w = Math.max(64, Math.min(v.videoWidth, Math.ceil(box * dpr * scale))), h = Math.round(w * v.videoHeight / v.videoWidth);
    const c = document.createElement('canvas'), g = c.getContext('2d', {alpha: false});
    c.width = w; c.height = h; c.className = v.className;
    g.imageSmoothingQuality = 'high';
    try { g.drawImage(v, 0, 0, w, h); } catch (e){ return; }
    v.replaceWith(c); v.removeAttribute('src'); v.load();
    if (done) done(c);
  };
  v.addEventListener('loadeddata', grab); v.addEventListener('seeked', grab);
}
/* Kept between openings of the window: the library is drawn from the last list and the last stills at once,
   so a library on a hard drive that has gone to sleep doesn't hold the window up while it spins. */
const KV = (() => {
  let db;
  const open = () => db || (db = new Promise((res, rej) => { const r = indexedDB.open('newrecord', 1); r.onupgradeneeded = () => r.result.createObjectStore('kv'); r.onsuccess = () => res(r.result); r.onerror = () => rej(r.error); }));
  const run = (mode, f) => open().then(d => new Promise(res => { const q = f(d.transaction('kv', mode).objectStore('kv')); q.onsuccess = () => res(q.result); q.onerror = () => res(undefined); })).catch(() => undefined);
  return {get: k => run('readonly', o => o.get(k)), set: (k, v) => run('readwrite', o => o.put(v, k)), del: k => run('readwrite', o => o.delete(k)), keys: () => run('readonly', o => o.getAllKeys())};
})();
function loadThumb(v){
  const id = v.closest('.tile').dataset.id, c = STILLS.get(id), src = v.dataset.src;
  if (c && c.dataset.src === src) return v.replaceWith(c);
  v.dataset.loading = '1';
  KV.get('still:' + id).then(async s => {
    if (s && s.src === src && s.blob) try {
      const b = await createImageBitmap(s.blob), cv = document.createElement('canvas');
      cv.width = b.width; cv.height = b.height; cv.className = v.className; cv.dataset.src = src;
      cv.getContext('2d', {alpha: false}).drawImage(b, 0, 0); b.close();
      STILLS.set(id, cv);
      if (v.isConnected) v.replaceWith(cv);
      return;
    } catch (e){}
    if (!v.isConnected) return;
    still(v, 1.25, pic => {
      pic.dataset.src = src; STILLS.set(id, pic);
      try { pic.toBlob(b => { if (b) KV.set('still:' + id, {src, blob: b}); }, 'image/jpeg', .85); } catch (e){}
    });
    // The asset protocol allows the window's origin, so the still can be kept (a canvas from another origin can't be read back).
    if (/^https?:/.test(src)) v.crossOrigin = 'anonymous';
    v.preload = 'metadata'; v.src = src;
  });
}
const thumbIO = 'IntersectionObserver' in window ? new IntersectionObserver(list => list.forEach(x => {
  if (!x.isIntersecting) return;
  thumbIO.unobserve(x.target); loadThumb(x.target);
}), {root: $('#main'), rootMargin: '300px 0px'}) : null;
function observeThumbs(){ $$('#libList video.thumb:not([src]):not([data-loading])').forEach(v => thumbIO ? thumbIO.observe(v) : loadThumb(v)); }
/* a re-render drops the tiles; stop the loads of the ones that were still fetching their frame */
function dropThumbs(){ $$('#libList video.thumb[src]').forEach(v => { v.removeAttribute('src'); v.load(); }); }

function applyLibrary(list, storage){
  S.games = (list || []).map(gameOf);
  for (const id of STILLS.keys()) if (!S.games.some(g => g.id === id)) STILLS.delete(id);
  S.storage = Object.assign({used_bytes: 0, quota_bytes: 0, deleted: []}, storage || {});
  S.loaded = true;
  renderLibHead(); renderTabs(); renderLib();
  if (current === 'recording') renderRec();
}
async function loadLibrary(){
  if (!S.loaded){
    const last = await KV.get('library');
    if (last && !S.loaded) try { const [list, storage] = JSON.parse(last); S.libJSON = last; applyLibrary(list, storage); } catch (e){}
  }
  let fresh;
  try { fresh = JSON.stringify(await Promise.all([invoke('matches'), invoke('storage')])); }
  catch (e){ toast('Could not read the library: ' + errText(e)); }
  if (fresh && fresh !== S.libJSON){
    S.libJSON = fresh; KV.set('library', fresh);
    const [list, storage] = JSON.parse(fresh);
    applyLibrary(list, storage);
    const ids = new Set(S.games.map(g => 'still:' + g.id));
    KV.keys().then(ks => (ks || []).forEach(k => { if (String(k).startsWith('still:') && !ids.has(k)) KV.del(k); }));
  } else if (!S.loaded) applyLibrary([], null);
  if (G && !S.games.some(g => g.id === G.id)) closeGame();
}

$('#libTabs').addEventListener('click', e => { const b = e.target.closest('[data-tab]'); if (!b) return; LIB.tab = b.dataset.tab; $$('#libTabs .tab').forEach(x => x.setAttribute('aria-selected', x === b)); moveInk(); renderLib(); });
$('#q').addEventListener('input', e => { LIB.q = e.target.value; renderLib(); });
$('#libList').addEventListener('click', async e => {
  const f = e.target.closest('[data-fav]'), d = e.target.closest('[data-del]'), r = e.target.closest('[data-restore]'), x = e.target.closest('[data-forever]');
  if (f){ e.stopPropagation(); const g = S.games.find(y => y.id === f.dataset.fav); if (g) setFav(g, !g.favorite); return; }
  if (d){ e.stopPropagation(); deleteGame(d.dataset.del); return; }
  if (r){ try { await invoke('restore_match', {folder: r.dataset.restore}); toast('Restored to the library.'); await loadLibrary(); } catch (err){ toast('Could not restore: ' + errText(err)); } return; }
  if (x){
    if (x.dataset.sure !== '1'){ x.dataset.sure = '1'; x.textContent = 'Click again to delete'; setTimeout(() => { if (x.isConnected){ x.dataset.sure = ''; x.textContent = 'Delete forever'; } }, 3000); return; }
    try { await invoke('delete_forever', {folder: x.dataset.forever}); toast('Deleted for good.'); await loadLibrary(); } catch (err){ toast('Could not delete: ' + errText(err)); }
    return;
  }
  const t = e.target.closest('.tile'); if (!t) return;
  if (t.dataset.live) return go('recording');
  openGame(t.dataset.id);
});
$('#libList').addEventListener('keydown', e => { if (e.key === 'Enter' && e.target.classList.contains('tile')) e.target.click(); });
async function setFav(g, on){
  try { await invoke('set_favorite', {folder: g.id, on}); }
  catch (e){ toast('Could not change the favourite: ' + errText(e)); return; }
  g.favorite = on; g.info.favorite = on;
  $$('[data-fav]').filter(b => b.dataset.fav === g.id).forEach(b => { b.setAttribute('aria-pressed', on); b.title = on ? 'Favourite: never removed by the storage limit' : 'Mark as favourite'; });
  if (G && G.id === g.id) $('#gfav').setAttribute('aria-pressed', on);
  renderTabs();
  if (LIB.tab === 'fav') renderLib();
  toast(on ? `${g.champion || 'Game'} saved as a favourite. The storage limit won't remove it.` : `${g.champion || 'Game'} is no longer a favourite.`);
}
async function deleteGame(id){
  const g = S.games.find(y => y.id === id); if (!g) return;
  if (G && G.id === id){ setPlaying(false); }
  try { await invoke('delete_match', {folder: id}); }
  catch (e){ toast('Could not delete: ' + errText(e)); return; }
  toast(`${g.champion || 'Game'} moved to Recently deleted.`);
  if (G && G.id === id){ closeGame(); go('library'); }
  await loadLibrary();
}

/* =====================================================================================================
   GAME VIEW
   ===================================================================================================== */
const track = $('#tlTrack'), prev = $('#tlPrev'), vid = $('#vid'), pvVid = $('#pvVid');
let G = null, LEN = 1, ROUNDS = [], EVENTS = [], AUD = [];
const st = {t: 0, inT: 0, outT: 0, src: '', playing: false, track: 'Mix', speed: 1, active: '', trimming: false, clipEnd: 0,
  show: Object.fromEntries(CFG.types.map(T => [T.k, true]))};
const view = {v0: 0, v1: 1};
const span = () => Math.max(1e-6, view.v1 - view.v0);
const vfrac = t => (t - view.v0) / span();
const vpct = t => (vfrac(t) * 100) + '%';
const vclamp = t => Math.max(0, Math.min(100, vfrac(t) * 100)) + '%';
/* a little slack at the start: a seek to a round's start can land on the frame just before it */
const roundAt = t => ROUNDS.find(r => t >= r.s0 - 0.25 && t <= r.s1);
const isEnd = e => e.type === 'victory' || e.type === 'defeat';
const shown = e => isEnd(e) || st.show[e.type];
const visibleEvents = () => EVENTS.filter(shown);
const evById = id => EVENTS.find(x => x.id === id);
/* a bye: our team skipped combat that round (the recorder flags it; older games: no opponents, no result) */
const isBye = r => !!r.bye || (!r.result && !(r.vs || []).length);
const roundName = r => `Round ${r.n}${isBye(r) ? ' · Bye' : r.arena ? ' · ' + r.arena : ''}`;
const roundNameHTML = r => `Round ${r.n}${isBye(r) ? ' <span class="arena">· Bye</span>' : r.arena ? ` <span class="arena">· ${esc(r.arena)}</span>` : ''}`;
const wlHTML = r => r.result ? `<span class="wlm ${r.result}" title="${r.result === 'W' ? 'Won' : 'Lost'}">${r.result}</span>` : '';
const prioOf = e => isEnd(e) ? CFG.endPrio : (TYPE[e.type] ? TYPE[e.type].prio : 0) + (e.multi ? 1 : 0);
const evWindow = e => isEnd(e) ? CFG.endWin : (TYPE[e.type] && TYPE[e.type].win) || [10, 5];

function icon(type){
  switch (type){
    case 'kill': return '<span class="dia"></span>';
    case 'assist': return '<span class="cir"></span>';
    case 'death': return svg('i-cross', 'i c-death');
    case 'ult': return svg('i-bolt', 'i f c-ult');
    case 'close': return svg('i-heart', 'i f c-closecall');
    case 'flash': return svg('i-spark', 'i f c-flash');
    case 'obj': return '<span class="hex"></span>';
    case 'bookmark': return '<svg class="i c-bm" style="stroke-width:1.6"><use href="#i-flag"/></svg>';
    case 'victory': return svg('i-trophy', 'i c-vic');
    case 'defeat': return svg('i-trophy', 'i c-def');
    case 'round': return '<span class="band-ico"></span>';
  }
  return '';
}

/* Rust events to timeline markers: a multikill or first blood joins the kill it belongs to */
function buildEvents(info){
  /* In Arena an "Ace" is just a team going out, which the rounds already show */
  const arena = info.game_mode === 'CHERRY' || info.mode === 'Arena';
  const raw = (info.events || []).filter(e => CFG.kinds[e.kind] && !(arena && e.kind === 'ace') && (CFG.showUlts || e.kind !== 'ultimate')).slice().sort((a, b) => a.t - b.t);
  const out = [], extra = [];
  raw.forEach(e => (e.kind === 'multikill' || e.kind === 'first_blood' ? extra : out).push({kind: e.kind, type: CFG.kinds[e.kind], s: +e.t || 0, text: e.label || e.kind, round: e.round}));
  extra.forEach(x => {
    const near = out.filter(e => e.kind === 'kill' && Math.abs(e.s - x.s) <= 2.5).sort((a, b) => Math.abs(a.s - x.s) - Math.abs(b.s - x.s))[0];
    if (near){ if (x.kind === 'multikill') near.multi = x.text; else near.tag = x.text; }
    else out.push(x.kind === 'multikill' ? {...x, multi: x.text} : x);
  });
  out.sort((a, b) => a.s - b.s);
  return out.map((e, i) => ({...e, id: 'e' + i}));
}
const evExtra = e => (e.multi ? `<span class="x2">${esc(e.multi.toUpperCase())}</span>` : '') + (e.tag ? `<span class="x2">${esc(e.tag.toUpperCase())}</span>` : '');
const evLine = e => esc(e.text) + (e.multi ? ' · ' + esc(e.multi.toLowerCase()) : '') + (e.tag ? ' · ' + esc(e.tag.toLowerCase()) : '');

function openGame(id){
  const g = S.games.find(x => x.id === id); if (!g) return;
  if (!G || G.id !== id){
    G = g;
    LEN = Math.max(1, g.len);
    ROUNDS = (g.info.rounds || []).map(r => ({...r, bye: isBye(r), s0: +r.start, s1: +r.end, id: 'r' + r.n}));
    EVENTS = buildEvents(g.info);
    view.v0 = 0; view.v1 = LEN;
    Object.assign(st, {t: 0, inT: 0, outT: 0, src: '', active: '', clipEnd: 0});
    setTrim(false, true); setDrawer(false);
    $('#s-game').classList.remove('none');
    $('#railGame').removeAttribute('disabled');
    renderGameHead(); buildTimeline(); buildToggles(); buildList(); renderClips();
    AUD = []; renderAudioMenu();
    $('#s-game').classList.remove('lit'); ambReset();
    vid.src = g.url; vid.playbackRate = st.speed; applyVolume();
    pvVid.src = g.url;   /* preload=metadata: no frames are fetched until the first hover asks for one */
    syncOverlay(true); syncKeys();
    const first = EVENTS.find(e => e.type === 'kill');
    if (first){ const w = evWindow(first); st.inT = Math.max(0, first.s - w[0]); st.outT = Math.min(LEN, first.s + w[1]); st.src = `Kill window: ${w[0]} s before, ${w[1]} s after`; }
    else { st.inT = 0; st.outT = Math.min(LEN, 20); st.src = 'Custom'; }
    render();
  }
  go('game');
}
function closeGame(){
  G = null; vid.removeAttribute('src'); vid.load(); pvVid.removeAttribute('src'); pvVid.load();
  $('#s-game').classList.remove('lit');
  syncOverlay(true); syncKeys();
  $('#s-game').classList.add('none');
}

function renderGameHead(){
  const placed = /^\d(st|nd|rd|th)$/.test(G.result || '');
  $('#gvPlace').innerHTML = placed ? placeHTML(G.result) : '';
  $('#gvTeam').innerHTML = teamHTML(teamOf(G));
  $('#gvTitle').textContent = G.result === 'Win' ? 'Victory' : G.result === 'Lose' ? 'Defeat' : placed ? 'place' : G.mode;
  $('#gvTitle').className = G.result === 'Win' ? 'won' : G.result === 'Lose' ? 'lost' : placed ? 'placed' : '';
  const when = isNaN(G.started) ? '' : G.started.toLocaleString('en-GB', {weekday: 'short', day: 'numeric', month: 'short', hour: '2-digit', minute: '2-digit'});
  const facts = [`<span class="chip ${G.mode === 'Arena' ? 'arena' : ''}">${esc(G.mode)}</span>`, esc(when), `<span class="mono">${fmt(G.len)}</span>`,
    `K/D/A <b>${G.kda.join('/')}</b>`, G.w || G.l ? `Rounds <b>W${G.w} L${G.l}</b>` : ''].filter(Boolean);
  $('#gvMeta').innerHTML = facts.join('<span class="dmd"></span>');
  $('#showfolder').title = videoPath(G.en);
  $('#gfav').setAttribute('aria-pressed', !!G.favorite);
  $('#tlen').textContent = '/ ' + fmt(LEN);
  $('#evN').textContent = EVENTS.length;
}

function buildTimeline(){
  let h = '<div class="tl-rail"></div><div class="tl-fill" id="tlFill"></div>';
  ROUNDS.forEach((r, k) => h += `<button class="band ${r.bye ? 'bye' : esc(r.result || '')}" data-r="${r.id}" style="--k:${k}" aria-label="${esc(roundName(r))}"><i class="tick"></i><b>R${r.n}</b></button>`);
  EVENTS.forEach(e => h += `<button class="mk ${isEnd(e) ? 'vic' : ''}" data-e="${e.id}" data-type="${e.type}" style="--z:${prioOf(e)}" aria-label="${fmt(e.s)} ${evLine(e)}">${icon(e.type)}</button>`);
  h += `<div class="tl-trim" id="trim"><span class="th in" data-h="in" title="Drag clip start"></span><span class="th out" data-h="out" title="Drag clip end"></span></div>
    <div class="tl-hover" id="tlHover"></div><div class="tl-ph" id="ph"></div>`;
  track.innerHTML = h;
  render.tk = '';
  for (const k in RC) if (k !== 'W') delete RC[k];
}

/* No boxes. Markers are plain icons on the line at their time. Where a fight crowds them they split into two rows,
   just above and just below the line, taking turns in time order (CFG.markers.rest px apart, so markers in the same
   row are twice that apart), each a little smaller so the timeline keeps its height. Pointing at a crowded spot lists all its events in the hover
   preview, one clickable row each; nothing moves on the track. */
let CLUSTERS = [], REST = {};
function layoutMarkers(){
  if (!G) return;
  const W = track.clientWidth; if (!W) return;
  RC.W = W;
  hidePrev();
  $$('#tlTrack .band').forEach(b => {
    const r = ROUNDS.find(x => x.id === b.dataset.r), w = (r.s1 - r.s0) / span();
    b.style.left = vpct(r.s0); b.style.width = (w * 100) + '%';
    /* the "R6" label may run past a short round into the shop gap; hide it only if it would reach the next label */
    const nx = ROUNDS.find(x => x.s0 > r.s0), room = nx ? (nx.s0 - r.s0) / span() * W : Infinity;
    b.querySelector('b').style.display = room < ('R' + r.n).length * 7 + 6 ? 'none' : '';
  });
  const STEP = CFG.markers.rest, wide = g => (g.items.length - 1) * STEP;
  const groups = visibleEvents().map(e => ({items: [e], c: vfrac(e.s) * W}));
  for (let merged = true; merged;){
    merged = false;
    for (let i = 0; i < groups.length - 1; i++){
      const a = groups[i], b = groups[i + 1];
      /* two markers closer than a row's spacing would touch: they join one crowded spot */
      if ((b.c - wide(b) / 2) - (a.c + wide(a) / 2) < 2 * STEP){
        const items = [...a.items, ...b.items];
        groups.splice(i, 2, {items, c: items.reduce((sum, e) => sum + vfrac(e.s) * W, 0) / items.length});
        merged = true; break;
      }
    }
  }
  /* a group whose moment is on the row stays wholly on it: a fan (or a marker at the very start or end, like Victory)
     does not run past an edge, where the row clips it and it could not be clicked */
  const half = parseFloat(getComputedStyle(track).getPropertyValue('--mk')) / 2 || 9;
  groups.forEach(g => { if (g.c < 0 || g.c > W) return; const lo = wide(g) / 2 + half; g.c = Math.max(lo, Math.min(W - lo, g.c)); });
  CLUSTERS = groups;
  const pos = REST = {}, grp = {}, row = {};
  groups.forEach((g, gi) => g.items.forEach((e, i) => {
    pos[e.id] = g.c + (i - (g.items.length - 1) / 2) * STEP; grp[e.id] = gi;
    row[e.id] = g.items.length < 2 ? 0 : i % 2 ? 1 : -1;
  }));
  $$('#tlTrack .mk').forEach(m => {
    const id = m.dataset.e, on = id in pos;
    m.classList.toggle('off', !on);
    m.dataset.g = on ? grp[id] : '';
    m.style.left = (on ? pos[id] : vfrac(evById(id).s) * W) + 'px';
    m.style.setProperty('--row', on ? row[id] : 0);
    m.classList.toggle('row', on && row[id] !== 0);
  });
  $('#tl').classList.toggle('no-rounds', !st.show.round);
  $('#tlEndL').textContent = fmt(view.v0); $('#tlEndR').textContent = fmt(view.v1);
}
/* zoom the one row to the clip while trimming, back to the whole game after */
function setView(v0, v1, animate = true){
  view.v0 = Math.max(0, v0); view.v1 = Math.min(LEN, v1);
  const tl = $('#tl');
  if (animate){ tl.classList.add('zoom'); clearTimeout(setView.t); setView.t = setTimeout(() => tl.classList.remove('zoom'), 600); }
  layoutMarkers(); render();
}
function zoomToClip(){ const pad = Math.max(30, (st.outT - st.inT) * 1.2); setView(st.inT - pad, st.outT + pad); }

/* event types: one Markers menu (M) on the right of the bottom bar: a checkbox row per type with its icon, count and
   number key (1-4 flip a type while the game shows), All / None. The button says "1 off" while types are hidden.
   The menu stays open while you flip; the choice is remembered between sessions (localStorage). */
const MK_STORE = 'newrecord.markers';
let MK_KEYS = [];
try { ((JSON.parse(localStorage.getItem(MK_STORE)) || {}).hidden || []).forEach(k => { if (k in st.show) st.show[k] = false; }); } catch (e){ /* none saved */ }
const saveShow = () => { try { localStorage.setItem(MK_STORE, JSON.stringify({hidden: Object.keys(st.show).filter(k => !st.show[k])})); } catch (e){ /* private mode */ } };
const typeCount = k => k === 'round' ? ROUNDS.length : EVENTS.filter(e => e.type === k).length;
function buildToggles(){
  const types = CFG.types.filter(T => typeCount(T.k));
  MK_KEYS = types.map(T => T.k);
  $('#mkMenu').innerHTML = `<div class="mh"><span>Show on the timeline</span>${types.length > 1 ? '<span class="mh-a"><button data-all="1">All</button><button data-all="0">None</button></span>' : ''}</div>` +
    (types.length ? types.map((T, i) => `<button role="menuitemcheckbox" aria-checked="${st.show[T.k]}" data-t="${T.k}"><span class="cb">${svg('i-check')}</span><span class="ico">${icon(T.k)}</span><span class="lbl">${T.lab}</span><i>${typeCount(T.k)}</i>${i < 9 ? `<span class="kbd"><b>${i + 1}</b></span>` : '<span></span>'}</button>`).join('')
      : '<p class="warn">No events were recorded for this game.</p>');
  updateMkBtn();
}
function updateMkBtn(){
  const off = MK_KEYS.filter(k => !st.show[k]).length;
  $('#mkN').textContent = off ? `${off} off` : '';
  $('#mkBtn').classList.toggle('filtered', off > 0);
  $('#mkBtn').title = off ? `Markers on the timeline: ${off} ${off === 1 ? 'type' : 'types'} hidden (M)` : 'Markers on the timeline (M)';
}
/* flip one or more types, then redraw the row, the drawer and the button once */
function setShow(keys, on){
  keys = [].concat(keys).filter(k => k in st.show);
  if (!keys.length) return;
  keys.forEach(k => { st.show[k] = on; const b = $(`#mkMenu [data-t="${k}"]`); if (b) b.setAttribute('aria-checked', on); });
  saveShow(); updateMkBtn(); layoutMarkers(); buildList();
}
$('#mkMenu').addEventListener('click', e => {
  e.stopPropagation();
  const b = e.target.closest('[data-t]'), all = e.target.closest('[data-all]');
  if (b) setShow(b.dataset.t, !st.show[b.dataset.t]);
  else if (all) setShow(MK_KEYS, all.dataset.all === '1');
});

function buildList(){
  const items = [...ROUNDS.map(r => ({kind: 'r', s: r.s0 - 0.001, r})), ...EVENTS.map(e => ({kind: 'e', s: e.s, e}))].sort((a, b) => a.s - b.s);
  const shownE = EVENTS.filter(shown).length;
  $('#evcount').textContent = EVENTS.length || ROUNDS.length
    ? `${shownE} of ${EVENTS.length} events shown${ROUNDS.length ? ` · ${ROUNDS.length} rounds` : ''} · click one to jump`
    : 'No events were recorded for this game.';
  $('#evlist').innerHTML = items.map(it => {
    if (it.kind === 'r'){
      if (!st.show.round) return '';
      const r = it.r;
      return `<button class="rh ${esc(r.result || '')}" data-r="${r.id}"><span class="rh-t"><b>Round ${r.n}${r.bye ? ' <span>· Bye</span>' : r.arena ? ` <span>· ${esc(r.arena)}</span>` : ''}</b>${(r.vs || []).length ? `<small>vs ${teamHTML(r.vs, false)}</small>` : ''}</span>${wlHTML(r) || '<span></span>'}<span class="tm">${fmt(r.s0)}–${fmt(r.s1)}</span></button>`;
    }
    const e = it.e;
    if (!shown(e)) return '';
    return `<button class="ev ${e.type}" data-e="${e.id}"><span class="ico">${icon(e.type)}</span><span>${esc(e.text)}${evExtra(e)}</span><span class="tm">${fmt(e.s)}</span></button>`;
  }).join('');
  markActive();
}
function markActive(){
  $$('#evlist .act').forEach(x => x.classList.remove('act'));
  $$('#tlTrack .mk.act, #tlTrack .band.act').forEach(x => x.classList.remove('act'));
  if (!st.active) return;
  if (st.active[0] === 'r'){ const bd = $(`#tlTrack .band[data-r="${st.active}"]`); if (bd) bd.classList.add('act'); }
  const k = st.active[0] === 'r' ? 'r' : 'e';
  const el = $(`#evlist [data-${k}="${st.active}"]`);
  const mk = $(`#tlTrack .mk[data-e="${st.active}"]`); if (mk) mk.classList.add('act');
  if (el){ el.classList.add('act'); const L = $('#evlist'); const top = el.offsetTop - L.offsetTop;
    if (top < L.scrollTop || top > L.scrollTop + L.clientHeight - 40) L.scrollTop = top - 80; }
}
function renderClips(){
  const clips = (G && G.en.clips) || [];
  $('#clips').innerHTML = clips.length ? `<div class="ph"><span class="slash"></span><h3>Clips</h3><span class="rule"></span></div>` +
    clips.map(c => `<div class="clip-row"><span title="${esc(c.path)}">${esc(c.name)}</span><small>${fmtBytes(c.size_bytes)}</small><button class="ibtn" data-show="${esc(c.path)}" title="Show in folder" aria-label="Show in folder">${svg('i-folder')}</button></div>`).join('') : '';
}
$('#clips').addEventListener('click', e => { const b = e.target.closest('[data-show]'); if (b) showInFolder(b.dataset.show); });

/* While playing this runs on every frame. It writes to the page only what changed: on a whole game the playhead
   moves about a pixel a second (it is placed in half-pixel steps) and the clock changes once a second, so most
   frames cost no style, layout or paint at all. */
const RC = {W: 0};
const put = (k, v, f) => { if (RC[k] !== v){ RC[k] = v; f(v); } };
function render(){
  if (!G) return;
  const steps = 2 * (RC.W || 4000), ph = Math.round(vfrac(st.t) * steps) / steps;
  put('ph', ph, v => $('#ph').style.left = (v * 100) + '%');
  put('pho', st.t < view.v0 || st.t > view.v1 ? 0 : 1, v => $('#ph').style.opacity = v);
  put('fill', Math.max(0, Math.min(1, ph)), v => $('#tlFill').style.width = (v * 100) + '%');
  put('now', fmt(st.t), v => $('#tnow').textContent = v);
  put('trim', vpct(st.inT) + ' ' + ((st.outT - st.inT) / span() * 100) + '%', v => { const tr = $('#trim'), [l, w] = v.split(' '); tr.style.left = l; tr.style.width = w; });
  const tk = st.trimming + '|' + st.inT + '|' + st.outT;
  if (tk !== render.tk){ render.tk = tk;
    $$('#tlTrack .mk').forEach(m => { const s = evById(m.dataset.e).s; m.classList.toggle('out', st.trimming && (s < st.inT || s > st.outT)); }); }
  const tin = $('#tin'), tout = $('#tout'), fin = fmt(st.inT), fout = fmt(st.outT);
  if (tin.value !== fin && document.activeElement !== tin) tin.value = fin;
  if (tout.value !== fout && document.activeElement !== tout) tout.value = fout;
  put('clen', fmt(st.outT - st.inT), v => $('#clen').textContent = v);
  put('csrc', st.src || 'Custom', v => $('#csrc').textContent = v);
  const pr = $('#pround');
  put('prd', ROUNDS.length ? '' : 'none', v => pr.style.display = v);
  if (!ROUNDS.length) return;
  const r = roundAt(st.t), next = ROUNDS.find(x => x.s0 > st.t);
  const html = r ? `<span>${roundNameHTML(r)}</span>${wlHTML(r)}`
    : st.t < ROUNDS[0].s0 ? `<span>Start</span><span class="sub">before Round 1</span>`
    : !next ? `<span>End</span><span class="sub">after the final round</span>`
    : `<span>Shop</span><span class="sub">before Round ${next.n}</span>`;
  put('pr', html, v => pr.innerHTML = v);
}
function seek(t){
  st.t = Math.min(LEN, Math.max(0, t));
  if (G && Math.abs((vid.currentTime || 0) - st.t) > 0.05) try { vid.currentTime = st.t; } catch (e){ /* not loaded yet */ }
  render();
}
function pickEvent(id){
  const e = evById(id); if (!e) return; st.active = id;
  const w = evWindow(e);
  st.inT = Math.max(0, Math.round(e.s - w[0])); st.outT = Math.min(LEN, Math.round(e.s + w[1]));
  st.src = `${isEnd(e) ? (e.type === 'victory' ? 'Victory' : 'Defeat') : TYPE[e.type].one} window: ${w[0]} s before, ${w[1]} s after`;
  seek(Math.max(0, e.s - Math.min(w[0], 5))); markActive();
  if (st.trimming) zoomToClip();
}
function pickRound(id){
  const r = ROUNDS.find(x => x.id === id); if (!r) return; st.active = id;
  st.inT = Math.floor(r.s0); st.outT = Math.ceil(r.s1); st.src = `Round ${r.n}: whole round`;
  seek(r.s0); markActive();
  if (st.trimming) zoomToClip();
}
$('#evlist').addEventListener('click', e => { const b = e.target.closest('button'); if (!b) return; b.dataset.r ? pickRound(b.dataset.r) : pickEvent(b.dataset.e); });

/* timeline pointer: seek, markers, bands, trim handles, hover preview */
const tFromX = x => { const r = track.getBoundingClientRect(); return Math.min(view.v1, Math.max(view.v0, view.v0 + (x - r.left) / r.width * span())); };
track.addEventListener('pointerdown', e => {
  if (!G) return;
  const h = e.target.closest('.th'), mk = e.target.closest('.mk'), band = e.target.closest('.band');
  if (mk){ pickEvent(mk.dataset.e); return; }
  /* a round's start line and its R label pick the round; anywhere else inside it seeks like the rest of the track */
  const near = el => { const r = el.getBoundingClientRect(); return e.clientX >= r.left - 5 && e.clientX <= r.right + 5 && e.clientY >= r.top - 4 && e.clientY <= r.bottom + 4; };
  if (band && !st.trimming && !h && [...band.querySelectorAll('.tick, b')].some(near)){ pickRound(band.dataset.r); return; }
  track.setPointerCapture(e.pointerId);
  const mode = h ? h.dataset.h : 'seek';
  const move = ev => {
    const t = tFromX(ev.clientX);
    if (mode === 'seek') seek(t);
    else { const tr = Math.round(t); if (mode === 'in') st.inT = Math.min(tr, st.outT - 1); else st.outT = Math.max(tr, st.inT + 1); st.src = 'Custom'; seek(mode === 'in' ? st.inT : st.outT); }
  };
  move(e);
  const up = () => { track.removeEventListener('pointermove', move); track.removeEventListener('pointerup', up); track.removeEventListener('pointercancel', up); };
  track.addEventListener('pointermove', move); track.addEventListener('pointerup', up); track.addEventListener('pointercancel', up);
});
/* hover preview: a frame from the video plus one line; at a crowded spot, a row per event there that you can click */
let prevG = -1, prevT = 0, pvWant = null;
function pvSeek(t){
  if (!pvVid.src) return;
  if (pvVid.seeking || pvVid.readyState < 1){ pvWant = t; return; }
  if (Math.abs(pvVid.currentTime - t) > 0.4) pvVid.currentTime = t;
}
pvVid.addEventListener('seeked', () => { if (pvWant != null){ const t = pvWant; pvWant = null; pvSeek(t); } });
pvVid.addEventListener('loadedmetadata', () => { if (pvWant != null){ const t = pvWant; pvWant = null; pvSeek(t); } });
function showPrev(x){
  const half = prev.offsetWidth / 2, W = track.clientWidth;
  prev.style.left = Math.min(Math.max(x + 18, half + 4), W + 18 - half) + 'px';
  clearTimeout(prevT); prev.classList.add('on');
}
function hidePrev(soon){
  clearTimeout(prevT);
  const done = () => { prev.classList.remove('on', 'list'); prevG = -1; };
  if (soon) prevT = setTimeout(done, 220); else done();
}
function markRow(id){
  $$('.pv-row', prev).forEach(b => b.classList.toggle('on', b.dataset.e === id));
  const e = evById(id); if (e) pvSeek(e.s);
}
function listSpot(gi, id){
  const g = CLUSTERS[gi]; prevG = gi; prev.classList.add('list');
  prev.querySelector('.pv-list').innerHTML = g.items.map(e =>
    `<button class="pv-row" role="listitem" data-e="${e.id}"><span class="mono">${fmt(e.s)}</span><span class="ico">${icon(e.type)}</span><span class="tx">${evLine(e)}</span></button>`).join('');
  markRow(id); showPrev(g.c);
}
track.addEventListener('pointermove', e => {
  if (!G) return;
  clearTimeout(prevT);
  const r = track.getBoundingClientRect(), x = e.clientX - r.left, y = e.clientY - r.top;
  const mk = e.target.closest('.mk'), gi = mk && mk.dataset.g !== '' ? +mk.dataset.g : -1;
  if (gi >= 0 && CLUSTERS[gi] && CLUSTERS[gi].items.length > 1){
    $('#tlHover').style.left = vpct(evById(mk.dataset.e).s);
    if (prevG !== gi) listSpot(gi, mk.dataset.e); else markRow(mk.dataset.e);
    return;
  }
  /* on the way up from a crowded spot to its list, keep the list */
  if (!mk && prevG >= 0 && CLUSTERS[prevG]){
    const xs = CLUSTERS[prevG].items.map(v => REST[v.id]), railY = parseFloat(getComputedStyle(track).getPropertyValue('--tl-rail-y')) || 33;
    if (x > Math.min(...xs) - 18 && x < Math.max(...xs) + 18 && y < railY + 14) return;
  }
  prev.classList.remove('list'); prevG = -1;
  const ev = mk ? evById(mk.dataset.e) : null, t = ev ? ev.s : tFromX(e.clientX);
  $('#tlHover').style.left = vpct(t);
  const rd = roundAt(t);
  let label = rd ? `${esc(roundName(rd))}${wlHTML(rd)}` : !ROUNDS.length ? '' : (t < ROUNDS[0].s0 ? 'Before Round 1' : 'Shop phase');
  if (ev) label = `<span class="ico">${icon(ev.type)}</span>${evLine(ev)}`;
  pvSeek(t);
  prev.querySelector('p').innerHTML = `<span class="mono">${fmt(t)}</span>${label}`;
  showPrev(x);
});
track.addEventListener('pointerleave', () => hidePrev(prevG >= 0));
prev.addEventListener('pointerenter', () => clearTimeout(prevT));
prev.addEventListener('pointerleave', () => hidePrev(true));
prev.addEventListener('pointerover', e => { const row = e.target.closest('.pv-row'); if (row) markRow(row.dataset.e); });
prev.addEventListener('click', e => { const row = e.target.closest('.pv-row'); if (row) pickEvent(row.dataset.e); });
window.addEventListener('resize', () => { if (current === 'game') layoutMarkers(); if (current === 'library') moveInk(); });

/* ambient light: the frame on screen, shrunk to 64x36, lights the margins around the video and shows through the glass
   header and bottom deck (Pages puts a Riot loop under a veil; this is your own game). The blur and tone are baked into
   the small #amb canvas (128x72) on each draw and the browser only scales it up: no CSS filter over the game view, which
   cost a full-window blur pass on every update. No drawing while the window is hidden or another screen shows. */
const amb = $('#amb'), ambCtx = amb.getContext('2d');
const ambSrc = document.createElement('canvas'); ambSrc.width = 64; ambSrc.height = 36;
const ambSrcCtx = ambSrc.getContext('2d', {alpha: false});
let ambLast = 0, ambBlur = 0;
function ambPaint(){
  if (!ambBlur){ const w = amb.clientWidth; if (!w) return; ambBlur = CFG.ambient.blur * amb.width / w; }
  ambCtx.clearRect(0, 0, amb.width, amb.height);
  ambCtx.filter = `blur(${ambBlur.toFixed(2)}px) ${CFG.ambient.tone}`;
  ambCtx.drawImage(ambSrc, 0, 0, amb.width, amb.height);
  ambCtx.filter = 'none';
}
function ambReset(){ ambSrcCtx.globalAlpha = 1; ambSrcCtx.fillStyle = '#141518'; ambSrcCtx.fillRect(0, 0, ambSrc.width, ambSrc.height); ambPaint(); }
function ambient(mix){
  if (!CFG.ambient.on || !G || vid.readyState < 2 || document.hidden || current !== 'game') return;
  ambLast = performance.now();
  ambSrcCtx.globalAlpha = mix; try { ambSrcCtx.drawImage(vid, 0, 0, ambSrc.width, ambSrc.height); } catch (e){ return; /* not decodable yet */ }
  ambPaint();
  $('#s-game').classList.add('lit');
}
/* the blur is in canvas pixels: work it out again when the glow's size changes (window resize, drawer, back from another screen) */
new ResizeObserver(() => { const w = amb.clientWidth; if (!w) return; ambBlur = CFG.ambient.blur * amb.width / w; ambPaint(); }).observe(amb);
/* back on the game screen or the window shown again: catch up with the frame that is there now */
document.addEventListener('visibilitychange', () => { if (!document.hidden && current === 'game') ambient(vid.paused ? 1 : CFG.ambient.mix); });
/* draw when a new frame is actually on screen (after a seek, and while playing); older engines: seeked + the play clock */
const RVFC = 'requestVideoFrameCallback' in HTMLVideoElement.prototype;
let ambCb = 0;
function ambFrame(){
  if (vid.paused) ambient(1); else if (performance.now() - ambLast > CFG.ambient.everyMs) ambient(CFG.ambient.mix);
  ambCb = vid.requestVideoFrameCallback(ambFrame);
}
['seeked', 'loadeddata'].forEach(ev => vid.addEventListener(ev, () => ambient(1)));
if (RVFC) vid.addEventListener('loadeddata', () => { if (ambCb) vid.cancelVideoFrameCallback(ambCb); ambCb = vid.requestVideoFrameCallback(ambFrame); });

/* playback: the <video> is the clock */
let raf = 0;
function setPlaying(p){
  if (!G || !vid.src) return;
  if (p){ const r = vid.play(); if (r && r.catch) r.catch(err => toast('Could not play the video: ' + errText(err))); } else vid.pause();
}
function syncPlaying(){
  const p = !vid.paused && !vid.ended; st.playing = p;
  $('#player').classList.toggle('playing', p);
  $('#playIco').innerHTML = `<use href="#i-${p ? 'pause' : 'play'}"/>`; $('#playBtn').title = p ? 'Pause (Space)' : 'Play (Space)';
  cancelAnimationFrame(raf); if (p) raf = requestAnimationFrame(tick);
}
function tick(){
  st.t = vid.currentTime;
  if (!RVFC && performance.now() - ambLast > CFG.ambient.everyMs) ambient(CFG.ambient.mix);
  if (st.clipEnd && st.t >= st.clipEnd){ st.clipEnd = 0; vid.pause(); }
  render();
  if (!vid.paused) raf = requestAnimationFrame(tick);
}
['play', 'pause', 'ended'].forEach(ev => vid.addEventListener(ev, syncPlaying));
vid.addEventListener('seeked', () => { if (vid.paused){ st.t = vid.currentTime; render(); } });
vid.addEventListener('loadedmetadata', () => {
  if (isFinite(vid.duration) && vid.duration > 0 && Math.abs(vid.duration - LEN) > 0.5){
    LEN = vid.duration; view.v0 = 0; view.v1 = LEN; $('#tlen').textContent = '/ ' + fmt(LEN); layoutMarkers();
  }
  if (st.t) try { vid.currentTime = st.t; } catch (e){ /* ignore */ }
  setupAudio(); render();
});
vid.addEventListener('error', () => { if (G) toast(`Could not open the video ${G.info.video || ''}.`, 5000); });
$('#playBtn').onclick = () => setPlaying(vid.paused);
$('#player').onclick = () => setPlaying(vid.paused);
$('#player').ondblclick = () => toggleFs();
$('#prevEv').onclick = () => { const e = [...visibleEvents()].reverse().find(x => x.s < st.t - 1.5); if (e) pickEvent(e.id); };
$('#nextEv').onclick = () => { const e = visibleEvents().find(x => x.s > st.t + 0.5); if (e) pickEvent(e.id); };
$('#speed').onclick = () => { const s = [1, 1.5, 2, 0.5, 0.25]; st.speed = s[(s.indexOf(st.speed) + 1) % s.length]; vid.playbackRate = st.speed; $('#speed').textContent = st.speed + '×'; };
function applyVolume(){ const v = +$('#vol').value; vid.volume = v / 100; vid.muted = v === 0; $('#vol').style.setProperty('--v', v + '%'); $('#volBtn').innerHTML = svg(v ? 'i-vol' : 'i-mute'); }
$('#vol').addEventListener('input', applyVolume);
$('#volBtn').onclick = () => { const v = $('#vol'); const m = +v.value > 0; v.dataset.last = m ? v.value : (v.dataset.last || 80); v.value = m ? 0 : v.dataset.last; applyVolume(); };
function toggleFs(){ if (document.fullscreenElement) document.exitFullscreen(); else $('#player').requestFullscreen().catch(() => {}); }
$('#fsBtn').onclick = toggleFs;

/* ArenaSweats overlay: ArenaSweats Desktop's OBS overlay page in an iframe over the video, fed the saved state for the
   playback position. Shown only for games recorded with overlay.jsonl (entry.overlay); the choice is remembered. */
const OV = {on: localStorage.getItem(CFG.overlay.key) === '1', frame: null, timer: 0, warned: false};
const hasOverlay = () => !!(G && G.en.overlay === true);
function setOverlay(on){
  OV.on = on;
  try { localStorage.setItem(CFG.overlay.key, on ? '1' : '0'); } catch (e){ /* private mode */ }
  syncOverlay(true);
}
/* fresh: load the page again (toggle turned on, or another game) */
function syncOverlay(fresh){
  const avail = hasOverlay(), show = avail && OV.on, b = $('#ovlBtn');
  b.hidden = !avail;
  b.setAttribute('aria-checked', show);
  b.title = show ? 'Hide the ArenaSweats overlay' : 'Show the ArenaSweats overlay as it was in this game';
  $('#player').classList.toggle('ovl-on', show);   /* the round chip would cover the overlay's player card */
  /* the page polls 10 times a second, so it is only loaded while the game view shows */
  const live = show && current === 'game';
  if (!live || fresh){ if (OV.frame){ OV.frame.remove(); OV.frame = null; } }
  if (live && !OV.frame){
    const f = OV.frame = document.createElement('iframe');
    f.className = 'p-ovl'; f.title = 'ArenaSweats overlay'; f.tabIndex = -1;
    f.setAttribute('aria-hidden', 'true'); f.setAttribute('scrolling', 'no');
    f.addEventListener('load', () => sendOverlayTime());
    vid.after(f);
    sendOverlayTime();
    f.src = CFG.overlay.url;
    placeOverlay();
  }
  overlayClock();
}
/* the page is laid out for 1920x1080: scale it onto the video's content rectangle (object-fit: contain letterboxing) */
function placeOverlay(){
  const f = OV.frame; if (!f) return;
  const r = pictureRect(); if (!r) return;
  f.style.transform = `translate(${r.x}px,${r.y}px) scale(${r.w / CFG.overlay.w},${r.h / CFG.overlay.h})`;
}
function pictureRect(){
  const W = vid.clientWidth, H = vid.clientHeight; if (!W || !H) return null;
  const vw = vid.videoWidth || 16, vh = vid.videoHeight || 9, k = Math.min(W / vw, H / vh), w = vw * k, h = vh * k;
  return {x: vid.offsetLeft + (W - w) / 2, y: vid.offsetTop + (H - h) / 2, w, h};
}
function sendOverlayTime(){
  if (!OV.frame || !G) return;
  invoke('overlay_time', {folder: G.id, t: vid.currentTime || 0}).catch(e => { if (!OV.warned){ OV.warned = true; console.warn('overlay_time:', errText(e)); } });
}
/* about every 200 ms while playing; seeked / pause / play send at once */
function overlayClock(){
  clearInterval(OV.timer); OV.timer = 0;
  if (OV.frame && !vid.paused) OV.timer = setInterval(sendOverlayTime, CFG.overlay.syncMs);
}
['seeked', 'pause', 'play'].forEach(ev => vid.addEventListener(ev, () => { sendOverlayTime(); overlayClock(); }));
vid.addEventListener('loadedmetadata', placeOverlay);
new ResizeObserver(placeOverlay).observe(vid);
document.addEventListener('fullscreenchange', () => requestAnimationFrame(placeOverlay));
$('#ovlBtn').onclick = () => setOverlay(!OV.on);

/* key presses: drawn on a canvas for each video frame as it is shown (requestVideoFrameCallback gives that frame's own
   time), so a key lights up on the exact frame. What is drawn depends only on the time: seeking and pausing just work. */
const KP = {on: localStorage.getItem(CFG.keys.key) !== '0', id: '', list: [], cv: null, cb: 0, clear: true};
function setKeys(on){
  KP.on = on;
  try { localStorage.setItem(CFG.keys.key, on ? '1' : '0'); } catch (e){ /* private mode */ }
  syncKeys();
}
async function syncKeys(){
  const avail = !!(G && G.en.keys), show = avail && KP.on, b = $('#keysBtn');
  b.hidden = !avail;
  b.setAttribute('aria-checked', show);
  b.title = (show ? 'Hide' : 'Show') + ' the keys you pressed (K)';
  const live = show && current === 'game';
  if (!live){
    if (KP.cv){ vid.cancelVideoFrameCallback(KP.cb); KP.cv.remove(); KP.cv = null; }
    return;
  }
  if (KP.id !== G.id){
    const id = KP.id = G.id; KP.list = [];
    try { const l = await invoke('key_presses', {folder: id}); if (KP.id === id) KP.list = l; }
    catch (e){ if (KP.id === id) KP.id = ''; console.warn('key_presses:', errText(e)); }
    await document.fonts.load(`900 ${CFG.keys.font}px "Big Shoulders Display"`).catch(() => {});
    return syncKeys();
  }
  if (!KP.cv){
    KP.cv = document.createElement('canvas'); KP.cv.className = 'p-keys'; KP.cv.setAttribute('aria-hidden', 'true');
    vid.after(KP.cv);
    const frame = (now, f) => { KP.cb = vid.requestVideoFrameCallback(frame); drawKeys(f.mediaTime); };
    KP.cb = vid.requestVideoFrameCallback(frame);
  }
  placeKeys();
}
function placeKeys(){
  const c = KP.cv; if (!c) return;
  const r = pictureRect(); if (!r) return;
  Object.assign(c.style, {left: r.x + 'px', top: r.y + 'px', width: r.w + 'px', height: r.h + 'px'});
  c.width = Math.round(r.w * devicePixelRatio); c.height = Math.round(r.h * devicePixelRatio);
  KP.clear = true;
  drawKeys(vid.currentTime || 0);
}
/* the keys to show at time t, newest first: {key, down, alpha, x, w} in 1920x1080 pixels */
function keysAt(list, t, width){
  const C = CFG.keys, out = [];
  let n = 0, hi = list.length, x = C.right;
  while (n < hi){ const m = (n + hi) >> 1; if (list[m].t <= t) n = m + 1; else hi = m; }
  for (let i = n - 1; i >= 0 && x > C.left; i--){
    const p = list[i], w = width(p.key), down = t < p.up, age = Math.min(1, (t - p.t) / C.slide);
    const fade = down ? 0 : Math.min(1, (t - p.up) / C.fade), at = x - w;
    /* it fades as it nears League's item bar, too */
    const alpha = (1 - fade * fade) * Math.min(1, Math.max(0, (at - C.left) / 24));
    if (alpha > 0) out.push({key: p.key, down, alpha, x: at, w});
    x -= (w + C.gap) * (1 - (1 - age) ** 3);
  }
  return out;
}
function drawKeys(t){
  const c = KP.cv; if (!c || !c.width) return;
  const g = c.getContext('2d'), k = c.width / 1920, now = keysAt(KP.list, t, keyWidth(g));
  if (!now.length && KP.clear) return;
  g.setTransform(1, 0, 0, 1, 0, 0);
  g.clearRect(0, 0, c.width, c.height);
  KP.clear = !now.length;
  for (const p of now.reverse()) drawKey(g, p, k, 0, CFG.keys.base * k);   /* the newest on top */
  g.globalAlpha = 1;
}
function keyWidth(g){
  g.font = `900 ${CFG.keys.font}px "Big Shoulders Display"`;
  return s => Math.max(46, Math.round(g.measureText(s).width) + 20);
}
/* one key; (x, y): where the row's foot is on the canvas, k: canvas pixels per pixel of a 1920x1080 picture */
function drawKey(g, p, k, x, y){
  const C = CFG.keys;
  g.setTransform(k, 0, -Math.tan(C.slant * Math.PI / 180) * k, k, x, y);   /* y goes up from the row's foot */
  g.font = `900 ${C.font}px "Big Shoulders Display"`; g.textAlign = 'center'; g.textBaseline = 'alphabetic';
  const box = (d, fill) => { g.fillStyle = fill; g.fillRect(p.x + d, -C.h + d, p.w - 2 * d, C.h - 2 * d); };
  g.globalAlpha = p.alpha;
  box(-1.5, 'rgba(8,8,10,.6)');
  if (p.down){ box(0, '#cb5044'); g.fillStyle = '#f3a598'; g.fillRect(p.x, -C.h, p.w, 2.5); }
  else { box(0, 'rgba(38,22,23,.9)'); g.strokeStyle = '#cb5044'; g.lineWidth = 3; g.strokeRect(p.x + 1.5, -C.h + 1.5, p.w - 3, C.h - 3); }
  g.fillStyle = '#fff';
  g.fillText(p.key, p.x + p.w / 2, -(C.h - g.measureText('H').actualBoundingBoxAscent) / 2);
}
/* the keys of a clip for the recorder to draw in (core/src/clip.rs): a picture of each key, held and let go, and where
   each one is in every frame. null when the switch is off or nothing was pressed */
function keyArt(from, to){
  if (!KP.on || !G || !G.en.keys || KP.id !== G.id || !vid.videoWidth) return null;
  const C = CFG.keys, fps = 60, k = vid.videoWidth / 1920, pad = 3, even = v => 2 * Math.floor(v / 2);
  const lean = Math.tan(C.slant * Math.PI / 180) * C.h, g = document.createElement('canvas').getContext('2d'), width = keyWidth(g);
  const x0 = even(C.left * k) - 2, y0 = even((C.base - C.h - pad) * k) - 2;
  const area = [x0, y0, even((C.right + lean + pad) * k) + 4 - x0, Math.min(even(vid.videoHeight), even((C.base + pad) * k) + 4) - y0];
  const first = Math.floor(from * fps + 1e-3), n = Math.ceil(to * fps) - first, sprites = [], index = new Map(), rows = [];
  for (let i = 0; i < n; i++) rows.push(keysAt(KP.list, (first + i) / fps, width).map(p => {
    const id = p.key + (p.down ? '|1' : '|0');
    if (!index.has(id)){
      const c = document.createElement('canvas'), d = c.getContext('2d');
      c.width = Math.ceil((p.w + lean + 2 * pad) * k); c.height = Math.ceil((C.h + 2 * pad) * k);
      drawKey(d, {...p, x: pad, alpha: 1}, k, 0, (C.h + pad) * k);
      const px = d.getImageData(0, 0, c.width, c.height).data; let s = '';
      for (let j = 0; j < px.length; j += 8192) s += String.fromCharCode(...px.subarray(j, j + 8192));
      index.set(id, sprites.length); sprites.push({w: c.width, h: c.height, rgba: btoa(s)});
    }
    return [index.get(id), (p.x - pad) * k - x0, (C.base - C.h - pad) * k - y0, +p.alpha.toFixed(3)];
  }));
  return sprites.length ? {area, sprites, first, fps, rows} : null;
}
vid.addEventListener('loadedmetadata', placeKeys);
new ResizeObserver(placeKeys).observe(vid);
$('#keysBtn').onclick = () => setKeys(!KP.on);

/* audio tracks: the MP4 carries Mix, Game, Desktop and Mic; one plays at a time (WebView2 AudioVideoTracks) */
function setupAudio(){
  const at = vid.audioTracks, names = ((G && G.info.tracks) || []).filter(n => !/^video$/i.test(n));
  const n = at ? at.length : 0;
  AUD = n ? Array.from({length: n}, (_, i) => ({i, name: names[i] || at[i].label || `Track ${i + 1}`})) : names.map((name, i) => ({i, name}));
  let pick = AUD.findIndex(a => a.name === st.track);
  if (pick < 0) pick = Math.max(0, AUD.findIndex(a => a.name === 'Mix'));
  applyTrack(pick);
}
function applyTrack(idx){
  const at = vid.audioTracks;
  if (at && at.length) for (let j = 0; j < at.length; j++) at[j].enabled = j === idx;
  if (AUD[idx]) st.track = AUD[idx].name;
  $('#audioLbl').textContent = st.track;
  renderAudioMenu();
}
function renderAudioMenu(){
  const ok = vid.audioTracks && vid.audioTracks.length;
  $('#audioMenu').innerHTML = `<p class="mh">Audio track</p>` + (AUD.length ? AUD.map(t => `<button role="menuitemradio" aria-checked="${t.name === st.track}" data-tr="${t.i}" ${ok ? '' : 'disabled'}>${svg('i-check')}<b>${esc(t.name)}</b><small>${esc(CFG.trackWhat[t.name] || '')}</small></button>`).join('') : '<p class="warn">No audio tracks found yet.</p>')
    + (AUD.length && !ok ? '<p class="warn">This window cannot switch tracks; it plays the first one (Mix).</p>' : '');
}
/* the bar's two menus (Markers, audio): one open at a time; popMenu(null) closes both */
function popMenu(which, open){
  [['audio', '#audioMenu', '#audioBtn'], ['mk', '#mkMenu', '#mkBtn']].forEach(([k, m, b]) => {
    const on = k === which ? (open == null ? !$(m).classList.contains('on') : open) : false;
    $(m).classList.toggle('on', on); $(b).setAttribute('aria-expanded', on);
  });
}
const audioMenu = open => popMenu('audio', open);
const anyMenuOpen = () => $('#mkMenu').classList.contains('on') || $('#audioMenu').classList.contains('on');
$('#audioBtn').onclick = e => { e.stopPropagation(); popMenu('audio'); };
$('#mkBtn').onclick = e => { e.stopPropagation(); popMenu('mk'); };
$('#audioMenu').onclick = e => { const b = e.target.closest('[data-tr]'); if (!b || b.disabled) return; applyTrack(+b.dataset.tr); audioMenu(false); };
document.addEventListener('click', e => { if (!e.target.closest('.popwrap')) popMenu(null); });

/* event drawer */
function setDrawer(open){ $('#s-game').classList.toggle('drawer-open', open); $('#drawerBtn').setAttribute('aria-expanded', open); if (open) setTimeout(markActive, 320); setTimeout(layoutMarkers, 340); }
$('#drawerBtn').onclick = () => setDrawer(!$('#s-game').classList.contains('drawer-open'));
$('#drawerX').onclick = () => setDrawer(false);

/* trim: controls only while trimming; Save clip cuts the stretch into the game's clips folder */
function setTrim(on, quiet){
  st.trimming = on; $('#s-game').classList.toggle('trimming', on); $('#trimBtn').setAttribute('aria-pressed', on); $('#trimbar').setAttribute('aria-hidden', !on);
  if (quiet) return;
  if (on){
    if (!(st.t >= st.inT && st.t <= st.outT)){ st.inT = Math.max(0, Math.round(st.t) - 10); st.outT = Math.min(LEN, Math.round(st.t) + 10); st.src = 'Custom'; }
    zoomToClip();
  } else setView(0, LEN);
}
$('#trimBtn').onclick = () => setTrim(!st.trimming);
$('#trimCancel').onclick = () => setTrim(false);
$('#setIn').onclick = () => { st.inT = Math.min(Math.round(st.t), st.outT - 1); st.src = 'Custom'; render(); };
$('#setOut').onclick = () => { st.outT = Math.max(Math.round(st.t), st.inT + 1); st.src = 'Custom'; render(); };
$('#playClip').onclick = () => { seek(st.inT); st.clipEnd = st.outT; setPlaying(true); };
$('#mkClip').onclick = async () => {
  if (!G) return;
  const b = $('#mkClip'), from = st.inT, to = st.outT;
  const name = `${G.champion || 'Clip'} ${fmt(from).replace(/:/g, '.')}-${fmt(to).replace(/:/g, '.')}`;
  b.disabled = true; toast('Saving the clip…', 60000);
  try {
    const keys = keyArt(from, to), c = await invoke('make_clip', {folder: G.id, from, to, name, keys});
    (G.en.clips = G.en.clips || []).push(c); renderClips();
    toast(`Clip saved: ${c.name} (${fmt(to - from)}, ${fmtBytes(c.size_bytes)}), in the game's clips folder.` + (keys && !c.keys ? ' The keys could not be drawn into it on this PC.' : ''), 4500);
    setTrim(false);
  } catch (e){ toast('Could not save the clip: ' + errText(e), 5000); }
  finally { b.disabled = false; }
};
['#tin', '#tout'].forEach(s => $(s).addEventListener('change', e => {
  const v = /^\d+(:\d{1,2}){1,2}$/.test(e.target.value.trim()) ? toS(e.target.value) : null;
  if (v != null){ if (s === '#tin') st.inT = Math.min(v, st.outT - 1); else st.outT = Math.max(v, st.inT + 1); st.src = 'Custom'; }
  render();
}));
async function showInFolder(path){ try { await invoke('show_in_folder', {path}); } catch (e){ toast('Could not open the folder: ' + errText(e)); } }
$('#showfolder').onclick = () => { if (G) showInFolder(videoPath(G.en)); };
$('#gfav').onclick = () => { if (G) setFav(G, !G.favorite); };
$('#gdel').onclick = () => { if (G) deleteGame(G.id); };

/* =====================================================================================================
   RECORDING: live status from the recorder
   ===================================================================================================== */
const NSEG = 36, TRACKS = ['Mix', 'Game', 'Desktop', 'Mic'], hold = [0, 0, 0, 0];
const STATE_TXT = {idle: 'Waiting for League', waiting: 'Match loading', recording: 'Recording', saving: 'Saving the game'};
const meterPos = v => v <= 0 ? 0 : Math.max(0, Math.min(1, 1 + 20 * Math.log10(v) / CFG.meterDb));
function trackOn(i){ const s = S.settings; return !s || i === 0 || [null, s.game, s.desktop, s.mic][i] !== false; }
function renderRec(){
  const s = S.status, set = S.settings || {}, rec = s.state === 'recording', live = rec || s.state === 'saving';
  $('#recState').className = 'rec-state ' + s.state;
  $('#recState .dot').classList.toggle('pulse', rec);
  $('#recStateTxt').textContent = STATE_TXT[s.state] || s.state;
  drawTimer();
  $('#timer').classList.toggle('dim', !live);
  $('#recUnder').innerHTML = live
    ? `<span class="chip ${s.mode === 'Arena' ? 'arena' : ''}">${esc(s.mode || 'League')}</span>${s.champion ? teamHTML([s.champion]) + `<b>${esc(s.champion)}</b>` : ''}<span class="dmd"></span>K/D/A ${kdaHTML(s.kda)}`
    : esc(s.state === 'waiting' ? 'League is loading a match. Recording starts with the game.' : 'newrecord records by itself when a League match starts.');
  const arena = s.mode === 'Arena' || s.rounds > 0;
  $('#recBigLab').textContent = arena || !live ? 'Round' : 'K / D / A';
  $('#recRound').textContent = !live ? '–' : arena ? (s.rounds || '–') : s.kda.join('/');
  $('#recReady').textContent = live ? `${fmtBytes(s.bytes)} so far` : '';
  $('#recErr').innerHTML = s.error ? `<div class="rec-err">${esc(s.error)}</div>` : '';
  $('#hkBm').innerHTML = kbd(set.bookmark_key); $('#hkHud').innerHTML = kbd(set.hud_key);
  $('#trkCount').textContent = live ? `${TRACKS.filter((_, i) => trackOn(i)).length} tracks, live` : `${TRACKS.filter((_, i) => trackOn(i)).length} tracks`;
  if (!$('#meters').children.length) $('#meters').innerHTML = TRACKS.map((t, i) => `<div class="atrack" data-t="${i}"><span class="nm">${t}</span><div class="meter" data-m="${i}">${'<i></i>'.repeat(NSEG)}</div><span class="wh"></span></div>`).join('');
  TRACKS.forEach((t, i) => { const row = $(`.atrack[data-t="${i}"]`); row.style.opacity = trackOn(i) ? '' : '.4'; row.querySelector('.wh').textContent = trackOn(i) ? CFG.trackWhat[t] : 'Off in Settings'; });
  meters();
  $('#videoKv').innerHTML = `<div><dt>Encoder</dt><dd>${{h264: 'H.264<small>AVC</small>', hevc: 'HEVC<small>H.265</small>', av1: 'AV1'}[codecOf(set)]}</dd></div><div><dt>Bitrate</dt><dd>${set.bitrate_mbps || '–'}<small>Mbps</small></dd></div>
    <div><dt>Cursor</dt><dd>${set.cursor ? 'Shown' : 'Hidden'}</dd></div><div><dt>Replay HUD</dt><dd>${set.hud_seconds || '–'}<small>s back</small></dd></div>`;
  const used = S.storage.used_bytes, quota = S.storage.quota_bytes || 1, pct = Math.round(used / quota * 100);
  $('#qPct').textContent = `${pct}% used`;
  $('#qBig').innerHTML = `${bytesParts(used)[0]}<small>${used >= GIB ? '' : 'MB '}/ ${(quota / GIB).toFixed(0)} GB</small>`;
  $('#qBar').style.width = Math.min(100, pct) + '%';
  $('#qRule').textContent = 'Over the limit, the oldest games that are not favourites move to Recently deleted.';
  $('#qLines').innerHTML = `${live ? `<div><span>This game so far</span><span>${fmtBytes(s.bytes)}</span></div>` : ''}<div><span>Folder</span><span class="mono">${esc(live && s.folder ? s.folder : set.root || '')}</span></div><div><span>Recently deleted</span><span>${S.storage.deleted.length}</span></div>`;
  const g = s.last_saved && S.games.find(x => x.id === s.last_saved);
  $('#lastSaved').innerHTML = g
    ? `<div class="saved"><span class="caps">${esc(g.mode)} · ${esc(g.time)}</span><b>${esc(g.champion)}</b>${teamHTML(teamOf(g))}<div class="lines"><div><span>Length</span><span>${fmt(g.len)}</span></div><div><span>K/D/A</span><span>${g.kda.join('/')}</span></div><div><span>Size</span><span>${fmtBytes(g.bytes)}</span></div></div><button class="btn" data-open="${esc(g.id)}">${svg('i-play', 'i f')}Open replay</button></div>`
    : s.last_saved ? `<p class="note mono">${esc(s.last_saved)}</p>` : '<p class="note">Nothing saved since newrecord started.</p>';
  $('#hotkeys').innerHTML = [['Replay HUD (last ' + (set.hud_seconds || 60) + ' s)', set.hud_key], ['Bookmark this moment', set.bookmark_key], ['Play / pause a replay', 'Space'], ['Previous / next event', ', .'], ['Trim a clip', 'T'], ['Show / hide key presses', 'K']]
    .map(([k, v]) => `<div class="hk"><span>${esc(k)}</span><span class="kbd">${v === ', .' ? '<b>,</b><b>.</b>' : kbd(v)}</span></div>`).join('');
}
$('#lastSaved').addEventListener('click', e => { const b = e.target.closest('[data-open]'); if (b) openGame(b.dataset.open); });
function drawTimer(){
  const s = S.status, t = Math.max(0, Math.floor(s.state === 'idle' ? 0 : s.elapsed || 0));
  const h = Math.floor(t / 3600), m = String(Math.floor(t / 60) % 60).padStart(2, '0'), sec = String(t % 60).padStart(2, '0');
  const txt = (h ? h + ':' : '') + m + ':' + sec;
  const html = [...txt].map(c => `<span class="${c === ':' ? 'c' : ''}">${c}</span>`).join('');
  if ($('#timer').innerHTML !== html) $('#timer').innerHTML = html;
}
function meters(){
  if (current !== 'recording') return;
  const live = S.status.state === 'recording';
  TRACKS.forEach((_, i) => {
    const v = live && trackOn(i) ? meterPos(+S.status.peaks[i] || 0) : 0;
    hold[i] = Math.max(v, hold[i] - 0.03);
    const on = Math.round(v * NSEG), pk = Math.min(NSEG - 1, Math.round(hold[i] * NSEG));
    $$(`[data-m="${i}"] i`).forEach((c, j) => { const cls = j < on ? (j >= NSEG * 0.86 ? 'hot' : 'on') : (j === pk && hold[i] > 0.02 ? 'pk' : ''); if (c.className !== cls) c.className = cls; });
  });
}
$('#recBm').onclick = async () => {
  if (S.status.state !== 'recording') return toast('Bookmarks work while a game is recording.');
  try { await invoke('bookmark', {}); toast(`Bookmark added at ${fmt(S.status.elapsed)}.`); } catch (e){ toast('Could not add a bookmark: ' + errText(e)); }
};
$('#recHud').onclick = async () => { try { await invoke('toggle_hud', {}); } catch (e){ toast('Could not open the replay HUD: ' + errText(e)); } };

/* rail badge, live tile; a finished save refreshes the library */
function applyStatus(s){
  const was = S.status.state || 'idle';
  S.status = Object.assign({}, S.status, s, {kda: s.kda || [0, 0, 0], peaks: s.peaks || [0, 0, 0, 0]});
  const st2 = S.status.state || 'idle', rec = st2 === 'recording';
  document.body.dataset.rec = st2;
  $('#recBadge').hidden = !rec;
  if (was !== st2 && S.loaded) renderLib();
  else if (rec){
    $$('.js-elapsed').forEach(x => x.textContent = fmt(S.status.elapsed));
    $$('.js-round').forEach(x => x.textContent = S.status.rounds ? 'Round ' + S.status.rounds : 'Recording');
    $$('.js-kda').forEach(x => x.innerHTML = kdaHTML(S.status.kda));
    $$('.js-bytes').forEach(x => x.innerHTML = sizeHTML(S.status.bytes));
  }
  if (S.lastSaved === undefined) S.lastSaved = S.status.last_saved || null;
  else if ((S.status.last_saved || null) !== S.lastSaved){
    S.lastSaved = S.status.last_saved || null;
    if (S.lastSaved) loadLibrary().then(() => { const g = S.games.find(x => x.id === S.lastSaved); toast(g ? `Saved: ${g.champion}, ${g.mode}. It's in your library.` : 'Game saved to your library.'); });
  }
  if (current === 'recording') renderRec();
}
let pollT = 0;
document.addEventListener('visibilitychange', () => { if (!document.hidden) schedulePoll(0); });
async function poll(){
  try { applyStatus(await invoke('status')); } catch (e){ /* the window outlives a recorder restart; try again */ }
  schedulePoll();
}
function schedulePoll(ms){
  clearTimeout(pollT);
  if (document.hidden) return;   /* minimised: nothing shows; visibilitychange polls again */
  if (ms === 0) return void (pollT = setTimeout(poll, 0));
  pollT = setTimeout(poll, current === 'recording' && S.status.state === 'recording' ? CFG.pollRecMs : CFG.pollMs);
}

/* =====================================================================================================
   SETTINGS
   ===================================================================================================== */
const SET_NUM = ['quota_gb', 'keep_days', 'hud_seconds', 'bitrate_mbps'], SET_TXT = ['root', 'hud_key', 'bookmark_key'], SET_BOOL = ['mic', 'game', 'desktop', 'cursor', 'key_presses', 'autostart'];
const CODECS = {h264: 'H.264', hevc: 'HEVC', av1: 'AV1'};
/* not chosen yet: the app records AV1 where the GPU has it, else H.264 */
const codecOf = s => (s && CODECS[s.codec]) ? s.codec : (s && s.hevc ? 'hevc' : (S.info && S.info.codecs.includes('av1') ? 'av1' : 'h264'));
/* Which formats this GPU records (app_info); until it answers, all are offered. */
const canCodec = c => !S.info || !S.info.codecs.length || S.info.codecs.includes(c);
function setCodec(c){
  $$('#codecSeg button').forEach(b => b.setAttribute('aria-pressed', b.dataset.codec === c));
  $('#codecNote').textContent = {h264: 'Plays everywhere: phones, Discord, any editor. The biggest files.',
    hevc: 'Smaller files at the same quality. Some phones and editors can\'t play it.',
    av1: 'About 40% smaller than H.264 at the same quality. Plays in browsers and Discord.'}[c]
    + (S.info && S.info.av1_needs_extension ? ' AV1 needs Microsoft\'s free AV1 Video Extension (Microsoft Store).' : S.info && S.info.codecs.length && !canCodec('av1') ? ' AV1 needs an RTX 40, RX 7000, Intel Arc or newer.' : '');
}
$$('#codecSeg button').forEach(b => b.addEventListener('click', () => { setCodec(b.dataset.codec); $('#setNote').textContent = 'Not saved yet.'; }));
/* A newer version: a line above the games ("Later" hides it for that version) and one in Settings, each
   with a button that updates in one go: newrecord closes, installs it and opens again. */
async function loadUpdate(){
  let v; try { v = await invoke('update_check'); } catch (e){ return; }
  if (!v) return;
  const later = 'newrecord.later', bar = $('#upd'), about = $('#aboutUpd'), btns = [$('#updGo'), about.querySelector('button')];
  const say = h => { $('#updText').innerHTML = h; about.querySelector('span').innerHTML = h; };
  const go = async () => {
    btns.forEach(b => { b.disabled = true; }); $('#updNo').hidden = true;
    say(`<b>Updating to ${esc(v)}\u2026</b> newrecord closes and opens again by itself.`);
    try { await invoke('update_app'); }
    catch (e){
      say(`<b>newrecord didn't update.</b> ${esc(String(e && e.message || e))}`);
      btns.forEach(b => { b.disabled = false; }); $('#updNo').hidden = false;
      /* a game is on: the same button again; anything else: the normal download */
      if (!/game is on/.test(String(e))) btns.forEach(b => { b.textContent = 'Download it'; b.onclick = () => invoke('open_update').catch(() => toast('Could not open your browser.', 5000)); });
    }
  };
  say(`<b>newrecord ${esc(v)} is out.</b> You have ${esc(S.info ? S.info.version : 'an older version')}.`);
  bar.hidden = localStorage.getItem(later) === v; about.hidden = false;
  btns.forEach(b => { b.onclick = go; });
  $('#updNo').onclick = () => { localStorage.setItem(later, v); bar.hidden = true; };
}
async function loadInfo(){
  try { S.info = await invoke('app_info'); } catch (e){ return; }
  const i = S.info, bad = !i.codecs.length;
  $('#aboutVer').textContent = 'newrecord ' + i.version;
  $('#aboutGpu').textContent = i.gpu ? `Graphics card: ${i.gpu}${bad ? '' : ' · records ' + i.codecs.map(c => CODECS[c]).join(', ')}` : '';
  $$('.gpu-warn').forEach(w => {
    w.hidden = !bad;
    w.innerHTML = bad ? `<b>newrecord can't record on this PC.</b> It needs an NVIDIA (GTX 900 or newer), AMD or Intel graphics card with an up-to-date driver${i.gpu ? `. Found: ${esc(i.gpu)}` : ''}.` : '';
  });
  $$('#codecSeg button').forEach(b => { b.disabled = !canCodec(b.dataset.codec); b.title = b.disabled ? `Your graphics card can't record ${CODECS[b.dataset.codec]}` : ''; });
  if (S.settings) setCodec(codecOf(S.settings));
}
function fillSettings(){
  const s = S.settings || {}, f = $('#setForm');
  SET_TXT.concat(SET_NUM).forEach(k => { f.elements[k].value = s[k] == null ? '' : s[k]; });
  SET_BOOL.forEach(k => $(`.switch[data-k="${k}"]`).setAttribute('aria-checked', !!s[k]));
  setCodec(codecOf(s));
  $('#setNote').textContent = '';
}
$$('#setForm .switch').forEach(b => b.addEventListener('click', () => { b.setAttribute('aria-checked', b.getAttribute('aria-checked') !== 'true'); $('#setNote').textContent = 'Not saved yet.'; }));
$('#setForm').addEventListener('input', () => { $('#setNote').textContent = 'Not saved yet.'; });
$('#setRevert').onclick = fillSettings;
$('#setForm').addEventListener('submit', async e => {
  e.preventDefault();
  const f = $('#setForm'), next = Object.assign({}, S.settings || {});
  for (const k of SET_TXT) next[k] = f.elements[k].value.trim();
  for (const k of SET_NUM){ const v = parseInt(f.elements[k].value, 10); if (!(v >= 0)){ f.elements[k].focus(); return toast('Please enter a whole number.'); } next[k] = v; }
  for (const k of SET_BOOL) next[k] = $(`.switch[data-k="${k}"]`).getAttribute('aria-checked') === 'true';
  const on = $('#codecSeg button[aria-pressed="true"]');
  next.codec = on ? on.dataset.codec : 'h264';
  next.hevc = next.codec === 'hevc';
  if (!next.root) return toast('Please choose a library folder.');
  try {
    await invoke('save_settings', {settings: next});
    S.settings = next; fillSettings();
    $('#setNote').textContent = 'Saved. Recording settings apply from the next game; hotkeys after a restart.';
    toast('Settings saved.');
    loadLibrary();
  } catch (err){ toast('Could not save the settings: ' + errText(err), 5000); }
});
async function loadSettings(){
  try { S.settings = await invoke('get_settings'); } catch (e){ S.settings = null; }
  fillSettings();
}

/* =====================================================================================================
   keyboard
   ===================================================================================================== */
document.addEventListener('keydown', e => {
  if (current !== 'game' || !G || /INPUT|SELECT|TEXTAREA/.test(e.target.tagName) || e.ctrlKey || e.altKey || e.metaKey) return;
  const k = e.key.toLowerCase();
  if (e.key === ' '){ e.preventDefault(); setPlaying(vid.paused); }
  else if (e.key === 'ArrowLeft'){ e.preventDefault(); seek(st.t - 5); }
  else if (e.key === 'ArrowRight'){ e.preventDefault(); seek(st.t + 5); }
  else if (e.key === ',') $('#prevEv').click();
  else if (e.key === '.') $('#nextEv').click();
  else if (k === 'e') $('#drawerBtn').click();
  else if (k === 't') setTrim(!st.trimming);
  else if (k === 'f') toggleFs();
  else if (k === 'k' && !$('#keysBtn').hidden) setKeys(!KP.on);
  else if (/^[1-9]$/.test(e.key) && MK_KEYS[+e.key - 1]){ const t = MK_KEYS[+e.key - 1]; setShow(t, !st.show[t]); }
  else if (k === 'm') popMenu('mk');
  else if (e.key === 'Escape'){ if (anyMenuOpen()) popMenu(null); else if (st.trimming) setTrim(false); else setDrawer(false); }
  else if (k === 'i' && st.trimming) $('#setIn').click();
  else if (k === 'o' && st.trimming) $('#setOut').click();
});

/* =====================================================================================================
   init
   ===================================================================================================== */
$('#s-game').classList.add('none');
go('library');
(async () => {
  await loadSettings();
  await loadLibrary();
  poll();
  await loadInfo();
  loadUpdate();
})();
document.fonts && document.fonts.ready.then(() => { moveInk(); if (G) layoutMarkers(); });
