"use strict";
const $ = (id) => document.getElementById(id);

/* ---------- storage helpers (browser only) ---------- */

const TOKEN_KEY = "vb_token";
const POS_KEY = "vb_pos";      // { videoId: { t: seconds, d: duration, u: updatedAtMs } }
const LIST_KEY = "vb_list";    // [videoId]
const PREFS_KEY = "vb_prefs";  // { speed, sort, view }
const POS_TTL_MS = 24 * 60 * 60 * 1000; // resume points are forgotten after a day
const SPEEDS = [0.5, 0.75, 1, 1.25, 1.5, 1.75, 2];

function readJson(key, fallback) {
  try { return JSON.parse(localStorage.getItem(key)) ?? fallback; } catch { return fallback; }
}
function writeJson(key, value) {
  try { localStorage.setItem(key, JSON.stringify(value)); } catch { /* storage full or blocked */ }
}

function loadPositions() {
  const all = readJson(POS_KEY, {});
  const now = Date.now();
  let changed = false;
  for (const id of Object.keys(all)) {
    if (!all[id] || now - all[id].u > POS_TTL_MS) { delete all[id]; changed = true; }
  }
  if (changed) writeJson(POS_KEY, all);
  return all;
}

function savePosition(id, t, d) {
  const all = loadPositions();
  // Near the start or the end means "not in progress".
  if (!(t > 5) || (d > 0 && d - t < 15)) delete all[id];
  else all[id] = { t, d, u: Date.now() };
  writeJson(POS_KEY, all);
}

let prefs = Object.assign({ speed: 1, sort: "new", view: "grid" }, readJson(PREFS_KEY, {}));
const savePrefs = () => writeJson(PREFS_KEY, prefs);

let myList = new Set(readJson(LIST_KEY, []));
const saveList = () => writeJson(LIST_KEY, [...myList]);

/* ---------- state ---------- */

let token = localStorage.getItem(TOKEN_KEY);
let isAdmin = false;
let videos = [];
let filter = "all";
let query = "";
let hls = null;
let pollTimer = null;
let uploadKind = "url";
let playing = null;

/* ---------- rpc + small helpers ---------- */

async function rpc(method, params = {}) {
  const headers = { "content-type": "application/json" };
  if (token) headers.authorization = "Bearer " + token;
  const res = await fetch("rpc", {
    method: "POST",
    headers,
    body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
  });
  const data = await res.json();
  if (data.error) {
    const e = new Error(data.error.message);
    e.code = data.error.code;
    throw e;
  }
  return data.result;
}

function el(tag, props = {}, ...kids) {
  const n = document.createElement(tag);
  Object.assign(n, props);
  for (const k of kids) n.append(k);
  return n;
}

function fmtDuration(s) {
  s = Math.round(s);
  const h = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60), sec = s % 60;
  const p = (x) => String(x).padStart(2, "0");
  return h ? `${h}:${p(m)}:${p(sec)}` : `${m}:${p(sec)}`;
}

function fmtBytes(n) {
  const u = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  while (n >= 1024 && i < u.length - 1) { n /= 1024; i++; }
  return (i ? n.toFixed(1) : n) + " " + u[i];
}

function fmtDate(ts) {
  return new Date(ts * 1000).toLocaleDateString(undefined, { year: "numeric", month: "short", day: "numeric" });
}

/* ---------- library ---------- */

async function loadVideos() {
  videos = await rpc("videos.list");
  // Forget list entries for videos that were deleted.
  const ids = new Set(videos.map((v) => v.id));
  const before = myList.size;
  myList = new Set([...myList].filter((id) => ids.has(id)));
  if (myList.size !== before) saveList();
  render();
}

function sortedVideos(list) {
  const by = {
    new: (a, b) => b.created_at - a.created_at,
    old: (a, b) => a.created_at - b.created_at,
    title: (a, b) => a.title.localeCompare(b.title, undefined, { sensitivity: "base", numeric: true }),
    long: (a, b) => b.duration_secs - a.duration_secs,
  };
  return [...list].sort(by[prefs.sort] || by.new);
}

