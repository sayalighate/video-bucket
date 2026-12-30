"use strict";
const $ = (id) => document.getElementById(id);
const NS = "http://www.w3.org/2000/svg";
const TOKEN_KEY = "ss_token"; // sessionStorage: signed out when the tab closes

let token = sessionStorage.getItem(TOKEN_KEY);
let isAdmin = false;
let lastSummary = null;
const cards = {};

/* ---------- helpers ---------- */

function el(tag, props = {}, ...kids) {
  const n = document.createElement(tag);
  Object.assign(n, props);
  for (const k of kids) n.append(k);
  return n;
}

function fmtBytes(n) {
  const u = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  while (n >= 1024 && i < u.length - 1) { n /= 1024; i++; }
  return (i ? n.toFixed(n < 10 ? 2 : 1) : Math.round(n)) + " " + u[i];
}
const fmtRate = (n) => fmtBytes(n) + "/s";
const pct = (n) => (n < 10 ? n.toFixed(1) : Math.round(n)) + "%";

function fmtUptime(s) {
  const d = Math.floor(s / 86400), h = Math.floor((s % 86400) / 3600), m = Math.floor((s % 3600) / 60);
  return d ? `${d}d ${h}h` : h ? `${h}h ${m}m` : `${m}m`;
}

async function api(path, opts = {}) {
  const headers = { ...(opts.headers || {}) };
  if (token) headers.authorization = "Bearer " + token;
  const res = await fetch(path, { ...opts, headers, cache: "no-store" });
  if (res.status === 401 && token && path !== "status/login") signOut();
  return res;
}

/* ---------- charts ---------- */

function chart(series) {
  const svg = document.createElementNS(NS, "svg");
  svg.setAttribute("class", "chart");
  svg.setAttribute("viewBox", "0 0 100 40");
  svg.setAttribute("preserveAspectRatio", "none");
  svg.setAttribute("role", "img");
  for (const y of [10, 20, 30]) {
    const l = document.createElementNS(NS, "line");
    l.setAttribute("class", "grid");
    l.setAttribute("x1", "0"); l.setAttribute("x2", "100");
    l.setAttribute("y1", String(y)); l.setAttribute("y2", String(y));
    svg.append(l);
  }
  const lines = series.map((cls) => {
    const p = document.createElementNS(NS, "polyline");
    p.setAttribute("class", cls);
    svg.append(p);
    return p;
  });
  return { svg, lines };
}

// values: arrays of numbers (one per line); max: shared y-axis maximum
function drawChart(c, values, max) {
  const top = Math.max(max, 1e-9);
  values.forEach((vals, i) => {
    const n = vals.length;
    if (n < 2) { c.lines[i].setAttribute("points", ""); return; }
    const pts = vals.map((v, k) => `${((k / (n - 1)) * 100).toFixed(2)},${(38 - Math.min(1, v / top) * 36).toFixed(2)}`);
    c.lines[i].setAttribute("points", pts.join(" "));
  });
}

/* ---------- cards ---------- */

function makeCard(id, title, opts = {}) {
  const value = el("div", { className: "value", textContent: "–" });
  const sub = el("div", { className: "sub" });
  const meter = el("div", { className: "meter" }, el("div"));
  const c = opts.series ? chart(opts.series) : null;
  const root = el("div", { className: "card" },
    el("div", { className: "label" }, el("span", { textContent: title }), el("span", { className: "when", textContent: opts.when || "" })),
    value, opts.meter === false ? "" : meter, sub);
  if (c) root.append(c.svg);
  if (opts.legend) {
    const lg = el("div", { className: "legend" });
    opts.legend.forEach(([cls, text]) => {
      const dot = el("i"); dot.style.background = cls === "a" ? "var(--blue)" : "var(--violet)";
      lg.append(dot, document.createTextNode(text));
    });
    root.append(lg);
  }
  $("cards").append(root);
  cards[id] = { root, value, sub, bar: meter.firstChild, chart: c };
}

function setLevel(card, p) {
  card.root.classList.toggle("warn", p >= 75 && p < 90);
  card.root.classList.toggle("crit", p >= 90);
  card.bar.style.width = Math.min(100, p).toFixed(1) + "%";
}

function buildCards() {
  makeCard("cpu", "CPU", { series: ["a"], when: "last hour" });
  makeCard("mem", "Memory", { series: ["a"], when: "last hour" });
  makeCard("swap", "Swap");
  makeCard("disk", "Disk");
  makeCard("load", "Load average", { series: ["a"], meter: false, when: "1 min, last hour" });
  makeCard("net", "Network", { series: ["a", "b"], meter: false, when: "last hour", legend: [["a", "download"], ["b", "upload"]] });
}

