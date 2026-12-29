"use strict";
const $ = (id) => document.getElementById(id);
const TOKEN_KEY = "vb_token";
let token = localStorage.getItem(TOKEN_KEY);
let isAdmin = false;
let videos = [];
let hls = null;
let pollTimer = null;
let uploadKind = "url";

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
  const grid = $("grid");
  grid.replaceChildren();
  $("empty").classList.toggle("hidden", videos.length > 0);
  for (const v of videos) {
    const thumb = el("div", { className: "thumb" }, el("span", { className: "dur", textContent: fmtDuration(v.duration_secs) }));
    if (v.has_thumb) thumb.style.backgroundImage = `url(media/${v.id}/thumb.jpg)`;
    const card = el("div", { className: "card", tabIndex: 0 }, thumb,
      el("div", { className: "meta" },
        el("div", { className: "t", textContent: v.title, title: v.title }),
        el("div", { className: "s", textContent: `${fmtDate(v.created_at)} · ${fmtBytes(v.size_bytes)}` })));
    card.onclick = () => openPlayer(v.id);
    card.onkeydown = (e) => { if (e.key === "Enter") openPlayer(v.id); };
    grid.append(card);
  }
}

/* ---------- player ---------- */

let playing = null;

function openPlayer(id) {
  const v = videos.find((x) => x.id === id);
  if (!v) return;
  playing = v;
  $("player-title").textContent = v.title;
  $("delete-btn").classList.toggle("hidden", !isAdmin);
  $("player-modal").classList.remove("hidden");
  const video = $("player");
  const src = `media/${v.id}/master.m3u8`;
  if (window.Hls && Hls.isSupported()) {
    hls = new Hls({ maxBufferLength: 60, capLevelToPlayerSize: true });
    hls.loadSource(src);
    hls.attachMedia(video);
    hls.on(Hls.Events.MANIFEST_PARSED, () => video.play().catch(() => {}));
  } else {
    video.src = src; // Safari plays HLS natively
    video.play().catch(() => {});
  }
  history.replaceState(null, "", "#" + id);
}

function closePlayer() {
  const video = $("player");
  video.pause();
  if (hls) { hls.destroy(); hls = null; }
  video.removeAttribute("src");
  video.load();
  $("player-modal").classList.add("hidden");
  playing = null;
  history.replaceState(null, "", location.pathname);
}

$("close-btn").onclick = closePlayer;
$("player-modal").onclick = (e) => { if (e.target === $("player-modal")) closePlayer(); };
document.addEventListener("keydown", (e) => { if (e.key === "Escape" && playing) closePlayer(); });

$("delete-btn").onclick = async () => {
  if (!playing || !confirm(`Delete "${playing.title}"? This cannot be undone.`)) return;
  try {
    await rpc("videos.delete", { id: playing.id });
    closePlayer();
    await loadVideos();
    refreshStorage();
  } catch (e) { alert(e.message); }
};

/* ---------- admin ---------- */

function setAdmin(on) {
  isAdmin = on;
  $("login-btn").classList.toggle("hidden", on);
  $("logout-btn").classList.toggle("hidden", !on);
  $("admin-toggle").classList.toggle("hidden", !on);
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
  try { await rpc("auth.logout"); } catch {}
  token = null;
  localStorage.removeItem(TOKEN_KEY);
  setAdmin(false);
};
$("admin-toggle").onclick = () => $("admin").classList.toggle("hidden");

async function refreshStorage() {
  try {
    const s = await rpc("storage.status");
    const usedPct = 100 - s.free_percent;
    const fill = $("space-fill");
    fill.style.width = usedPct.toFixed(1) + "%";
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

const STATE_LABEL = { queued: "Queued", downloading: "Downloading", processing: "Converting", done: "Done", failed: "Failed" };
let doneSeen = new Set();

async function refreshJobs() {
  if (!isAdmin) return;
  let jobs;
  try { jobs = await rpc("jobs.list"); } catch { return; }
  const ul = $("jobs");
  ul.replaceChildren();
  let active = false, newlyDone = false;
  for (const j of jobs) {
    if (j.state === "queued" || j.state === "downloading" || j.state === "processing") active = true;
    if (j.state === "done" && !doneSeen.has(j.id)) { doneSeen.add(j.id); newlyDone = true; }
    const label = j.state === "failed" ? `Failed: ${j.message || "unknown error"}` :
      `${STATE_LABEL[j.state]}${j.state === "done" ? "" : " " + Math.round(j.progress * 100) + "%"}`;
    ul.append(el("li", { className: j.state },
      el("div", { className: "top" }, el("span", { className: "src", textContent: j.source, title: j.source }), el("span", { className: "muted", textContent: label })),
      el("div", { className: "progress" }, el("div", { style: `width:${Math.round(j.progress * 100)}%` }))));
  }
  if (newlyDone) { await loadVideos(); refreshStorage(); }
  if (active) schedulePoll(); else stopPolling();
}

function schedulePoll() { if (!pollTimer) pollTimer = setInterval(() => { refreshJobs(); refreshStorage(); }, 2000); }
function stopPolling() { if (pollTimer) { clearInterval(pollTimer); pollTimer = null; } }

/* ---------- start ---------- */

(async function init() {
  try { await loadVideos(); } catch { $("empty").textContent = "Could not load videos."; $("empty").classList.remove("hidden"); }
  await checkAdmin();
  if (location.hash.length > 1) openPlayer(location.hash.slice(1));
})();