function makeCard(v, positions) {
  const thumb = el("div", { className: "thumb" }, el("span", { className: "dur", textContent: fmtDuration(v.duration_secs) }));
  if (v.has_thumb) thumb.style.backgroundImage = `url(media/${v.id}/thumb.jpg)`;
  const pos = positions[v.id];
  if (pos && pos.d > 0) {
    const pct = Math.min(100, Math.round((pos.t / pos.d) * 100));
    thumb.append(el("div", { className: "resume" }, el("div", { style: `width:${pct}%` })));
  }
  const star = el("button", {
    className: "star" + (myList.has(v.id) ? " on" : ""),
    textContent: myList.has(v.id) ? "★" : "☆",
    title: myList.has(v.id) ? "Remove from My List" : "Add to My List",
    type: "button",
  });
  star.setAttribute("aria-label", star.title);
  star.onclick = (e) => { e.stopPropagation(); toggleList(v.id); };
  const card = el("div", { className: "card", tabIndex: 0 }, thumb,
    el("div", { className: "meta" },
      el("div", { className: "t", textContent: v.title, title: v.title }),
      el("div", { className: "s", textContent: `${fmtDate(v.created_at)} · ${fmtBytes(v.size_bytes)}` })),
    star);
  card.onclick = () => openPlayer(v.id);
  card.onkeydown = (e) => { if (e.key === "Enter" && e.target === card) openPlayer(v.id); };
  return card;
}

function render() {
  const positions = loadPositions();
  const q = query.trim().toLowerCase();

  // Continue watching: only on the unfiltered home view.
  const showContinue = filter === "all" && !q;
  const cont = showContinue
    ? videos.filter((v) => positions[v.id]).sort((a, b) => positions[b.id].u - positions[a.id].u).slice(0, 10)
    : [];
  $("continue").classList.toggle("hidden", cont.length === 0);
  $("continue-row").replaceChildren(...cont.map((v) => makeCard(v, positions)));

  let shown = videos;
  if (filter === "list") shown = shown.filter((v) => myList.has(v.id));
  if (q) shown = shown.filter((v) => v.title.toLowerCase().includes(q));
  shown = sortedVideos(shown);

  const grid = $("grid");
  grid.classList.toggle("list", prefs.view === "list");
  grid.replaceChildren(...shown.map((v) => makeCard(v, positions)));

  const empty = $("empty");
  empty.classList.toggle("hidden", shown.length > 0);
  if (!shown.length) {
    empty.textContent = q ? "No videos match your search."
      : filter === "list" ? "Your list is empty. Tap ☆ on a video to add it."
      : "Nothing here yet.";
  }
  $("sort").value = prefs.sort;
  $("view-grid").classList.toggle("active", prefs.view !== "list");
  $("view-list").classList.toggle("active", prefs.view === "list");
  document.querySelectorAll(".chip").forEach((c) => c.classList.toggle("active", c.dataset.filter === filter));
}

function toggleList(id) {
  if (myList.has(id)) myList.delete(id); else myList.add(id);
  saveList();
  render();
  if (playing) updateListButton();
}

$("search").oninput = (e) => { query = e.target.value; render(); };
$("sort").onchange = (e) => { prefs.sort = e.target.value; savePrefs(); render(); };
$("view-grid").onclick = () => { prefs.view = "grid"; savePrefs(); render(); };
$("view-list").onclick = () => { prefs.view = "list"; savePrefs(); render(); };
document.querySelectorAll(".chip").forEach((c) => { c.onclick = () => { filter = c.dataset.filter; render(); }; });

/* ---------- player ---------- */

const video = $("player");
let lastSaved = 0;

function updateListButton() {
  if (!playing) return;
  $("list-btn").textContent = myList.has(playing.id) ? "★ In My List" : "☆ Add to My List";
}

function fillSpeeds() {
  $("speed").replaceChildren(...SPEEDS.map((s) => el("option", { value: String(s), textContent: s === 1 ? "Normal" : s + "×" })));
}

function setSpeed(s) {
  s = Math.min(SPEEDS[SPEEDS.length - 1], Math.max(SPEEDS[0], s));
  prefs.speed = s;
  savePrefs();
  video.playbackRate = s;
  $("speed").value = String(s);
}