function updateCards(s) {
  const l = s.latest;
  if (!l) return;
  const memP = l.mem_total ? (l.mem_used / l.mem_total) * 100 : 0;
  const swapP = l.swap_total ? (l.swap_used / l.swap_total) * 100 : 0;

  cards.cpu.value.textContent = pct(l.cpu_percent);
  cards.cpu.sub.textContent = `${s.cpus} core${s.cpus > 1 ? "s" : ""}`;
  setLevel(cards.cpu, l.cpu_percent);

  cards.mem.value.textContent = pct(memP);
  cards.mem.sub.textContent = `${fmtBytes(l.mem_used)} of ${fmtBytes(l.mem_total)} · ${fmtBytes(l.mem_available)} available`;
  setLevel(cards.mem, memP);

  cards.swap.value.textContent = l.swap_total ? pct(swapP) : "none";
  cards.swap.sub.textContent = l.swap_total ? `${fmtBytes(l.swap_used)} of ${fmtBytes(l.swap_total)}` : "";
  setLevel(cards.swap, swapP);

  const d = (s.disks || [])[0];
  if (d) {
    cards.disk.value.textContent = pct(d.percent);
    cards.disk.sub.textContent = `${fmtBytes(d.used)} of ${fmtBytes(d.total)} on ${d.mount}` + (s.disks.length > 1 ? ` (+${s.disks.length - 1} more)` : "");
    setLevel(cards.disk, d.percent);
  }

  cards.load.value.textContent = l.load[0].toFixed(2);
  cards.load.sub.textContent = `5 min ${l.load[1].toFixed(2)} · 15 min ${l.load[2].toFixed(2)} · ${s.cpus} core${s.cpus > 1 ? "s" : ""}`;

  cards.net.value.textContent = "↓ " + fmtRate(l.rx_bps);
  cards.net.sub.textContent = `↑ ${fmtRate(l.tx_bps)} · total ↓ ${fmtBytes(l.rx_total)} ↑ ${fmtBytes(l.tx_total)}`;

  $("host").textContent = `${s.hostname} · up ${fmtUptime(l.uptime_secs)} · kernel ${s.kernel}`;
}

function updateCharts(h, cpus) {
  if (!h.length) return;
  drawChart(cards.cpu.chart, [h.map((p) => p.cpu)], 100);
  drawChart(cards.mem.chart, [h.map((p) => p.mem)], 100);
  const load = h.map((p) => p.load1);
  drawChart(cards.load.chart, [load], Math.max(cpus, ...load));
  const rx = h.map((p) => p.rx_bps), tx = h.map((p) => p.tx_bps);
  drawChart(cards.net.chart, [rx, tx], Math.max(...rx, ...tx, 1024));
}

/* ---------- sites ---------- */

function siteLabel(address) {
  return address.startsWith(":") ? `Any host on port ${address.slice(1)}` : address;
}

function renderSites(sites) {
  const root = $("sites");
  root.replaceChildren(...sites.map((site) => {
    const isDomain = /^[a-z0-9.-]+\.[a-z]{2,}$/i.test(site.address);
    const title = el("h3", {}, isDomain
      ? el("a", { href: `https://${site.address}/`, target: "_blank", rel: "noopener", textContent: site.address })
      : document.createTextNode(siteLabel(site.address)));
    const box = el("div", { className: "site" }, title);
    for (const r of site.routes) {
      const state = r.up === true ? "up" : r.up === false ? "down" : "";
      const dot = el("span", { className: "dot " + state, title: state ? (state === "up" ? "Reachable" : "Not responding") : "Unknown" });
      const label = r.path === "/" ? "/" : r.path;
      const link = isDomain
        ? el("a", { href: `https://${site.address}${r.path}`, target: "_blank", rel: "noopener", textContent: label })
        : el("span", { className: "path", textContent: label });
      const row = el("div", { className: "route" }, dot, link);
      const meta = [r.container, r.target].filter(Boolean).join(" · ");
      if (meta) row.append(el("span", { className: "meta", textContent: meta, title: meta }));
      else if (r.kind === "files") row.append(el("span", { className: "meta", textContent: "static files" }));
      box.append(row);
    }
    if (!site.routes.length) box.append(el("div", { className: "muted small", textContent: "No routes found." }));
    return box;
  }));
}

/* ---------- details (admin) ---------- */