function stepSpeed(dir) {
  const i = SPEEDS.indexOf(prefs.speed);
  const next = SPEEDS[Math.min(SPEEDS.length - 1, Math.max(0, (i < 0 ? SPEEDS.indexOf(1) : i) + dir))];
  setSpeed(next);
}

$("speed").onchange = (e) => setSpeed(parseFloat(e.target.value));

function persistPosition() {
  if (!playing || !isFinite(video.duration) || video.duration <= 0) return;
  savePosition(playing.id, video.currentTime, video.duration);
  lastSaved = Date.now();
}

video.addEventListener("timeupdate", () => { if (Date.now() - lastSaved > 4000) persistPosition(); });
video.addEventListener("pause", persistPosition);
video.addEventListener("ended", () => { if (playing) { savePosition(playing.id, 0, 0); } });
window.addEventListener("pagehide", persistPosition);

/* subtitles */

function buildSubtitleTracks() {
  video.querySelectorAll("track").forEach((t) => t.remove());
  const subs = (playing && playing.subtitles) || [];
  for (const s of subs) {
    const t = el("track", { kind: "subtitles", label: s.label, src: `media/${playing.id}/subs/${s.id}.vtt` });
    if (/^[a-z]{2,3}$/i.test(s.lang)) t.srclang = s.lang.toLowerCase();
    video.append(t);
  }
  const sel = $("subs");
  sel.replaceChildren(el("option", { value: "-1", textContent: "Off" }),
    ...subs.map((s, i) => el("option", { value: String(i), textContent: s.label })));
  $("subs-wrap").classList.toggle("hidden", subs.length === 0);
  applySubtitle(-1);
}

function applySubtitle(index) {
  const tracks = [...video.textTracks];
  tracks.forEach((t, i) => { t.mode = i === index ? "showing" : "disabled"; });
  $("subs").value = String(index);
}

$("subs").onchange = (e) => applySubtitle(parseInt(e.target.value, 10));
video.textTracks.addEventListener("change", () => {
  const i = [...video.textTracks].findIndex((t) => t.mode === "showing");
  if ($("subs").value !== String(i)) $("subs").value = String(i);
});

function cycleSubtitle() {
  const n = video.textTracks.length;
  if (!n) return;
  const cur = [...video.textTracks].findIndex((t) => t.mode === "showing");
  applySubtitle(cur + 1 >= n ? -1 : cur + 1);
}

/* audio tracks */

function setupAudioTracks() {
  const wrap = $("audio-wrap"), sel = $("audio");
  sel.replaceChildren();
  wrap.classList.add("hidden");
  if (hls) {
    const fill = () => {
      const tracks = hls.audioTracks || [];
      if (tracks.length < 2) return;
      sel.replaceChildren(...tracks.map((t, i) => el("option", { value: String(i), textContent: t.name || t.lang || "Track " + (i + 1) })));
      sel.value = String(hls.audioTrack);
      wrap.classList.remove("hidden");
    };
    hls.on(Hls.Events.AUDIO_TRACKS_UPDATED, fill);
    hls.on(Hls.Events.AUDIO_TRACK_SWITCHED, (_, d) => { sel.value = String(d.id); });
    sel.onchange = () => { hls.audioTrack = parseInt(sel.value, 10); };
  } else if (video.audioTracks && video.audioTracks.length > 1) { // Safari native HLS
    const tracks = [...video.audioTracks];
    sel.replaceChildren(...tracks.map((t, i) => el("option", { value: String(i), textContent: t.label || t.language || "Track " + (i + 1) })));
    sel.value = String(tracks.findIndex((t) => t.enabled));
    wrap.classList.remove("hidden");
    sel.onchange = () => { tracks.forEach((t, i) => { t.enabled = i === parseInt(sel.value, 10); }); };
  }
}

/* open / close */

function openPlayer(id) {
  const v = videos.find((x) => x.id === id);
  if (!v) return;
  if (playing) teardownPlayer();
  playing = v;
  $("player-title").textContent = v.title;
  $("delete-btn").classList.toggle("hidden", !isAdmin);
  $("sub-btn").classList.toggle("hidden", !isAdmin);
  updateListButton();
  $("player-modal").classList.remove("hidden");
  $("speed").value = String(prefs.speed);
  buildSubtitleTracks();

  const saved = loadPositions()[v.id];
  const start = saved ? saved.t : 0;
  const note = $("resume-note");
  note.classList.toggle("hidden", !start);
  if (start) $("resume-text").textContent = "Resumed at " + fmtDuration(start);

  const src = `media/${v.id}/master.m3u8`;
  const onReady = () => {
    video.playbackRate = prefs.speed;
    video.play().catch(() => {});
  };
  if (window.Hls && Hls.isSupported()) {
    hls = new Hls({ maxBufferLength: 60, capLevelToPlayerSize: true, startPosition: start || -1 });
    hls.loadSource(src);
    hls.attachMedia(video);
    setupAudioTracks();
    hls.on(Hls.Events.MANIFEST_PARSED, onReady);
  } else {
    video.src = src; // Safari plays HLS natively
    video.addEventListener("loadedmetadata", () => { if (start) video.currentTime = start; setupAudioTracks(); onReady(); }, { once: true });
  }
  history.replaceState(null, "", "#" + id);
}

function teardownPlayer() {
  persistPosition();
  video.pause();
  if (hls) { hls.destroy(); hls = null; }
  video.querySelectorAll("track").forEach((t) => t.remove());
  video.removeAttribute("src");
  video.load();
}

function closePlayer() {
  if (!playing) return;
  teardownPlayer();
  $("player-modal").classList.add("hidden");
  playing = null;
  history.replaceState(null, "", location.pathname);
  render(); // refresh "Continue watching" and progress bars
}

$("close-btn").onclick = closePlayer;
$("player-modal").onclick = (e) => { if (e.target === $("player-modal")) closePlayer(); };
$("list-btn").onclick = () => playing && toggleList(playing.id);
$("start-over").onclick = () => { video.currentTime = 0; $("resume-note").classList.add("hidden"); if (playing) savePosition(playing.id, 0, 0); };

$("delete-btn").onclick = async () => {
  if (!playing || !confirm(`Delete "${playing.title}"? This cannot be undone.`)) return;
  const id = playing.id;
  try {
    await rpc("videos.delete", { id });
    const all = loadPositions(); delete all[id]; writeJson(POS_KEY, all);
    closePlayer();
    await loadVideos();
    refreshStorage();
  } catch (e) { alert(e.message); }
};

/* keyboard shortcuts */

document.addEventListener("keydown", (e) => {
  if (!playing || e.ctrlKey || e.metaKey || e.altKey) return;
  if (e.key === "Escape") { if (!document.fullscreenElement && !document.querySelector("dialog[open]")) closePlayer(); return; }
  const tag = e.target.tagName;
  if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return;
  if (e.target.tagName === "BUTTON" && (e.key === " " || e.key === "Enter")) return; // let buttons click
  const seek = (d) => { video.currentTime = Math.max(0, Math.min(video.duration || 1e9, video.currentTime + d)); };
  const handled = {
    " ": () => (video.paused ? video.play() : video.pause()),
    k: () => (video.paused ? video.play() : video.pause()),
    f: () => (document.fullscreenElement ? document.exitFullscreen() : $("stage").requestFullscreen?.()),
    m: () => { video.muted = !video.muted; },
    j: () => seek(-10), l: () => seek(10),
    ArrowLeft: () => seek(-10), ArrowRight: () => seek(10),
    "<": () => stepSpeed(-1), ",": () => stepSpeed(-1),
    ">": () => stepSpeed(1), ".": () => stepSpeed(1),
    c: cycleSubtitle,
  }[e.key.length === 1 ? e.key.toLowerCase() : e.key];
  if (handled) { e.preventDefault(); handled(); }
});

/* ---------- subtitle manager (admin) ---------- */

function renderSubList() {
  const ul = $("sub-list");
  const subs = (playing && playing.subtitles) || [];
  if (!subs.length) { ul.replaceChildren(el("li", { className: "muted", textContent: "No subtitle tracks yet." })); return; }
  ul.replaceChildren(...subs.map((s) => {
    const rm = el("button", { type: "button", className: "ghost small", textContent: "Remove" });
    rm.onclick = async () => {
      try {
        await rpc("videos.remove_subtitle", { id: playing.id, sub_id: s.id });
        await refreshPlaying();
      } catch (e) { $("sub-msg").textContent = e.message; }
    };
    return el("li", {}, el("span", { textContent: s.label + (s.lang ? ` (${s.lang})` : "") }), rm);
  }));
}