function renderTable(id, head, rows, numCols = []) {
  const t = $(id);
  const tr = (cells, tag) => el("tr", {}, ...cells.map((c, i) =>
    el(tag, { className: numCols.includes(i) ? "num" : "" }, c instanceof Node ? c : document.createTextNode(String(c)))));
  t.replaceChildren(el("thead", {}, tr(head, "th")), el("tbody", {}, ...rows.map((r) => tr(r, "td"))));
  if (!rows.length) t.append(el("tbody", {}, el("tr", {}, el("td", { colSpan: head.length, className: "muted", textContent: "Nothing to show." }))));
}

function portOwners() {
  const m = {};
  for (const s of (lastSummary && lastSummary.sites) || []) {
    for (const r of s.routes) {
      const port = r.target && r.target.split(":").pop();
      if (port) (m[port] ||= []).push(s.address + (r.path === "/" ? "" : r.path));
    }
  }
  return m;
}

async function loadDetails() {
  if (!isAdmin) return;
  let d;
  try {
    const res = await api("status/details.json");
    if (!res.ok) return;
    d = await res.json();
  } catch { return; }
  renderTable("containers", ["Name", "Image", "Status", "CPU", "Memory"],
    d.containers.map((c) => [c.name, c.image, c.status, c.cpu_percent == null ? "–" : c.cpu_percent.toFixed(1) + "%", c.mem_bytes == null ? "–" : fmtBytes(c.mem_bytes)]), [3, 4]);
  renderTable("processes", ["PID", "Name", "User", "Memory"],
    d.processes.map((p) => [p.pid, p.name, p.user, fmtBytes(p.rss_bytes)]), [0, 3]);
  const owners = portOwners();
  renderTable("ports", ["Port", "Reachable from", "Used by"],
    d.ports.map((p) => [p.port,
      el("span", { className: "tag" + (p.local_only ? "" : " public"), textContent: p.local_only ? "this machine only" : "anywhere" }),
      (owners[String(p.port)] || []).join(", ") || "–"]), [0]);
}

/* ---------- loading ---------- */

async function loadSummary() {
  try {
    const res = await api("status/summary.json");
    if (!res.ok) throw new Error(String(res.status));
    const s = await res.json();
    lastSummary = s;
    isAdmin = s.admin;
    $("stale").classList.add("hidden");
    updateCards(s);
    renderSites(s.sites);
    syncAuthUi();
  } catch {
    $("stale").classList.remove("hidden");
  }
}

async function loadHistory() {
  try {
    const res = await api("status/history.json");
    if (res.ok) updateCharts(await res.json(), (lastSummary && lastSummary.cpus) || 1);
  } catch { /* the banner is driven by the summary request */ }
}

function syncAuthUi() {
  $("login-btn").classList.toggle("hidden", isAdmin);
  $("logout-btn").classList.toggle("hidden", !isAdmin);
  $("details").classList.toggle("hidden", !isAdmin);
  $("hint").classList.toggle("hidden", isAdmin);
}

function signOut() {
  token = null;
  isAdmin = false;
  sessionStorage.removeItem(TOKEN_KEY);
  syncAuthUi();
}

/* ---------- auth ---------- */

$("login-btn").onclick = () => { $("login-msg").textContent = ""; $("login-dialog").showModal(); $("password").focus(); };
$("login-cancel").onclick = () => $("login-dialog").close();
$("login-form").onsubmit = async (e) => {
  e.preventDefault();
  const btn = e.submitter;
  btn.disabled = true;
  try {
    const res = await fetch("status/login", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ password: $("password").value }),
    });
    const body = await res.json().catch(() => ({}));
    if (!res.ok) throw new Error(body.error || "sign in failed");
    token = body.token;
    sessionStorage.setItem(TOKEN_KEY, token);
    $("password").value = "";
    $("login-dialog").close();
    await loadSummary();
    loadDetails();
  } catch (err) { $("login-msg").textContent = err.message; }
  btn.disabled = false;
};
$("logout-btn").onclick = async () => {
  try { await api("status/logout", { method: "POST" }); } catch { /* ignore */ }
  signOut();
  loadSummary();
};

/* ---------- start ---------- */

function every(ms, fn) {
  const tick = async () => {
    if (!document.hidden) await fn();
    setTimeout(tick, ms);
  };
  setTimeout(tick, ms);
}

(async function init() {
  buildCards();
  await loadSummary();
  await loadHistory();
  loadDetails();
  every(5000, loadSummary);
  every(10000, async () => { await loadHistory(); await loadDetails(); });
  document.addEventListener("visibilitychange", () => { if (!document.hidden) { loadSummary(); loadHistory(); } });
})();