async function refreshPlaying() {
  const id = playing.id;
  videos = await rpc("videos.list");
  const fresh = videos.find((v) => v.id === id);
  if (fresh) {
    playing = fresh;
    const wasOn = [...video.textTracks].findIndex((t) => t.mode === "showing");
    buildSubtitleTracks();
    if (wasOn >= 0 && wasOn < video.textTracks.length) applySubtitle(wasOn);
  }
  renderSubList();
}

$("sub-btn").onclick = () => { $("sub-msg").textContent = ""; renderSubList(); $("sub-dialog").showModal(); };
$("sub-close").onclick = () => $("sub-dialog").close();
$("sub-form").onsubmit = async (e) => {
  e.preventDefault();
  const msg = $("sub-msg");
  msg.textContent = "";
  const file = $("sub-file").files[0];
  const url = $("sub-url").value.trim();
  if (!file && !url) { msg.textContent = "Choose a file or paste a link."; return; }
  if (file && url) { msg.textContent = "Use either a file or a link, not both."; return; }
  if (file && file.size > 1024 * 1024) { msg.textContent = "File is too large (limit 1 MB)."; return; }
  const btn = e.submitter;
  btn.disabled = true;
  try {
    const params = { id: playing.id, label: $("sub-label").value.trim() || null, lang: $("sub-lang").value.trim() || null };
    if (file) params.content = await file.text(); else params.url = url;
    await rpc("videos.add_subtitle", params);
    $("sub-label").value = ""; $("sub-lang").value = ""; $("sub-file").value = ""; $("sub-url").value = "";
    await refreshPlaying();
  } catch (err) { msg.textContent = err.message; }
  btn.disabled = false;
};

/* ---------- admin ---------- */

function setAdmin(on) {
  isAdmin = on;
  $("login-btn").classList.toggle("hidden", on);
  $("logout-btn").classList.toggle("hidden", !on);
  $("admin-toggle").classList.toggle("hidden", !on);
  $("pw-btn").classList.toggle("hidden", !on);
  $("admin").classList.toggle("hidden", !on);
  if (on) { refreshStorage(); refreshJobs(); }
  else stopPolling();
}

async function checkAdmin() {
  if (!token) return setAdmin(false);
  try {
    const r = await rpc("auth.check");
    if (!r.admin) { token = null; localStorage.removeItem(TOKEN_KEY); }
    setAdmin(r.admin);
  } catch { setAdmin(false); }
}

$("login-btn").onclick = () => { $("login-msg").textContent = ""; $("login-dialog").showModal(); $("password").focus(); };
$("login-cancel").onclick = () => $("login-dialog").close();
$("login-form").onsubmit = async (e) => {
  e.preventDefault();
  try {
    const r = await rpc("auth.login", { password: $("password").value });
    token = r.token;
    localStorage.setItem(TOKEN_KEY, token);
    $("password").value = "";
    $("login-dialog").close();
    setAdmin(true);
  } catch (err) { $("login-msg").textContent = err.message; }
};
$("logout-btn").onclick = async () => {
  try { await rpc("auth.logout"); } catch { /* already signed out */ }
  token = null;
  localStorage.removeItem(TOKEN_KEY);
  setAdmin(false);
};
$("admin-toggle").onclick = () => $("admin").classList.toggle("hidden");

$("pw-btn").onclick = () => { $("pw-form").reset(); $("pw-msg").textContent = ""; $("pw-dialog").showModal(); $("pw-current").focus(); };
$("pw-cancel").onclick = () => $("pw-dialog").close();
$("pw-form").onsubmit = async (e) => {
  e.preventDefault();
  const msg = $("pw-msg");
  const next = $("pw-new").value;
  if (next !== $("pw-repeat").value) { msg.textContent = "The new passwords do not match."; return; }
  const btn = e.submitter;
  btn.disabled = true;
  try {
    await rpc("auth.change_password", { current: $("pw-current").value, new: next });
    $("pw-form").reset();
    $("pw-dialog").close();
    $("upload-msg").textContent = "Password changed.";
  } catch (err) { msg.textContent = err.message; }
  btn.disabled = false;
};

async function refreshStorage() {
  try {
    const s = await rpc("storage.status");
    const fill = $("space-fill");
    fill.style.width = (100 - s.free_percent).toFixed(1) + "%";
    fill.className = s.level === "ok" ? "" : s.level;
    $("space-text").textContent = `${fmtBytes(s.free)} free of ${fmtBytes(s.total)} · videos use ${fmtBytes(s.used_by_videos)}`;
    const w = $("space-warning");
    w.textContent = s.message || "";
    w.className = "banner" + (s.level === "critical" ? " critical" : "") + (s.message ? "" : " hidden");
  } catch (e) { if (e.code === -32001) checkAdmin(); }
}

document.querySelectorAll(".tab").forEach((t) => {
  t.onclick = () => {
    document.querySelectorAll(".tab").forEach((x) => x.classList.remove("active"));
    t.classList.add("active");
    uploadKind = t.dataset.kind;
    $("upload-url").placeholder = {
      url: "https://example.com/video.mp4",
      gdrive: "https://drive.google.com/file/d/…/view (anyone with the link)",
      torrent: "magnet:?xt=urn:btih:… or https://…/file.torrent",
    }[uploadKind];
  };
});

$("upload-form").onsubmit = async (e) => {
  e.preventDefault();
  const method = { url: "upload.from_url", gdrive: "upload.from_gdrive", torrent: "upload.from_torrent" }[uploadKind];
  const btn = e.submitter;
  btn.disabled = true;
  const msg = $("upload-msg");
  msg.textContent = "";
  try {
    const r = await rpc(method, { url: $("upload-url").value.trim(), title: $("upload-title").value.trim() || null });
    $("upload-url").value = "";
    $("upload-title").value = "";
    msg.textContent = r.warning || "Upload started.";
    refreshJobs();
  } catch (err) { msg.textContent = err.message; }
  btn.disabled = false;
};

$("clear-jobs").onclick = async () => { try { await rpc("jobs.clear_finished"); refreshJobs(); } catch { /* ignore */ } };

const STATE_LABEL = { queued: "Queued", downloading: "Downloading", processing: "Converting", done: "Done", failed: "Failed" };
const doneSeen = new Set();

async function refreshJobs() {
  if (!isAdmin) return;
  let jobs;
  try { jobs = await rpc("jobs.list"); } catch { return; }
  const ul = $("jobs");
  ul.replaceChildren();
  let active = false, finished = false, newlyDone = false;
  for (const j of jobs) {
    if (j.state === "queued" || j.state === "downloading" || j.state === "processing") active = true;
    else finished = true;
    if (j.state === "done" && !doneSeen.has(j.id)) { doneSeen.add(j.id); newlyDone = true; }
    const pct = Math.round(j.progress * 100);
    const label = STATE_LABEL[j.state] + (j.state === "done" || j.state === "failed" ? "" : " " + pct + "%");
    const li = el("li", { className: j.state },
      el("div", { className: "top" },
        el("span", { className: "src", textContent: j.source, title: j.source }),
        el("span", { className: "state", textContent: label })),
      el("div", { className: "progress" }, el("div", { style: `width:${pct}%` })));
    if (j.state === "failed") li.append(el("div", { className: "fail", textContent: j.message || "unknown error" }));
    ul.append(li);
  }
  $("jobs-empty").classList.toggle("hidden", jobs.length > 0);
  $("clear-jobs").classList.toggle("hidden", !finished);
  if (newlyDone) { await loadVideos(); refreshStorage(); }
  if (active) schedulePoll(); else stopPolling();
}

function schedulePoll() { if (!pollTimer) pollTimer = setInterval(() => { refreshJobs(); refreshStorage(); }, 2000); }
function stopPolling() { if (pollTimer) { clearInterval(pollTimer); pollTimer = null; } }

/* ---------- start ---------- */

(async function init() {
  fillSpeeds();
  $("speed").value = String(prefs.speed);
  try { await loadVideos(); } catch { $("empty").textContent = "Could not load videos."; $("empty").classList.remove("hidden"); }
  await checkAdmin();
  if (location.hash.length > 1) openPlayer(location.hash.slice(1));
})();
