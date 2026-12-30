"use strict";

// ---------------------------------------------------------------------------
// Backend bridge. Inside the app this is Tauri; opened in a plain browser it
// falls back to a small demo backend so the UI can be previewed.
// ---------------------------------------------------------------------------
const T = window.__TAURI__;
let api = null; // assigned at boot (bottom of file)

const $ = (s, r = document) => r.querySelector(s);
const esc = (s) => String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);

const ICON = {
  folder: '<svg viewBox="0 0 24 24"><path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/></svg>',
  two: '<svg viewBox="0 0 24 24"><path d="M7 7h13l-4-4M17 17H4l4 4"/></svg>',
  one: '<svg viewBox="0 0 24 24"><path d="M4 12h15M14 6l6 6-6 6"/></svg>',
  backup: '<svg viewBox="0 0 24 24"><path d="M12 3v12M7 10l5 5 5-5M5 21h14"/></svg>',
  mirror: '<svg viewBox="0 0 24 24"><rect x="3" y="4" width="7" height="16" rx="2"/><rect x="14" y="4" width="7" height="16" rx="2"/></svg>',
  sync: '<svg viewBox="0 0 24 24"><path d="M21 12a9 9 0 1 1-2.6-6.4M21 4v5h-5"/></svg>',
  stop: '<svg viewBox="0 0 24 24"><rect x="6" y="6" width="12" height="12" rx="2"/></svg>',
  more: '<svg viewBox="0 0 24 24"><circle cx="5" cy="12" r="1"/><circle cx="12" cy="12" r="1"/><circle cx="19" cy="12" r="1"/></svg>',
  edit: '<svg viewBox="0 0 24 24"><path d="M4 20h4L19 9l-4-4L4 16z"/></svg>',
  shield: '<svg viewBox="0 0 24 24"><path d="M12 3l8 3v6c0 5-3.5 8-8 9-4.5-1-8-4-8-9V6z"/><path d="M9 12l2 2 4-4"/></svg>',
  lock: '<svg viewBox="0 0 24 24"><rect x="5" y="11" width="14" height="10" rx="2"/><path d="M8 11V8a4 4 0 0 1 8 0v3"/></svg>',
  history: '<svg viewBox="0 0 24 24"><path d="M3 12a9 9 0 1 0 3-6.7L3 8"/><path d="M3 3v5h5M12 7v5l3 2"/></svg>',
  alert: '<svg viewBox="0 0 24 24"><path d="M12 9v4M12 17h.01"/><path d="M10.3 3.9L1.8 18a2 2 0 0 0 1.7 3h17a2 2 0 0 0 1.7-3L13.7 3.9a2 2 0 0 0-3.4 0z"/></svg>',
  trash: '<svg viewBox="0 0 24 24"><path d="M3 6h18M8 6V4h8v2M6 6l1 14h10l1-14"/></svg>',
  power: '<svg viewBox="0 0 24 24"><path d="M12 2v10M18.4 6.6a9 9 0 1 1-12.8 0"/></svg>',
  eye: '<svg viewBox="0 0 24 24"><path d="M2 12s3.5-7 10-7 10 7 10 7-3.5 7-10 7S2 12 2 12z"/><circle cx="12" cy="12" r="3"/></svg>',
  clock: '<svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="9"/><path d="M12 7v5l3 2"/></svg>',
  check: '<svg viewBox="0 0 24 24"><path d="M5 12l5 5L20 7"/></svg>',
  info: '<svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="9"/><path d="M12 11v5M12 8h.01"/></svg>',
  x: '<svg viewBox="0 0 24 24"><path d="M6 6l12 12M18 6L6 18"/></svg>',
  gauge: '<svg viewBox="0 0 24 24"><path d="M12 14l4-4"/><path d="M3.3 19a10 10 0 1 1 17.4 0"/></svg>',
  pause: '<svg viewBox="0 0 24 24"><path d="M9 5v14M15 5v14"/></svg>',
  plus: '<svg viewBox="0 0 24 24"><path d="M12 5v14M5 12h14"/></svg>',
  play: '<svg viewBox="0 0 24 24"><path d="M7 4l13 8-13 8z"/></svg>',
};

const MODES = {
  two_way: { label: "Two-way sync", short: "Two-way", icon: "two", cls: "", desc: "Both folders are equal. Changes and deletions travel both ways." },
  backup: { label: "Backup", short: "Backup", icon: "backup", cls: "backup", desc: "One way to the destination. Files deleted at the source are kept." },
  mirror: { label: "Mirror", short: "Mirror", icon: "mirror", cls: "mirror", desc: "One way. The destination becomes an exact copy, deletions included." },
};
const CONFLICTS = {
  keep_both: "Keep both (newer keeps the name)",
  prefer_newer: "Newer file wins",
  prefer_left: "Left / source wins",
  prefer_right: "Right / destination wins",
  ask: "Ask me",
};
// Bandwidth stops in KB/s; 0 = unlimited.
const BW_STOPS = [128, 256, 512, 1024, 2048, 5120, 10240, 25600, 51200, 102400, 0];

let snap = null;
let view = "jobs";
let menuFor = null;

// ---------------------------------------------------------------------------
// Formatting
// ---------------------------------------------------------------------------
function bytes(b) {
  if (!b) return "0 B";
  const u = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  while (b >= 1024 && i < u.length - 1) { b /= 1024; i++; }
  return `${b.toFixed(i && b < 10 ? 1 : 0)} ${u[i]}`;
}
function bw(kbps) {
  if (!kbps) return "Unlimited";
  return kbps >= 1024 ? `${+(kbps / 1024).toFixed(1)} MB/s` : `${kbps} KB/s`;
}
function ago(ms) {
  if (!ms) return "never";
  const s = Math.round((Date.now() - ms) / 1000);
  if (s < 45) return "just now";
  if (s < 3600) return `${Math.round(s / 60)} min ago`;
  if (s < 86400) return `${Math.round(s / 3600)} h ago`;
  return new Date(ms).toLocaleDateString(undefined, { day: "numeric", month: "short" });
}
function until(ms) {
  const s = Math.round((ms - Date.now()) / 1000);
  if (s <= 30) return "soon";
  if (s < 3600) return `in ${Math.round(s / 60)} min`;
  if (s < 86400) return `in ${Math.round(s / 3600)} h`;
  return new Date(ms).toLocaleString(undefined, { weekday: "short", hour: "2-digit", minute: "2-digit" });
}
function clock(ms) {
  return new Date(ms).toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" });
}

function toast(msg, err = false) {
  const t = document.createElement("div");
  t.className = "toast" + (err ? " err" : "");
  t.textContent = msg;
  $("#toasts").append(t);
  setTimeout(() => t.remove(), err ? 6000 : 2600);
}

async function call(cmd, args) {
  try {
    return await api.invoke(cmd, args);
  } catch (e) {
    toast(String(e), true);
    throw e;
  }
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------
function render() {
  if (!snap) return;
  renderNav();
  renderLicence();
  if (view === "jobs") renderJobs();
  if (view === "activity") renderActivity();
}

function overall() {
  const s = snap.settings;
  const running = snap.running && snap.jobs.find((j) => j.id === snap.running);
  const errors = snap.jobs.filter((j) => j.status.state === "error").length;
  const conflicts = snap.jobs.reduce((n, j) => n + (j.status.conflicts || 0), 0);
  const enabled = snap.jobs.filter((j) => j.enabled);
  const problems = enabled.reduce((n, j) => n + jobProblems(j).length, 0);
  // "In sync" is measured in files, not jobs: one stuck file out of 44,000 is 99%, not 0%.
  // A job that couldn't run at all counts all its files as out of sync.
  let total = 0, bad = 0;
  for (const j of enabled) {
    const f = (j.status.last_report && j.status.last_report.files) || 0;
    total += f;
    bad += j.status.state === "error" ? f : Math.min(f, jobProblems(j).length + (j.status.conflicts || 0));
  }
  let health = total ? Math.floor(((total - bad) / total) * 100) : errors ? 0 : 100;
  if (bad > 0 && health >= 100) health = 99; // never claim 100% with something outstanding
  return { s, running, errors, conflicts, problems, enabled, health };
}

/** Files the job's last run couldn't sync (unlike conflicts, these don't wait for a choice). */
function jobProblems(j) {
  const r = j.status.last_report;
  return (r && r.errors) || [];
}

function renderNav() {
  const o = overall();
  const badge = $("#nav-jobs-badge");
  badge.hidden = !(o.errors + o.conflicts + o.problems);
  badge.textContent = o.errors + o.conflicts + o.problems;
}

// Headline shown when everything is up to date — a new one is picked each time the app opens.
const TAGLINES = [
  "Shed the old.<br>Sync the new.",
  "Get your files<br>into formation.",
  "Never lose the tail end<br>of a file.",
  "Shed happens.<br>Stay in sync.",
  "A little lizard,<br>a lot of syncing.",
  "Stop chasing your tail.<br>Start syncing.",
  "Keep your data close,<br>your backups closer.",
  "Don't let your files<br>crawl off.",
];
const TAGLINE = TAGLINES[Math.floor(Math.random() * TAGLINES.length)];

function heroCopy(o) {
  if (!snap.jobs.length) return ["Get started", "Your files,<br>always in sync.", "Pair two folders and Skink Sync keeps them identical in the background — checked, versioned and gentle on your connection."];
  if (o.s.paused) return ["Paused", "Syncing is<br>taking a nap.", "Nothing is transferred until you resume. Changes made meanwhile are picked up as soon as you do."];
  if (o.errors) return [`${o.errors} job${o.errors > 1 ? "s" : ""} need attention`, "A few files<br>need you.", "Something stopped a job from finishing. Open it below to see what happened.", "warn"];
  if (o.running) return [`Syncing ${esc(o.running.name)}`, "Files moving,<br>quietly.", "Skink Sync is working in the background. Carry on — it stays within your bandwidth limit."];
  if (o.conflicts) return [`${o.conflicts} conflict${o.conflicts > 1 ? "s" : ""} to review`, "Almost<br>in sync.", "Some files changed on both sides. Pick which version to keep and you're done.", "warn"];
  if (o.problems) return [`${o.problems} file${o.problems > 1 ? "s" : ""} couldn't sync`, "Almost<br>in sync.", "Everything else is up to date. Open the problem on the job below to see why, and fix it in one click.", "warn"];
  return ["All up to date", TAGLINE, "Every job is up to date and every copy is checksum-verified. Skink Sync keeps watching in the background."];
}

function heroArt(o) {
  const jobs = snap.jobs;
  const files = jobs.reduce((n, j) => n + ((j.status.last_report && j.status.last_report.files) || 0), 0);
  const live = jobs.filter((j) => j.enabled && j.status.watching).length;
  const verified = jobs.filter((j) => j.verify).length;
  const vPct = jobs.length ? Math.round((verified / jobs.length) * 100) : 0;
  const limit = o.s.bandwidth_kbps * 1024;
  const ratePct = limit ? Math.min(100, (snap.rate / limit) * 100) : snap.rate ? 60 : 0;
  const bars = Array.from({ length: Math.max(8, jobs.length) }, (_, i) => {
    const j = jobs[i];
    const h = j ? (j.enabled ? 55 + ((i * 37) % 45) : 30) : 30;
    return `<i class="${j && j.enabled ? "" : "off"}" style="height:${h}%"></i>`;
  }).join("");
  const C = 2 * Math.PI * 38;
  // The ring tracks live sync progress while any job is running, and falls back to the
  // "jobs in sync" health figure when idle — so it moves in real time during a transfer.
  const active = jobs.filter((j) => j.status.state === "running" && j.status.progress);
  let ringPct = o.health, ringSub = "in sync", ringTitle = "Files in sync", ringLive = false;
  if (active.length) {
    let bd = 0, bt = 0, fd = 0, ft = 0, phase = "";
    for (const j of active) { const p = j.status.progress; bd += p.bytes_done || 0; bt += p.bytes_total || 0; fd += p.done || 0; ft += p.total || 0; phase = p.phase || phase; }
    ringLive = true;
    ringTitle = "Live sync progress";
    if (bt > 0) { ringPct = Math.min(100, Math.round((bd / bt) * 100)); ringSub = "syncing"; }
    else if (ft > 0) { ringPct = Math.min(100, Math.round((fd / ft) * 100)); ringSub = (phase || "working").toLowerCase(); }
    else { ringPct = 0; ringSub = (phase || "starting").toLowerCase(); }
  }
  return `
    <div class="hero-art">
      <div class="shape s-purple"></div><div class="shape s-yellow"></div><div class="shape s-blue"></div>
      <div class="ring-float ${ringLive ? "live" : ringPct >= 100 ? "ok" : "bad"}" title="${ringTitle}">
        <svg viewBox="0 0 84 84"><circle class="bg" cx="42" cy="42" r="38"/><circle class="fg" cx="42" cy="42" r="38" stroke-dasharray="${C}" stroke-dashoffset="${C * (1 - ringPct / 100)}"/></svg>
        <b>${ringPct}%</b><small>${ringSub}</small>
      </div>
      <div class="overview">
        <div class="overview-head"><img class="brand-logo" src="brand-mark.png" alt="" /> Skink Sync Overview
          <span class="live"><span class="dot ${o.running ? "run" : o.s.paused ? "off" : "ok"}"></span>${o.running ? "Syncing" : o.s.paused ? "Paused" : "Watching"}</span></div>
        <div class="tiles">
          <div class="tile">
            <div class="tile-top"><div><b>Jobs</b><span>${live} monitored live</span></div><div class="tile-ic purple">${ICON.two}</div></div>
            <div class="bars">${bars}</div>
            <div class="tile-num purple">${o.enabled.length}<small>active</small></div>
          </div>
          <div class="tile">
            <div class="tile-top"><div><b>Transfer</b><span>Limit ${bw(o.s.bandwidth_kbps)}</span></div><div class="tile-ic blue">${ICON.gauge}</div></div>
            <div class="meter"><div style="width:${ratePct.toFixed(0)}%;background:var(--blue)"></div></div>
            <div class="tile-num blue">${snap.rate ? bytes(snap.rate) + "/s" : "Idle"}</div>
          </div>
          <div class="tile">
            <div class="tile-top"><div><b>Files</b><span>Kept in sync</span></div><div class="tile-ic tan">${ICON.folder}</div></div>
            <div class="tile-num">${files.toLocaleString()}</div>
            <div class="hint">across ${jobs.length} job${jobs.length === 1 ? "" : "s"}</div>
          </div>
          <div class="tile">
            <div class="tile-top"><div><b>Integrity</b><span>Checksum-verified</span></div><div class="tile-ic yellow">${ICON.shield}</div></div>
            <div class="meter"><div style="width:${vPct}%;background:var(--yellow)"></div></div>
            <div class="tile-num yellow">${vPct}%<small>${verified} of ${jobs.length} jobs</small></div>
          </div>
        </div>
      </div>
    </div>`;
}

function statusLine(j) {
  const st = j.status, r = st.last_report;
  if (!j.enabled) return { cls: "", dot: "off", html: "Disabled" };
  if (j.paused) return { cls: "", dot: "off", html: "<b>Paused</b> · held until you resume" };
  if (st.state === "running" && st.progress) {
    const p = st.progress;
    if (p.phase === "Analysing" || p.phase === "Comparing")
      return { cls: "", dot: "run", html: `<b>${p.phase}</b> · ${p.done.toLocaleString()} files checked` };
    if (p.phase === "Verifying")
      return { cls: "", dot: "run", html: `<b>Verifying</b> · ${p.done} of ${p.total}` };
    const cur = p.current ? ` · ${esc(p.current.split("/").pop())}` : "";
    return { cls: "", dot: "run", html: `<b>Syncing</b> ${p.done} of ${p.total} · ${bytes(p.bytes_done)} of ${bytes(p.bytes_total)}${cur}` };
  }
  if (st.progress && st.progress.phase === "Verifying")
    return { cls: "", dot: "run", html: `<b>Verifying integrity</b> · ${st.progress.done} of ${st.progress.total}` };
  if (st.state === "queued") return { cls: "", dot: "run", html: snap.settings.paused ? "Waiting — syncing is paused" : "<b>Queued</b>" };
  const retry = st.retry_at ? ` · <span class="muted">retrying automatically ${until(st.retry_at)}</span>` : "";
  if (st.state === "error") return { cls: "err", dot: "err", html: esc(st.error) + retry };
  if (!r) return { cls: "", dot: "off", html: "Not synchronised yet" };
  if (r.errors && r.errors.length) {
    const n = r.errors.length, first = splitProblem(r.errors[0]);
    const name = (first.path.split("/").pop() || first.reason);
    return { cls: "", dot: "warn", html: `Synced ${ago(st.last_run)} · <b>${n} file${n > 1 ? "s" : ""} couldn't sync</b>${n === 1 ? ` (${esc(name)})` : ""} · <button class="link-inline" data-act="problems" data-id="${j.id}">See why &amp; fix</button>${retry}` };
  }
  return { cls: "", dot: st.conflicts ? "warn" : "ok", html: `<b>Up to date</b> · synced ${ago(st.last_run)} · ${r.files.toLocaleString()} files` };
}

function renderJobs() {
  const o = overall();
  const [pill, title, lead, tone] = heroCopy(o);
  const el = $("#view-jobs");
  const cta = snap.jobs.length
    ? `<button class="btn btn-primary btn-lg" data-act="runall">Sync everything now ${ICON.one}</button>`
    : `<button class="btn btn-primary btn-lg" data-act="new">Create your first job ${ICON.one}</button>`;
  el.innerHTML = `
    <section class="hero">
      <div>
        <span class="pill-new ${tone || ""}">${tone === "warn" ? ICON.alert : ICON.sync} ${pill}</span>
        <h1>${title}</h1>
        <p class="lead">${lead}</p>
        <div class="hero-cta">${cta}
          <button class="link-under" data-act="bandwidth">${ICON.gauge} Bandwidth: ${bw(o.s.bandwidth_kbps)}</button>
          ${snap.jobs.length ? `<button class="link-under" data-act="pause">${o.s.paused ? `${ICON.play} Resume syncing` : `${ICON.pause} Pause syncing`}</button>` : ""}</div>
      </div>
      ${heroArt(o)}
    </section>
    ${snap.jobs.length ? `<div class="section-head"><div><h2>Your jobs</h2><p>Folders Skink Sync keeps in step for you.</p></div></div>` : ""}
    <div class="jobs">${snap.jobs.map(jobCard).join("")}
      <button class="add-tile" data-act="new"><span class="plus">${ICON.plus}</span>Add a job<small>Documents, photos, a NAS, a cloud-drive folder…</small></button>
    </div>`;
}

function pathRow(loc, label) {
  const l = parseLoc(loc);
  if (l.remote) {
    const c = connById(l.conn);
    return `<div class="path remote" title="${esc(locLabel(loc))}">${ICON.cloud}<span class="lbl">${label}</span><span class="p">${kindIcon(c && c.kind, "sm")} ${esc(c ? c.name : "Missing connection")} › ${esc(l.path || "top level")}</span></div>`;
  }
  return `<div class="path" data-act="open" data-path="${esc(loc)}" title="${esc(loc)}">${ICON.folder}<span class="lbl">${label}</span><span class="p">&lrm;${esc(loc)}&lrm;</span></div>`;
}

function jobCard(j) {
  const m = MODES[j.mode] || MODES.two_way;
  const st = j.status;
  const line = statusLine(j);
  const running = st.state === "running";
  const p = st.progress;
  let bar = "";
  if (running && p) {
    const pct = p.bytes_total ? (p.bytes_done / p.bytes_total) * 100 : p.total ? (p.done / p.total) * 100 : null;
    bar = pct == null ? `<div class="progress indet"><div></div></div>` : `<div class="progress"><div style="width:${Math.min(100, pct).toFixed(1)}%"></div></div>`;
  } else if (p && p.phase === "Verifying") {
    bar = `<div class="progress"><div style="width:${p.total ? ((p.done / p.total) * 100).toFixed(1) : 0}%"></div></div>`;
  }
  const badges = [];
  if (j.paused) badges.push(`<span class="badge off" title="This job is held">${ICON.pause} Paused</span>`);
  if (j.enabled && !j.paused && st.watching) badges.push(`<span class="badge" title="Real-time monitoring">${ICON.eye} Live</span>`);
  if (j.enabled && !j.paused && st.next_run && !running) badges.push(`<span class="badge" title="Next scheduled check">${ICON.clock} ${until(st.next_run)}</span>`);
  if (j.verify) badges.push(`<span class="badge ok" title="Every copy is checked with BLAKE3 checksums">${ICON.shield} Verified</span>`);
  if (st.conflicts) badges.push(`<span class="badge warn" data-act="conflicts" data-id="${j.id}">${ICON.alert} ${st.conflicts} conflict${st.conflicts > 1 ? "s" : ""}</span>`);
  const probs = jobProblems(j).length;
  if (probs) badges.push(`<span class="badge warn" data-act="problems" data-id="${j.id}" title="Files the last sync couldn't copy — click to see why and fix">${ICON.alert} ${probs} problem${probs > 1 ? "s" : ""}</span>`);
  // Transport: tape-recorder style. A paused job holds (the fix for folders that never go quiet,
  // like OneDrive, where a plain stop would just re-trigger); Resume starts a catch-up run.
  const action = j.paused
    ? `<span class="transport"><button class="tbtn resume" data-act="jobresume" data-id="${j.id}" title="Resume this job">${ICON.play}<span>Resume</span></button></span>`
    : running || st.state === "queued"
    ? `<span class="transport"><button class="tbtn stop" data-act="jobpause" data-id="${j.id}" title="Stop and hold this job">${ICON.stop}<span>Stop</span></button></span>`
    : `<span class="transport"><button class="tbtn play" data-act="run" data-id="${j.id}" ${j.enabled ? "" : "disabled"} title="Sync now">${ICON.play}<span>Sync now</span></button></span>`;
  const two = j.mode === "two_way";
  return `
  <div class="job m-${j.mode} ${j.enabled ? "" : "disabled"}">
    <div class="job-top">
      <div class="job-icon">${ICON[m.icon]}</div>
      <div class="job-title"><h3>${esc(j.name)}</h3><span>${m.label}</span></div>
      <button class="icon-btn" data-act="menu" data-id="${j.id}" aria-label="More">${ICON.more}</button>
    </div>
    <div class="job-body">
      <div class="route ${two ? "two" : "one"}">
        ${pathRow(j.left, two ? "Left" : "From")}
        ${pathRow(j.right, two ? "Right" : "To")}
        <div class="arrow">${two ? ICON.two : ICON.one}</div>
      </div>
      <div class="job-status ${line.cls}"><span class="dot ${line.dot}"></span><span class="txt">${line.html}</span></div>
      ${bar}
      <div class="job-foot"><div class="meta">${badges.join("")}</div>${action}</div>
    </div>
  </div>`;
}

function pageHead(title, sub) {
  return `<div class="page-head"><h1>${title}</h1><p>${sub}</p></div>`;
}

function renderActivity() {
  const el = $("#view-activity");
  const head = pageHead("Activity", "Synchronisations, integrity checks and anything that needs you.");
  if (!snap.activity.length) {
    el.innerHTML = head + `<div class="empty"><h2>Nothing yet</h2><p>As soon as Skink Sync does something, it shows up here.</p></div>`;
    return;
  }
  const icon = { ok: ICON.check, info: ICON.info, warn: ICON.alert, error: ICON.x };
  el.innerHTML = head + `<div class="activity">${snap.activity
    .map((a) => `
      <div class="act">
        <div class="ic ${a.kind}">${icon[a.kind] || ICON.info}</div>
        <div class="body">${a.job ? `<b>${esc(a.job)}</b> — ` : ""}${esc(a.message)}</div>
        <div class="when" title="${new Date(a.time).toLocaleString()}">${clock(a.time)}</div>
      </div>`)
    .join("")}</div>`;
}

function renderSettings() {
  const s = snap.settings;
  const idx = Math.max(0, BW_STOPS.indexOf(s.bandwidth_kbps));
  const custom = !BW_STOPS.includes(s.bandwidth_kbps);
  const presets = [[512, "Light"], [5120, "Balanced"], [25600, "Fast"], [0, "Unlimited"]];
  $("#view-settings").innerHTML = pageHead("Settings", "Connections, bandwidth, performance and how Skink Sync starts.") + `
  <div class="settings">
    ${renderConnectionsCard()}
    <div class="scard wide">
      <div class="scard-head"><i class="i-blue">${ICON.gauge}</i><h3>Background bandwidth</h3></div>
      <div class="muted">The most Skink Sync transfers per second while it works in the background. Shared by all jobs and applied instantly.</div>
      <div class="bw-value"><b id="bw-label">${bw(s.bandwidth_kbps)}</b><span class="muted" id="bw-mbit">${s.bandwidth_kbps ? `≈ ${((s.bandwidth_kbps * 8) / 1024).toFixed(1)} Mbit/s` : "Use the full connection"}</span></div>
      <input type="range" id="bw-range" min="0" max="${BW_STOPS.length - 1}" step="1" value="${custom ? BW_STOPS.length - 1 : idx}" />
      <div class="ticks">${[[0, "128 KB/s"], [3, "1 MB/s"], [6, "10 MB/s"], [10, "Unlimited"]]
        .map(([i, t]) => `<span style="left:${(i / (BW_STOPS.length - 1)) * 100}%">${t}</span>`).join("")}</div>
      <div class="chips">
        ${presets.map(([v, n]) => `<button class="chip ${s.bandwidth_kbps === v ? "sel" : ""}" data-bw="${v}">${v ? `${n} · ${bw(v)}` : n}</button>`).join("")}
        <span class="row" style="margin-left:auto;gap:6px">
          <input class="input" id="bw-custom" type="number" min="0" step="64" style="width:110px;height:36px" placeholder="KB/s" value="${custom ? s.bandwidth_kbps : ""}" />
          <span class="hint">KB/s custom</span>
        </span>
      </div>
    </div>
    <div class="scard">
      <div class="scard-head"><i class="i-purple">${ICON.two}</i><h3>Parallel transfers</h3></div>
      <div class="toggle-row"><div class="t"><span>Files copied at the same time. Lower is gentler on slow disks and networks.</span></div>
        <div class="stepper"><button data-par="-1">−</button><span id="par">${s.parallel}</span><button data-par="1">+</button></div></div>
    </div>
    <div class="scard">
      <div class="scard-head"><i class="i-yellow">${ICON.power}</i><h3>Startup</h3></div>
      ${toggle("launch_at_login", "Launch at login", "Start automatically when you sign in.", s.launch_at_login)}
      ${toggle("start_minimized", "Start in the background", "Start without opening this window.", s.start_minimized)}
      ${toggle("notifications", "Desktop notifications", "Alert me about sync problems and conflicts.", s.notifications)}
      ${toggle("tray_grayscale", "Greyscale tray icon", "Use a monochrome tray icon instead of the colourful one.", s.tray_grayscale)}
    </div>
    <div class="scard wide">
      <div class="scard-head"><i class="i-green">${ICON.shield}</i><h3>Privacy &amp; security</h3></div>
      <div class="muted">Your files and logins stay on your computer. Skink Sync has <b>no analytics and no tracking</b>, and never sends your file names or contents anywhere. The only things it contacts are the servers and cloud services you set up, and a licence check about once a day.</div>
      <ul class="priv-list">
        <li>${ICON.lock} Connection passwords, keys and sign-ins are kept only in the <b>system keychain</b> (Windows Credential Manager / macOS Keychain / Linux Secret Service) — never in Skink Sync's own files.</li>
        <li>${ICON.check} Copies are checked with BLAKE3; nothing about your files leaves this computer to do it.</li>
      </ul>
      <div class="priv-actions">
        <button class="btn" data-priv="logins">${ICON.lock} Forget all connection logins</button>
        <button class="btn btn-danger" data-priv="erase">${ICON.trash} Erase all Skink Sync data…</button>
      </div>
    </div>
    <div class="scard">
      <div class="scard-head"><i class="i-tan">${ICON.info}</i><h3>About</h3></div>
      <div class="muted">Skink Sync ${esc(snap.version)} · built in Rust. Closing this window (✕) keeps Skink Sync running in the tray — syncing carries on and the window's memory is freed. Use <b>Quit</b> in the tray menu to stop it completely.</div>
    </div>
  </div>`;
}

function toggle(name, title, sub, on) {
  return `<label class="toggle-row"><div class="t"><b>${title}</b><span>${sub}</span></div>
    <span class="switch"><input type="checkbox" name="${name}" ${on ? "checked" : ""}/><i></i></span></label>`;
}

async function saveSettings(patch) {
  const s = { ...snap.settings, ...patch };
  await call("save_settings", { settings: s });
  snap.settings = s;
  renderNav();
}

// ---------------------------------------------------------------------------
// Views & global actions
// ---------------------------------------------------------------------------
function setView(v) {
  view = v;
  document.querySelectorAll(".tab").forEach((b) => b.classList.toggle("active", b.dataset.view === v));
  for (const k of ["jobs", "activity", "settings"]) $(`#view-${k}`).hidden = k !== v;
  $("#canvas").scrollTop = 0;
  if (v === "settings") renderSettings();
  render();
}

document.querySelectorAll(".tab").forEach((b) => b.addEventListener("click", () => setView(b.dataset.view)));
$("#btn-new").addEventListener("click", () => editJob(null));


const viewSettings = $("#view-settings");
viewSettings.addEventListener("input", (e) => {
  if (e.target.id === "bw-range") {
    const v = BW_STOPS[+e.target.value];
    $("#bw-label").textContent = bw(v);
    $("#bw-mbit").textContent = v ? `≈ ${((v * 8) / 1024).toFixed(1)} Mbit/s` : "Use the full connection";
  }
});
viewSettings.addEventListener("change", async (e) => {
  const t = e.target;
  if (t.id === "bw-range") await saveSettings({ bandwidth_kbps: BW_STOPS[+t.value] });
  else if (t.id === "bw-custom") await saveSettings({ bandwidth_kbps: Math.max(0, Math.round(+t.value || 0)) });
  else if (t.name) await saveSettings({ [t.name]: t.checked }).catch(() => (t.checked = !t.checked));
  else return;
  renderSettings();
  toast("Settings saved");
});
viewSettings.addEventListener("click", async (e) => {
  const chip = e.target.closest("[data-bw]");
  if (chip) {
    await saveSettings({ bandwidth_kbps: +chip.dataset.bw });
    renderSettings();
    toast(`Bandwidth limit: ${bw(+chip.dataset.bw)}`);
  }
  const par = e.target.closest("[data-par]");
  if (par) {
    const v = Math.min(8, Math.max(1, snap.settings.parallel + +par.dataset.par));
    await saveSettings({ parallel: v });
    $("#par").textContent = v;
  }
});

$("#view-jobs").addEventListener("click", (e) => {
  const b = e.target.closest("[data-act]");
  if (!b) return;
  const id = b.dataset.id;
  const job = id && snap.jobs.find((j) => j.id === id);
  switch (b.dataset.act) {
    case "new": return editJob(null);
    case "runall": return call("run_all").then(() => toast("Synchronising all jobs"));
    case "bandwidth": return setView("settings");
    case "pause": return call("set_paused", { paused: !snap.settings.paused });
    case "run": return call("run_job", { id });
    case "stop": return call("stop_job", { id });
    case "jobpause": return call("pause_job", { id, paused: true });
    case "jobresume": return call("pause_job", { id, paused: false }).then(() => toast("Resuming — picking up where it stopped"));
    case "open": return call("open_folder", { path: b.dataset.path });
    case "conflicts": return showConflicts(job);
    case "problems": return showProblems(job);
    case "menu": return openMenu(b, job);
  }
});

// ---------------------------------------------------------------------------
// Job menu
// ---------------------------------------------------------------------------
function openMenu(anchor, job) {
  const m = $("#menu");
  menuFor = job.id;
  m.innerHTML = `
    <button data-m="edit">${ICON.edit} Edit job</button>
    <button data-m="preview">${ICON.eye} Preview next sync</button>
    <button data-m="verify">${ICON.shield} Check sync quality</button>
    <button data-m="versions">${ICON.history} Versions &amp; recovery</button>
    <button data-m="problems">${ICON.alert} Problems${jobProblems(job).length ? ` (${jobProblems(job).length})` : ""}</button>
    <button data-m="conflicts">${ICON.alert} Conflicts${job.status.conflicts ? ` (${job.status.conflicts})` : ""}</button>
    <hr/>
    <button data-m="toggle">${ICON.power} ${job.enabled ? "Disable job" : "Enable job"}</button>
    <button data-m="delete" class="danger">${ICON.trash} Delete job</button>`;
  m.hidden = false;
  const r = anchor.getBoundingClientRect();
  m.style.top = Math.min(r.bottom + 6, innerHeight - m.offsetHeight - 10) + "px";
  m.style.left = Math.max(10, r.right - m.offsetWidth) + "px";
}
function closeMenu() { $("#menu").hidden = true; menuFor = null; }
document.addEventListener("mousedown", (e) => { if (!e.target.closest("#menu") && !e.target.closest('[data-act="menu"]')) closeMenu(); });
$("#menu").addEventListener("click", async (e) => {
  const b = e.target.closest("[data-m]");
  if (!b) return;
  const job = snap.jobs.find((j) => j.id === menuFor);
  closeMenu();
  if (!job) return;
  switch (b.dataset.m) {
    case "edit": return editJob(job);
    case "preview": return showPreview((({ status, ...cfg }) => cfg)(job), false);
    case "verify": return verifyJob(job);
    case "versions": return showVersions(job);
    case "problems": return showProblems(job);
    case "conflicts": return showConflicts(job);
    case "toggle": {
      const { status, ...cfg } = job;
      await call("save_job", { job: { ...cfg, enabled: !job.enabled } });
      return toast(job.enabled ? "Job disabled" : "Job enabled");
    }
    case "delete": return confirmDelete(job);
  }
});

// ---------------------------------------------------------------------------
// Modal helpers
// ---------------------------------------------------------------------------
function modal(title, body, foot = "", narrow = false) {
  $("#modal-title").textContent = title;
  $("#modal-body").innerHTML = body;
  $("#modal-foot").innerHTML = foot;
  $(".modal").classList.toggle("narrow", narrow);
  $("#modal").hidden = false;
  $("#modal-body").scrollTop = 0;
  return $("#modal");
}
const modalStack = [];
/** Keeps the open dialog (inputs, values, handlers) so another can open on top; closeModal returns to it. */
function pushModal() {
  const b = $("#modal-body"), f = $("#modal-foot");
  const take = (el) => { const fr = document.createDocumentFragment(); while (el.firstChild) fr.appendChild(el.firstChild); return fr; };
  modalStack.push({ title: $("#modal-title").textContent, narrow: $(".modal").classList.contains("narrow"),
    body: take(b), foot: take(f), bclick: b.onclick, fclick: f.onclick, scroll: b.scrollTop });
}
function closeModal() {
  if (previewStop) { previewStop(); previewStop = null; }
  const b = $("#modal-body"), f = $("#modal-foot");
  const prev = modalStack.pop();
  if (!prev) { $("#modal").hidden = true; b.innerHTML = ""; return; }
  $("#modal-title").textContent = prev.title;
  $(".modal").classList.toggle("narrow", prev.narrow);
  b.innerHTML = ""; f.innerHTML = "";
  b.appendChild(prev.body); f.appendChild(prev.foot);
  b.onclick = prev.bclick; f.onclick = prev.fclick;
  b.scrollTop = prev.scroll;
}
$("#modal-close").addEventListener("click", closeModal);
$("#modal").addEventListener("mousedown", (e) => { if (e.target.id === "modal") closeModal(); });
document.addEventListener("keydown", (e) => { if (e.key === "Escape") { closeMenu(); closeModal(); } });

function confirmDelete(job) {
  const m = modal("Delete job?", `<p>“${esc(job.name)}” will stop synchronising. <b>No files are deleted</b> — both folders stay exactly as they are.</p>`,
    `<button class="btn" data-x="cancel">Cancel</button><button class="btn btn-primary" data-x="ok" style="background:var(--red);border-color:var(--red)">Delete job</button>`, true);
  $("#modal-foot").onclick = async (e) => {
    const x = e.target.closest("[data-x]")?.dataset.x;
    if (x === "cancel") closeModal();
    if (x === "ok") { await call("delete_job", { id: job.id }); closeModal(); toast("Job deleted"); }
  };
}

// ---------------------------------------------------------------------------
// Connections (remote services) and locations
// ---------------------------------------------------------------------------
const KINDS = {
  sftp: { label: "SFTP", desc: "Servers and NAS boxes over SSH", cls: "k-ink", port: 22 },
  ftps: { label: "FTPS", desc: "FTP with TLS encryption", cls: "k-blue", port: 21 },
  ftp: { label: "FTP", desc: "Classic FTP — not encrypted", cls: "k-tan", port: 21 },
  webdav: { label: "WebDAV", desc: "Nextcloud, ownCloud, NAS WebDAV", cls: "k-purple" },
  s3: { label: "S3", desc: "Amazon S3, Backblaze B2, Wasabi, R2, MinIO", cls: "k-red" },
  imap: { label: "Email (IMAP)", desc: "Sync a mailbox — Fastmail, iCloud, Yahoo, self-hosted", cls: "k-green", port: 993 },
  gdrive: { label: "Google Drive", desc: "Sign in with your Google account", cls: "k-yellow", oauth: true, soon: true },
  dropbox: { label: "Dropbox", desc: "Sign in with your Dropbox account", cls: "k-blue", oauth: true, soon: true },
  onedrive: { label: "OneDrive", desc: "Personal, Work or School account", cls: "k-purple", oauth: true, soon: true },
};

// Service icons: every one is drawn in a 24×24 box and shown inside the same white tile
// (.kind-ico), so they share proportion and background everywhere.
const KIND_ICON = {
  gdrive: '<svg viewBox="0 0 87.3 78"><path d="m6.6 66.85 3.85 6.65c.8 1.4 1.95 2.5 3.3 3.3l13.75-23.8h-27.5c0 1.55.4 3.1 1.2 4.5z" fill="#0066da"/><path d="m43.65 25-13.75-23.8c-1.35.8-2.5 1.9-3.3 3.3l-25.4 44a9.06 9.06 0 0 0-1.2 4.5h27.5z" fill="#00ac47"/><path d="m73.55 76.8c1.35-.8 2.5-1.9 3.3-3.3l1.6-2.75 7.65-13.25c.8-1.4 1.2-2.95 1.2-4.5h-27.502l5.852 11.5z" fill="#ea4335"/><path d="m43.65 25 13.75-23.8c-1.35-.8-2.9-1.2-4.5-1.2h-18.5c-1.6 0-3.15.45-4.5 1.2z" fill="#00832d"/><path d="m59.8 53h-32.3l-13.75 23.8c1.35.8 2.9 1.2 4.5 1.2h50.8c1.6 0 3.15-.45 4.5-1.2z" fill="#2684fc"/><path d="m73.4 26.5-12.7-22c-.8-1.4-1.95-2.5-3.3-3.3l-13.75 23.8 16.15 28h27.45c0-1.55-.4-3.1-1.2-4.5z" fill="#ffba00"/></svg>',
  dropbox: '<svg viewBox="0 0 24 24"><path fill="#0061FF" d="M6 1.8 0 5.6l6 3.8 6-3.8zm12 0-6 3.8 6 3.8 6-3.8zM0 13.2 6 17l6-3.8-6-3.8zm18-3.8-6 3.8 6 3.8 6-3.8zM6 18.3l6 3.9 6-3.9-6-3.8z"/></svg>',
  onedrive: '<svg viewBox="1 1.5 22 22"><defs><linearGradient id="sk-od" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#28A8EA"/><stop offset="1" stop-color="#0364B8"/></linearGradient></defs><path fill="#0364B8" d="M9.2 9.6a6 6 0 0 1 11.1 1.9 4 4 0 0 1-.3 7.5H14z"/><path fill="url(#sk-od)" d="M6.6 19.5h10.9a4.1 4.1 0 0 0 .4-8.2 5.6 5.6 0 0 0-10.6-1.2A4.7 4.7 0 0 0 6.6 19.5z"/></svg>',
  s3: '<svg viewBox="0 0 24 24"><path fill="#E25444" d="M3.5 6.2 12 2.5l8.5 3.7-1.9 13.4c-.2 1.1-3 2-6.6 2s-6.4-.9-6.6-2z"/><ellipse cx="12" cy="6.2" rx="8.5" ry="2.6" fill="#F58536"/><path fill="#fff" opacity=".9" d="M7.6 11.5c1.3.5 2.8.7 4.4.7s3.1-.2 4.4-.7l-.2 1.5c-1.2.4-2.6.6-4.2.6s-3-.2-4.2-.6z"/></svg>',
  webdav: '<svg viewBox="0 0 24 24" style="fill:none;stroke:#5a2dde;stroke-width:2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9.2"/><path d="M2.8 12h18.4M12 2.8c2.5 2.6 3.7 5.6 3.7 9.2s-1.2 6.6-3.7 9.2c-2.5-2.6-3.7-5.6-3.7-9.2s1.2-6.6 3.7-9.2z"/></svg>',
  sftp: '<svg viewBox="0 0 24 24" style="fill:none;stroke:#0a1013;stroke-width:2" stroke-linecap="round" stroke-linejoin="round"><rect x="2.5" y="3.5" width="19" height="15" rx="3"/><path d="M6.5 8.5l3 2.5-3 2.5M11.5 14h5"/><path d="M8 21.5h8"/></svg>',
  ftps: '<svg viewBox="0 0 24 24" style="fill:none;stroke:#0a7ff5;stroke-width:2" stroke-linecap="round" stroke-linejoin="round"><rect x="2.5" y="3" width="15" height="6.5" rx="2"/><rect x="2.5" y="12" width="9" height="6.5" rx="2"/><path d="M6 6.2h.01M6 15.2h.01"/><rect x="14" y="15" width="8" height="6" rx="1.5" fill="#0a7ff5"/><path d="M15.8 15v-1.6a2.2 2.2 0 0 1 4.4 0V15"/></svg>',
  ftp: '<svg viewBox="0 0 24 24" style="fill:none;stroke:#8a7560;stroke-width:2" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="3.5" width="18" height="7" rx="2"/><rect x="3" y="13.5" width="18" height="7" rx="2"/><path d="M7 7h.01M7 17h.01M11 7h6M11 17h6"/></svg>',
  imap: '<svg viewBox="0 0 24 24" style="fill:none;stroke:#1f8f4e;stroke-width:2" stroke-linecap="round" stroke-linejoin="round"><rect x="2.5" y="4.5" width="19" height="15" rx="2.5"/><path d="M3.5 6.5l8.5 6 8.5-6"/></svg>',
};
const ICON_UNKNOWN = '<svg viewBox="0 0 24 24" style="fill:none;stroke:#a8937a;stroke-width:2" stroke-linecap="round"><path d="M7 18h10a4 4 0 0 0 .5-8A6 6 0 0 0 6 9.5 4.3 4.3 0 0 0 7 18z"/></svg>';
/** The service icon in its tile. size: "sm" (20px), "md" (32px) or "lg" (40px). */
const kindIcon = (kind, size = "md") => `<span class="kind-ico ${size}" title="${esc((KINDS[kind] || {}).label || "Remote")}">${KIND_ICON[kind] || ICON_UNKNOWN}</span>`;
ICON.cloud = '<svg viewBox="0 0 24 24"><path d="M7 18h10a4 4 0 0 0 .5-8A6 6 0 0 0 6 9.5 4.3 4.3 0 0 0 7 18z"/></svg>';
ICON.server = '<svg viewBox="0 0 24 24"><rect x="3" y="4" width="18" height="7" rx="2"/><rect x="3" y="13" width="18" height="7" rx="2"/><path d="M7 7.5h.01M7 16.5h.01"/></svg>';
ICON.chev = '<svg viewBox="0 0 24 24"><path d="M9 6l6 6-6 6"/></svg>';
ICON.up = '<svg viewBox="0 0 24 24"><path d="M12 19V5M6 11l6-6 6 6"/></svg>';

const conns = () => (snap && snap.connections) || [];
const connById = (id) => conns().find((c) => c.id === id);
const kindOf = (c) => KINDS[c && c.kind] || { label: "Remote", cls: "k-tan" };

function parseLoc(s) {
  s = String(s || "").trim();
  if (!s.startsWith("remote://")) return { remote: false, path: s };
  const rest = s.slice(9);
  const i = rest.indexOf("/");
  return { remote: true, conn: i < 0 ? rest : rest.slice(0, i), path: i < 0 ? "" : rest.slice(i + 1).replace(/^\/+|\/+$/g, "") };
}
const remoteLoc = (conn, path) => `remote://${conn}/${String(path || "").replace(/^\/+|\/+$/g, "")}`;

/** Friendly text for a job side, e.g. "My NAS (SFTP) › backup/docs". */
function locLabel(s) {
  const l = parseLoc(s);
  if (!l.remote) return l.path;
  const c = connById(l.conn);
  if (!c) return "Missing connection";
  return `${c.name} (${kindOf(c).label}) › ${l.path || "top level"}`;
}
function connHost(c) {
  if (KINDS[c.kind] && KINDS[c.kind].oauth) return c.options && c.options.account ? c.options.account : "Signed in";
  if (c.kind === "s3") return `${(c.options && c.options.bucket) || "bucket"} · ${c.host || "Amazon S3"}`;
  return c.username ? `${c.username}@${c.host}` : c.host;
}

function renderConnectionsCard() {
  const list = conns();
  return `
    <div class="scard wide" id="conn-card">
      <div class="scard-head"><i class="i-purple">${ICON.cloud}</i><h3>Connections</h3>
        <button class="btn btn-sm" data-conn-add style="margin-left:auto">${ICON.plus} Add connection</button></div>
      <div class="muted">Servers and cloud services Skink Sync can sync with. Passwords and sign-ins are kept in your system's secure keychain, never in Skink Sync's own files.</div>
      ${list.length ? `<div class="conn-list">${list.map((c) => `
        <div class="conn-row">
          ${kindIcon(c.kind, "md")}
          <div class="conn-main"><b>${esc(c.name)}</b><span class="muted">${esc(kindOf(c).label)} · ${esc(connHost(c))}</span></div>
          <button class="btn btn-sm" data-conn-edit="${esc(c.id)}">${ICON.edit} Edit</button>
          <button class="btn btn-sm btn-ghost" data-conn-del="${esc(c.id)}" title="Remove connection">${ICON.trash}</button>
        </div>`).join("")}</div>`
        : `<div class="conn-empty">No connections yet. Add an SFTP or FTP server, WebDAV, S3 storage, Google Drive, Dropbox or OneDrive — then pick it as a location when you create a job.</div>`}
    </div>`;
}

function connField(name, label, value, opts = {}) {
  const type = opts.type || "text";
  return `<div class="field"><label>${label}</label><input class="input" name="${name}" type="${type}" value="${esc(value ?? "")}"
    placeholder="${esc(opts.ph || "")}" ${opts.auto === false ? 'autocomplete="off"' : ""} spellcheck="false" />${opts.hint ? `<span class="hint">${opts.hint}</span>` : ""}</div>`;
}

function editConnection(existing, onSaved, kind = "") {
  const c = structuredClone(existing || { id: "", name: "", kind, host: "", port: 0, username: "", options: {} });
  c.options = c.options || {};
  const saved = !!existing;
  const pwPh = saved ? "•••••••• (saved — leave empty to keep)" : "";

  const fields = () => {
    const k = c.kind;
    const o = c.options;
    if (!k) return "";
    if (KINDS[k].oauth && KINDS[k].soon) {
      return `<div class="oauth-box soon-box">
        <div class="soon-head">${kindIcon(k, "lg")}<div><b>${esc(KINDS[k].label)} — coming soon</b>
          <div class="muted">Direct ${esc(KINDS[k].label)} sign-in isn't ready yet. For now you can sync its folder on this computer (point a job at it), or connect over SFTP, WebDAV or S3.</div></div></div>
        <button class="btn btn-primary" data-x="request-provider" data-prov="${esc(KINDS[k].label)}">Request ${esc(KINDS[k].label)}</button>
      </div>`;
    }
    if (KINDS[k].oauth) {
      const acc = o.account;
      return `${connField("name", "Name", c.name, { ph: `My ${KINDS[k].label}` })}
        <div class="oauth-box">
          ${acc ? `<div><b>Signed in</b> as ${esc(acc)}</div>` : `<div class="muted">Your browser opens so you can sign in and allow access. Skink Sync never sees your password.</div>`}
          <button class="btn btn-primary" data-x="oauth">${acc ? "Sign in again" : `Sign in with ${esc(KINDS[k].label)}`}</button>
          <div id="oauth-wait" class="muted" hidden>Waiting for you to finish signing in in your browser… <button class="btn btn-sm" data-x="oauth-cancel">Cancel</button></div>
        </div>`;
    }
    if (k === "s3") return `
      ${connField("name", "Name", c.name, { ph: "e.g. Backblaze backups" })}
      <div class="grid2">${connField("bucket", "Bucket", o.bucket, { ph: "my-backups" })}${connField("region", "Region", o.region, { ph: "us-east-1" })}</div>
      ${connField("host", "Endpoint URL", c.host, { ph: "Leave empty for Amazon S3", hint: "e.g. https://s3.eu-central-003.backblazeb2.com, https://&lt;account&gt;.r2.cloudflarestorage.com, http://nas.local:9000" })}
      <div class="grid2">${connField("username", "Access key ID", c.username, { auto: false })}${connField("password", "Secret access key", "", { type: "password", ph: pwPh, auto: false })}</div>
      ${toggle("path_style", "Path-style addresses", "Needed by MinIO and many NAS or self-hosted S3 servers.", o.path_style === "1")}`;
    if (k === "webdav") return `
      ${connField("name", "Name", c.name, { ph: "e.g. Nextcloud" })}
      ${connField("host", "WebDAV address", c.host, { ph: "https://cloud.example.com/remote.php/dav/files/kim/" })}
      <div class="grid2">${connField("username", "User name", c.username, { auto: false })}${connField("password", "Password", "", { type: "password", ph: pwPh, auto: false })}</div>
      <div class="hint">Tip: for Nextcloud use an app password (Settings → Security).</div>`;
    if (k === "imap") return `
      ${connField("name", "Name", c.name, { ph: "e.g. Fastmail" })}
      <div class="grid2 host-port">${connField("host", "IMAP server", c.host, { ph: "imap.fastmail.com" })}${connField("port", "Port", c.port || "", { type: "number", ph: "993" })}</div>
      <div class="grid2">${connField("username", "Email address", c.username, { auto: false })}${connField("password", "Password or app password", "", { type: "password", ph: pwPh, auto: false })}</div>
      <div class="hint">Gmail and Outlook need an app password or OAuth (coming later). Fastmail, iCloud, Yahoo and most servers work with an app-specific password today. Pick which mailboxes to sync when you add this to a job.</div>
      ${toggle("insecure", "Allow self-signed certificate", "Only for a mail server on your own network with a self-signed certificate.", o.insecure === "1")}`;
    const port = c.port || "";
    return `
      ${connField("name", "Name", c.name, { ph: k === "sftp" ? "e.g. Home NAS" : "e.g. Web host" })}
      <div class="grid2 host-port">${connField("host", "Server", c.host, { ph: "nas.local or 192.168.1.20" })}${connField("port", "Port", port, { type: "number", ph: String(KINDS[k].port) })}</div>
      <div class="grid2">${connField("username", "User name", c.username, { auto: false })}${connField("password", k === "sftp" ? "Password or key passphrase" : "Password", "", { type: "password", ph: pwPh, auto: false })}</div>
      ${k === "sftp" ? connField("key_file", "Private key file (optional)", o.key_file, { ph: "C:\\Users\\you\\.ssh\\id_ed25519", hint: "Leave empty to log in with the password." }) : ""}
      ${k === "ftps" ? toggle("implicit", "Implicit TLS", "Only for servers that use the old port-990 style. Most need this off.", o.implicit === "1") : ""}
      ${k === "ftp" ? `<div class="form-warn">FTP sends your password and files unencrypted. Use FTPS or SFTP if the server supports it.</div>` : ""}`;
  };

  const body = () => `
    <div id="conn-err"></div>
    ${saved ? "" : `<div class="section"><h4>Type</h4><div class="kind-grid">${Object.entries(KINDS).map(([k, v]) => `
      <div class="choice kind ${c.kind === k ? "sel" : ""}" data-kind="${k}"><b>${kindIcon(k, "lg")} ${esc(v.label)}${v.soon ? ` <span class="soon-pill">Soon</span>` : ""}</b><span>${esc(v.desc)}</span></div>`).join("")}</div>
      <button class="btn btn-sm link-btn" data-x="request-provider">Need a provider that isn't here? Request it</button></div>`}
    <div class="section" id="conn-fields">${c.kind ? fields() : `<div class="muted">Choose what you want to connect to.</div>`}</div>
    <div id="conn-test"></div>`;
  const foot = () => {
    const oauth = c.kind && KINDS[c.kind].oauth;
    return `<button class="btn" data-x="cancel">Cancel</button>
      ${c.kind && !oauth ? `<button class="btn" data-x="test">${ICON.check} Test connection</button>` : ""}
      ${c.kind && (!oauth || saved) ? `<button class="btn btn-primary" data-x="save">${saved ? "Save" : "Add connection"}</button>` : ""}`;
  };
  modal(saved ? `Edit ${kindOf(c).label} connection` : "Add a connection", body(), foot());
  const B = $("#modal-body");
  const redraw = () => { B.innerHTML = body(); $("#modal-foot").innerHTML = foot(); };

  const read = () => {
    const v = (n) => $(`[name="${n}"]`, B);
    const out = structuredClone(c);
    out.name = v("name") ? v("name").value.trim() : out.name;
    for (const f of ["host", "username"]) if (v(f)) out[f] = v(f).value.trim();
    if (v("port")) out.port = +v("port").value || 0;
    if (!out.name && out.kind) out.name = out.kind === "s3" ? (out.options.bucket || "S3") : (out.host ? out.host.replace(/^\w+:\/\//, "").split(/[/:]/)[0] : KINDS[out.kind].label);
    for (const f of ["bucket", "region", "key_file"]) if (v(f)) out.options[f] = v(f).value.trim();
    for (const f of ["path_style", "implicit"]) if (v(f)) out.options[f] = v(f).checked ? "1" : "";
    const pw = v("password") ? v("password").value : "";
    const secret = c.kind === "s3" ? { secret_key: pw } : { password: pw };
    return { conn: out, secret };
  };
  const showErr = (e) => { $("#conn-err").innerHTML = `<div class="form-error">${esc(e)}</div>`; B.scrollTop = 0; };

  const act = async (e) => {
    const x = e.target.closest("[data-x]")?.dataset.x;
    if (!x) return;
    if (x === "cancel") { if (c.kind && KINDS[c.kind].oauth && !KINDS[c.kind].soon) call("cancel_cloud_sign_in"); return closeModal(); }
    if (x === "oauth-cancel") return call("cancel_cloud_sign_in");
    if (x === "request-provider") {
      const prov = e.target.closest("[data-prov]")?.dataset.prov || "";
      openLink(mailto("Skink Sync — cloud provider request",
        `I'd like Skink Sync to support this cloud provider:\n\n${prov || "(which provider?)"}\n\nMy account there (optional):\n\n—\n${sysInfo()}`));
      return;
    }
    const btn = e.target.closest("button");
    if (x === "test") {
      const { conn, secret } = read();
      $("#conn-test").innerHTML = `<div class="test-box muted">Connecting…</div>`;
      btn.disabled = true;
      try {
        const dirs = await api.invoke("test_connection", { connection: conn, secret });
        $("#conn-test").innerHTML = `<div class="test-box ok">${ICON.check} <b>Connected.</b> ${dirs.length ? `Folders at the top: ${esc(dirs.slice(0, 8).join(", "))}${dirs.length > 8 ? "…" : ""}` : "The top level is empty."}</div>`;
      } catch (err) {
        $("#conn-test").innerHTML = `<div class="test-box bad">${ICON.alert} ${esc(err)}</div>`;
      }
      btn.disabled = false;
    }
    if (x === "save") {
      const { conn, secret } = read();
      if (!conn.host && !KINDS[conn.kind].oauth && conn.kind !== "s3") return showErr(conn.kind === "webdav" ? "Enter the WebDAV address" : "Enter the server name");
      if (conn.kind === "s3" && !conn.options.bucket) return showErr("Enter the bucket name");
      btn.disabled = true;
      try {
        const out = await api.invoke("save_connection", { connection: conn, secret });
        closeModal();
        toast(saved ? "Connection saved" : `${out.name} added`);
        if (onSaved) onSaved(out);
      } catch (err) { showErr(err); btn.disabled = false; }
    }
    if (x === "oauth") {
      const { conn } = read();
      btn.disabled = true;
      $("#oauth-wait").hidden = false;
      try {
        const out = await api.invoke("connect_cloud", { kind: conn.kind, name: conn.name || `My ${KINDS[conn.kind].label}`, id: conn.id || null });
        closeModal();
        toast(`${out.name} connected`);
        if (onSaved) onSaved(out);
      } catch (err) {
        if ($("#oauth-wait")) $("#oauth-wait").hidden = true;
        btn.disabled = false;
        showErr(err);
      }
    }
  };
  $("#modal-foot").onclick = act;
  B.onclick = (e) => {
    if (e.target.closest("[data-x]")) return act(e);
    const k = e.target.closest("[data-kind]");
    if (k && !saved) {
      Object.assign(c, read().conn);
      c.kind = k.dataset.kind;
      redraw();
      const first = $('[name="host"]', B) || $('[name="name"]', B);
      if (first) first.focus();
    }
  };
}

function confirmDeleteConnection(c) {
  modal("Remove connection?", `<p>“${esc(c.name)}” and its saved password or sign-in will be removed from this computer. <b>No files are deleted</b> on the server.</p>`,
    `<button class="btn" data-x="cancel">Cancel</button><button class="btn btn-primary" data-x="ok" style="background:var(--red);border-color:var(--red)">Remove</button>`, true);
  $("#modal-foot").onclick = async (e) => {
    const x = e.target.closest("[data-x]")?.dataset.x;
    if (x === "cancel") closeModal();
    if (x === "ok") {
      try { await api.invoke("delete_connection", { id: c.id }); closeModal(); toast("Connection removed"); }
      catch (err) { $("#modal-body").insertAdjacentHTML("afterbegin", `<div class="form-error">${esc(err)}</div>`); }
    }
  };
}

$("#view-settings").addEventListener("click", (e) => {
  if (e.target.closest("[data-conn-add]")) return editConnection(null, () => renderSettings());
  const ed = e.target.closest("[data-conn-edit]");
  if (ed) { const c = connById(ed.dataset.connEdit); if (c) editConnection(c, () => renderSettings()); }
  const del = e.target.closest("[data-conn-del]");
  if (del) { const c = connById(del.dataset.connDel); if (c) confirmDeleteConnection(c); }
  const priv = e.target.closest("[data-priv]")?.dataset.priv;
  if (priv === "logins") confirmForgetLogins();
  if (priv === "erase") confirmEraseData();
});

function confirmForgetLogins() {
  const n = conns().length;
  modal("Forget all connection logins?",
    `<p>Every saved password, key and cloud sign-in is removed from the system keychain${n ? ` (${n} connection${n === 1 ? "" : "s"})` : ""}.</p>
     <p><b>No files are deleted</b>, on this computer or on any server. Jobs that use a server or cloud service are turned off until you reconnect; jobs between local folders keep running.</p>`,
    `<button class="btn" data-x="cancel">Cancel</button><button class="btn btn-danger" data-x="ok">${ICON.lock} Forget logins</button>`, true);
  $("#modal-foot").onclick = async (e) => {
    const x = e.target.closest("[data-x]")?.dataset.x;
    if (x === "cancel") return closeModal();
    if (x === "ok") {
      try { const got = await api.invoke("forget_logins"); closeModal(); toast(got ? `Forgot ${got} login${got === 1 ? "" : "s"}` : "No saved logins"); renderSettings(); }
      catch (err) { $("#modal-body").insertAdjacentHTML("afterbegin", `<div class="form-error">${esc(err)}</div>`); }
    }
  };
}

function confirmEraseData() {
  modal("Erase all Skink Sync data?",
    `<p>This removes <b>everything Skink Sync keeps on this computer</b>: all connection logins, every job and setting, and your licence.</p>
     <p>Your actual files and any kept versions beside them are <b>not touched</b>. Skink Sync will close and start fresh, as if newly installed — you'll need to activate your licence again.</p>
     <label class="erase-confirm"><input type="checkbox" id="erase-ack" /> I understand this can't be undone.</label>`,
    `<button class="btn" data-x="cancel">Cancel</button><button class="btn btn-danger" data-x="ok" disabled>${ICON.trash} Erase everything</button>`, true);
  const okBtn = () => $('[data-x="ok"]', $("#modal-foot"));
  $("#modal-body").onchange = (e) => { if (e.target.id === "erase-ack") okBtn().disabled = !e.target.checked; };
  $("#modal-foot").onclick = async (e) => {
    const x = e.target.closest("[data-x]")?.dataset.x;
    if (x === "cancel") return closeModal();
    if (x === "ok") {
      e.target.disabled = true;
      $("#modal-body").innerHTML = `<div class="center"><div class="spinner"></div><div class="muted">Erasing and closing…</div></div>`;
      try { await api.invoke("erase_all_data"); } catch (err) { toast(String(err), true); }
    }
  };
}

/**
 * Location field for the job editor: a folder on this computer, or a folder on a connection
 * picked with an inline browser. Keeps the real value in a hidden input `name`.
 */
function locField(side, value) {
  return `<div class="loc" data-side="${side}">
    <input type="hidden" name="${side}" value="${esc(value)}" />
    <div class="loc-body"></div>
    <div class="rbrowser" hidden></div>
  </div>`;
}

function renderLoc(box) {
  const input = $("input[type=hidden]", box);
  const l = parseLoc(input.value);
  const body = $(".loc-body", box);
  if (l.remote) {
    const c = connById(l.conn);
    body.innerHTML = `<div class="loc-chip ${c ? "" : "missing"}">
        ${kindIcon(c && c.kind, "sm")}
        <span class="loc-text" title="${esc(locLabel(input.value))}"><b>${esc(c ? c.name : "Missing connection")}</b> › ${esc(l.path || "top level")}</span>
        <button class="btn btn-sm" data-loc="browse">Change</button>
        <button class="btn btn-sm btn-ghost" data-loc="clear" title="Use a folder on this computer instead">${ICON.x}</button>
      </div>`;
  } else {
    body.innerHTML = `<div class="row">
        <input class="input loc-input" placeholder="Choose a folder…" value="${esc(l.path)}" />
        <button class="btn" data-loc="pick" title="Folder on this computer">${ICON.folder}</button>
        <button class="btn" data-loc="browse" title="Folder on a server or cloud service">${ICON.cloud}</button>
      </div>`;
    $(".loc-input", body).oninput = (e) => { input.value = e.target.value; };
  }
}

/** Step 1 of picking a remote location: an existing connection, or a new one of any type. */
function openServices(box) {
  const rb = $(".rbrowser", box);
  const list = conns();
  rb.hidden = false;
  rb.dataset.conn = ""; rb.dataset.path = "";
  rb.innerHTML = `
    ${list.length ? `<div class="rb-title">Your connections</div>
      <div class="svc-grid">${list.map((c) => `<button class="svc" data-rb-conn="${esc(c.id)}">${kindIcon(c.kind, "md")}<span><b>${esc(c.name)}</b><small>${esc(kindOf(c).label)}</small></span></button>`).join("")}</div>` : ""}
    <div class="rb-title">${list.length ? "Add another" : "Choose a cloud service or server"}</div>
    <div class="svc-grid">${Object.entries(KINDS).sort(([, a], [, b]) => (b.oauth ? 1 : 0) - (a.oauth ? 1 : 0)).map(([k, v]) => `<button class="svc" data-rb-new="${k}">${kindIcon(k, "md")}<span><b>${esc(v.label)}${v.soon ? ` <span class="soon-pill">Soon</span>` : ""}</b><small>${esc(v.desc)}</small></span></button>`).join("")}</div>
    <div class="rb-foot"><button class="btn btn-sm link-btn" data-rb="request">Need another provider? Request it</button><span style="flex:1"></span><button class="btn btn-sm" data-rb="close">Cancel</button></div>`;
}

async function openBrowser(box, connId, path) {
  const rb = $(".rbrowser", box);
  const list = conns();
  if (!connById(connId)) return openServices(box);
  rb.hidden = false;
  const conn = connById(connId) ? connId : list[0].id;
  path = String(path || "").replace(/^\/+|\/+$/g, "");
  const crumbs = path ? path.split("/") : [];
  rb.innerHTML = `
    <div class="rb-head">
      <button class="btn btn-sm" data-rb="services" title="Choose another service">${ICON.chev} Services</button>
      <select class="input rb-conn">${list.map((c) => `<option value="${esc(c.id)}" ${c.id === conn ? "selected" : ""}>${esc(c.name)} (${esc(kindOf(c).label)})</option>`).join("")}</select>
    </div>
    <div class="rb-crumbs"><button class="crumb" data-rb-path="">Top</button>${crumbs.map((p, i) => `${ICON.chev}<button class="crumb" data-rb-path="${esc(crumbs.slice(0, i + 1).join("/"))}">${esc(p)}</button>`).join("")}</div>
    <div class="rb-list"><div class="muted rb-loading">Loading…</div></div>
    <div class="rb-foot">
      <button class="btn btn-sm" data-rb="mkdir">${ICON.plus} New folder</button>
      <span style="flex:1"></span>
      <button class="btn btn-sm" data-rb="close">Cancel</button>
      <button class="btn btn-sm btn-primary" data-rb="use">Use “${esc(crumbs[crumbs.length - 1] || "top level")}”</button>
    </div>`;
  rb.dataset.conn = conn;
  rb.dataset.path = path;
  $(".rb-conn", rb).onchange = (e) => openBrowser(box, e.target.value, "");
  try {
    const dirs = await api.invoke("browse_remote", { conn, path });
    if (rb.dataset.conn !== conn || rb.dataset.path !== path) return; // navigated meanwhile
    $(".rb-list", rb).innerHTML = (path ? `<button class="rb-item up" data-rb-path="${esc(crumbs.slice(0, -1).join("/"))}">${ICON.up} Up</button>` : "") +
      (dirs.length ? dirs.map((d) => `<button class="rb-item" data-rb-path="${esc(path ? path + "/" + d : d)}">${ICON.folder} ${esc(d)}</button>`).join("")
        : `<div class="muted rb-loading">No folders here.</div>`);
  } catch (err) {
    $(".rb-list", rb).innerHTML = `<div class="test-box bad">${ICON.alert} ${esc(err)}</div>`;
  }
}

/** Draws the location fields in `B` and returns the click handler the caller must forward to. */
function wireLocations(B, onPicked) {
  B.querySelectorAll(".loc").forEach(renderLoc);
  return async (e) => {
    const box = e.target.closest(".loc");
    if (!box) return;
    const input = $("input[type=hidden]", box);
    const a = e.target.closest("[data-loc]")?.dataset.loc;
    if (a === "pick") {
      const p = await call("pick_folder");
      if (p) { input.value = p; renderLoc(box); onPicked(box.dataset.side, p); }
      return;
    }
    if (a === "browse") {
      const l = parseLoc(input.value);
      return l.remote ? openBrowser(box, l.conn, l.path) : openServices(box);
    }
    if (a === "clear") { input.value = ""; renderLoc(box); return; }
    const rb = $(".rbrowser", box);
    const pickConn = e.target.closest("[data-rb-conn]");
    if (pickConn) return openBrowser(box, pickConn.dataset.rbConn, "");
    const add = e.target.closest("[data-rb-new]");
    if (add) {
      pushModal();
      return editConnection(null, (out) => {
        // The new connection reaches the UI with the next snapshot; wait for it, then open its folders.
        const t0 = Date.now();
        const go = () => (connById(out.id) || Date.now() - t0 > 3000) ? openBrowser(box, out.id, "") : setTimeout(go, 100);
        go();
      }, add.dataset.rbNew);
    }
    const go = e.target.closest("[data-rb-path]");
    if (go) return openBrowser(box, rb.dataset.conn, go.dataset.rbPath);
    const r = e.target.closest("[data-rb]")?.dataset.rb;
    if (r === "close") { rb.hidden = true; rb.innerHTML = ""; }
    if (r === "request") return openLink(mailto("Skink Sync — cloud provider request",
      `I'd like Skink Sync to support this cloud provider:\n\n(which provider?)\n\nMy account there (optional):\n\n—\n${sysInfo()}`));
    if (r === "services") return openServices(box);
    if (r === "use") {
      input.value = remoteLoc(rb.dataset.conn, rb.dataset.path);
      rb.hidden = true; rb.innerHTML = "";
      renderLoc(box);
      onPicked(box.dataset.side, input.value);
    }
    if (r === "mkdir") {
      $(".rb-foot", rb).innerHTML = `<input class="input rb-new" placeholder="New folder name" spellcheck="false" />
        <button class="btn btn-sm" data-rb="mkdir-cancel">Cancel</button><button class="btn btn-sm btn-primary" data-rb="mkdir-ok">Create</button>`;
      $(".rb-new", rb).focus();
      $(".rb-new", rb).onkeydown = (k) => { if (k.key === "Enter") { k.preventDefault(); $("[data-rb=mkdir-ok]", rb).click(); } };
      return;
    }
    if (r === "mkdir-cancel") return openBrowser(box, rb.dataset.conn, rb.dataset.path);
    if (r === "mkdir-ok") {
      const name = $(".rb-new", rb).value.trim();
      if (!name) return;
      if (/[\\/]/.test(name)) return toast("A folder name can't contain / or \\", true);
      const p = rb.dataset.path ? `${rb.dataset.path}/${name}` : name;
      try { await api.invoke("create_remote_dir", { conn: rb.dataset.conn, path: p }); openBrowser(box, rb.dataset.conn, p); }
      catch (err) { toast(String(err), true); }
    }
  };
}

// ---------------------------------------------------------------------------
// Job editor
// ---------------------------------------------------------------------------
const DEFAULT_JOB = {
  id: "", name: "", left: "", right: "", mode: "two_way", enabled: true, watch: true,
  schedule: { interval_minutes: 15, daily_at: "" },
  filters: { exclude: ["Thumbs.db", "desktop.ini", ".DS_Store", "~$*", "*.tmp", "*.crdownload", "*.part"], include: [], max_size_mb: 0, modified_within_days: 0 },
  verify: true, delta: true, versioning: { enabled: true, keep: 10, max_age_days: 30 }, conflict: "keep_both",
};

function editJob(job) {
  const j = structuredClone(job ? (({ status, ...rest }) => rest)(job) : DEFAULT_JOB);
  const intervals = [[0, "Off"], [1, "Every minute"], [2, "Every 2 minutes"], [5, "Every 5 minutes"], [15, "Every 15 minutes"], [30, "Every 30 minutes"], [60, "Every hour"], [180, "Every 3 hours"], [360, "Every 6 hours"], [1440, "Once a day"]];
  if (!intervals.some(([v]) => v === j.schedule.interval_minutes)) intervals.push([j.schedule.interval_minutes, `Every ${j.schedule.interval_minutes} minutes`]);
  const body = `
    <div id="job-err"></div>
    <div class="section">
      <div class="field"><label>Name</label><input class="input" name="name" placeholder="e.g. Documents Backup" value="${esc(j.name)}" /></div>
      <div class="locs">
        <div class="field"><label id="l-left">Left folder</label>${locField("left", j.left)}</div>
        <div class="field"><label id="l-right">Right folder</label>${locField("right", j.right)}</div>
      </div>
      <div class="hint">Pick a folder on this computer (${ICON.folder} — also external drives, network shares and cloud-drive folders) or on a server or cloud service (${ICON.cloud} — SFTP, FTP, WebDAV, S3, Google Drive, Dropbox, OneDrive).</div>
    </div>
    <div class="section">
      <h4>How files move</h4>
      <div class="grid3">${Object.entries(MODES).map(([k, m]) => `
        <div class="choice ${j.mode === k ? "sel" : ""}" data-mode="${k}"><b>${ICON[m.icon]} ${m.label}</b><span>${m.desc}</span></div>`).join("")}</div>
      <div class="field" id="conflict-field" style="margin-top:14px">
        <label>When a file changed on both sides</label>
        <select class="input" name="conflict">${Object.entries(CONFLICTS).map(([k, v]) => `<option value="${k}" ${j.conflict === k ? "selected" : ""}>${v}</option>`).join("")}</select>
      </div>
    </div>
    <div class="section">
      <h4>Automation</h4>
      ${toggle("watch", "Real-time monitoring", "Folders on this computer sync within seconds of a change.", j.watch)}
      <div class="grid2" style="margin-top:8px">
        <div class="field"><label>Periodic check</label>
          <select class="input" name="interval">${intervals.map(([v, n]) => `<option value="${v}" ${j.schedule.interval_minutes === v ? "selected" : ""}>${n}</option>`).join("")}</select>
          <span class="hint">How often to look for changes on servers and cloud services, which can't report them instantly. Also catches anything monitoring misses.</span></div>
        <div class="field"><label>Also run daily at</label><input class="input" type="time" name="daily_at" value="${esc(j.schedule.daily_at)}" />
          <span class="hint">Optional — handy for large overnight backups.</span></div>
      </div>
    </div>
    <div class="section">
      <h4>Integrity &amp; efficiency</h4>
      ${toggle("verify", "Verify every copy", "Re-read each transferred file and compare BLAKE3 checksums with the source. Mismatches are retried.", j.verify)}
      ${toggle("delta", "Block-level transfers", "For large files only the changed blocks are written. Interrupted transfers resume.", j.delta)}
    </div>
    <div class="section">
      <h4>Versioning</h4>
      ${toggle("versioning", "Keep previous versions", "Replaced and deleted files are kept in a hidden .skink-versions folder so you can restore them.", j.versioning.enabled)}
      <div class="grid2" style="margin-top:8px" id="ver-opts">
        <div class="field"><label>Versions per file</label><input class="input" type="number" min="0" name="keep" value="${j.versioning.keep}" /><span class="hint">0 = unlimited</span></div>
        <div class="field"><label>Delete versions after (days)</label><input class="input" type="number" min="0" name="max_age_days" value="${j.versioning.max_age_days}" /><span class="hint">0 = keep forever</span></div>
      </div>
    </div>
    <div class="section">
      <h4>Filters</h4>
      <div class="grid2">
        <div class="field"><label>Exclude</label><textarea class="input" name="exclude" rows="4">${esc(j.filters.exclude.join("\n"))}</textarea>
          <span class="hint">One pattern per line: <code>*.tmp</code>, <code>node_modules</code>, <code>Projects/Archive/**</code></span></div>
        <div class="field"><label>Only include</label><textarea class="input" name="include" rows="4" placeholder="Everything">${esc(j.filters.include.join("\n"))}</textarea>
          <span class="hint">Leave empty to include everything, e.g. <code>*.docx</code></span></div>
      </div>
      <div class="grid2">
        <div class="field"><label>Skip files larger than (MB)</label><input class="input" type="number" min="0" name="max_size_mb" value="${j.filters.max_size_mb}" /><span class="hint">0 = no limit</span></div>
        <div class="field"><label>Only files modified in the last (days)</label><input class="input" type="number" min="0" name="modified_within_days" value="${j.filters.modified_within_days}" /><span class="hint">0 = any age</span></div>
      </div>
    </div>
    <div class="section">${toggle("enabled", "Job enabled", "Disabled jobs keep their settings but never run.", j.enabled)}</div>`;
  modal(job ? "Edit job" : "New job", body, `<button class="btn" data-x="cancel">Cancel</button><button class="btn" data-x="preview" title="See what the next sync would copy, delete and rename — nothing is changed">${ICON.eye} Preview</button><button class="btn btn-primary" data-x="save">${job ? "Save changes" : "Create job"}</button>`);
  const B = $("#modal-body");
  const locClick = wireLocations(B, (side, value) => {
    const name = $('[name="name"]', B);
    if (name.value || side !== "left") return;
    const l = parseLoc(value);
    name.value = (l.path || "").split(/[\\/]/).filter(Boolean).pop() || (l.remote ? (connById(l.conn) || {}).name || "" : "");
  });

  const sync = () => {
    const two = j.mode === "two_way";
    $("#l-left").textContent = two ? "Left folder" : "Source folder";
    $("#l-right").textContent = two ? "Right folder" : "Destination folder";
    $("#conflict-field").hidden = !two;
    $("#ver-opts").style.opacity = $('[name="versioning"]', B).checked ? 1 : 0.45;
  };
  sync();

  B.onclick = async (e) => {
    const c = e.target.closest("[data-mode]");
    if (c) {
      j.mode = c.dataset.mode;
      B.querySelectorAll("[data-mode]").forEach((x) => x.classList.toggle("sel", x === c));
      sync();
    }
    locClick(e);
  };
  B.onchange = sync;

  $("#modal-foot").onclick = async (e) => {
    const x = e.target.closest("[data-x]")?.dataset.x;
    if (x === "cancel") return closeModal();
    if (x === "preview") return showPreview(collect(), true);
    if (x !== "save") return;
    const out = collect();
    const btn = e.target.closest("button");
    btn.disabled = true;
    try {
      await api.invoke("save_job", { job: out });
      closeModal();
      toast(job ? "Job saved" : "Job created — first sync starting");
    } catch (err) {
      $("#job-err").innerHTML = `<div class="form-error">${esc(err)}</div>`;
      B.scrollTop = 0;
      btn.disabled = false;
    }
  };
  /** The job exactly as the form currently describes it. */
  function collect() {
    const v = (n) => $(`[name="${n}"]`, B);
    const lines = (n) => v(n).value.split("\n").map((s) => s.trim()).filter(Boolean);
    const out = {
      ...j,
      name: v("name").value,
      left: v("left").value,
      right: v("right").value,
      conflict: v("conflict").value,
      watch: v("watch").checked,
      enabled: v("enabled").checked,
      verify: v("verify").checked,
      delta: v("delta").checked,
      schedule: { interval_minutes: +v("interval").value, daily_at: v("daily_at").value },
      versioning: { enabled: v("versioning").checked, keep: +v("keep").value || 0, max_age_days: +v("max_age_days").value || 0 },
      filters: { exclude: lines("exclude"), include: lines("include"), max_size_mb: +v("max_size_mb").value || 0, modified_within_days: +v("modified_within_days").value || 0 },
    };
    return out;
  }
}

// ---------------------------------------------------------------------------
// Preview (dry run): what the next sync would do, without doing it
// ---------------------------------------------------------------------------
/** Cancels the Preview being worked out, if any (closing its dialog any way calls it). */
let previewStop = null;
/** Show a running Preview's progress in its dialog. Called on every snapshot. */
function renderPreviewProgress() {
  const el = $("#prev-prog");
  if (!el || !snap.preview) return;
  const p = snap.preview;
  el.textContent = `${p.phase} \u00b7 ${p.done.toLocaleString()} files checked`;
}
const PREVIEW_ACTIONS = {
  copy_to_right: ["\u2192", "Copy to destination", "ok"],
  copy_to_left: ["\u2190", "Copy to source", "ok"],
  delete_right: ["\u2715", "Remove from destination", "del"],
  delete_left: ["\u2715", "Remove from source", "del"],
  rename_right: ["\u21bb", "Rename at destination", "ren"],
  rename_left: ["\u21bb", "Rename at source", "ren"],
  keep_both: ["\u21c4", "Changed on both sides \u2014 keep both", "warn"],
  conflict: ["?", "Changed on both sides \u2014 you decide", "warn"],
};
/** Open a dry run of `job` (a job config, saved or not). `stacked`: open over the editor and return to it. */
async function showPreview(job, stacked) {
  const two = job.mode === "two_way";
  const L = two ? "left" : "source", R = two ? "right" : "destination";
  const title = `Preview \u2014 ${job.name || "new job"}`;
  if (stacked) pushModal();
  const back = `<button class="btn" data-x="close">${stacked ? "Back to job" : "Close"}</button>`;
  modal(title, `<div class="center"><div class="spinner"></div><div class="muted">Looking at both sides\u2026 nothing will be changed.</div><div class="muted small" id="prev-prog"></div></div>`, back);
  let done = false;
  const stop = () => { if (!done) api.invoke("cancel_preview").catch(() => {}); };
  $("#modal-foot").onclick = (e) => { if (e.target.closest("[data-x=close]")) { stop(); closeModal(); } };
  previewStop = stop;
  let p;
  try {
    p = await api.invoke("preview_job", { job });
  } catch (e) {
    if ($("#modal-title").textContent === title) $("#modal-body").innerHTML = `<div class="form-error">${esc(e)}</div>`;
    return;
  } finally {
    done = true;
    previewStop = null;
  }
  if ($("#modal").hidden || $("#modal-title").textContent !== title) return;
  const label = (a) => (PREVIEW_ACTIONS[a] || ["", a])[1].replace("destination", R).replace("source", L);
  const dels = p.delete_left + p.delete_right;
  const n = (x) => x.toLocaleString();
  const head = p.items.length || p.more
    ? `<p class="muted" style="margin-top:0">If you sync now, Skink Sync will:</p>
       <div class="stats prev-stats">
         ${p.to_right ? `<span>Copy to the ${R}</span><b>${n(p.to_right)}</b>` : ""}
         ${p.to_left ? `<span>Copy to the ${L}</span><b>${n(p.to_left)}</b>` : ""}
         ${p.renames ? `<span>Rename (no re-copy)</span><b>${n(p.renames)}</b>` : ""}
         ${p.delete_right ? `<span>Remove from the ${R}</span><b class="neg">${n(p.delete_right)}</b>` : ""}
         ${p.delete_left ? `<span>Remove from the ${L}</span><b class="neg">${n(p.delete_left)}</b>` : ""}
         ${p.conflicts ? `<span>Changed on both sides</span><b>${n(p.conflicts)}</b>` : ""}
         <span>Data to transfer</span><b>${bytes(p.bytes)}</b>
       </div>
       ${dels && job.versioning && job.versioning.enabled ? `<div class="hint">Removed and replaced files are kept in Versions &amp; recovery, so they can be restored.</div>` : dels ? `<div class="form-error" style="margin:10px 0 0">Version history is off for this job: removed files can't be restored by Skink Sync.</div>` : ""}`
    : `<div class="center"><div class="prev-ok">\u2713</div><b>Already in sync</b><div class="muted">${n(p.files)} files checked \u2014 the next sync has nothing to do.</div></div>`;
  const rows = p.items.map((i) => {
    const [sym, , cls] = PREVIEW_ACTIONS[i.action] || ["", "", ""];
    const path = i.to ? `${esc(i.path)} <span class="muted">\u2192</span> ${esc(i.to)}` : esc(i.path);
    return `<div class="li prev ${cls}"><span class="prev-sym">${sym}</span><div class="grow"><div class="name">${path}</div><div class="muted small">${label(i.action)}</div></div><span class="muted small">${i.size ? bytes(i.size) : ""}</span></div>`;
  }).join("");
  $("#modal-body").innerHTML = head + (rows ? `<div class="list" style="margin-top:12px">${rows}</div>` : "") +
    (p.more ? `<div class="muted small" style="margin-top:8px">\u2026and ${n(p.more)} more.</div>` : "");
  if (!stacked && job.id && (p.items.length || p.more)) {
    $("#modal-foot").innerHTML = back + `<button class="btn btn-primary" data-x="run">Sync now</button>`;
    $("#modal-foot").onclick = async (e) => {
      const x = e.target.closest("[data-x]")?.dataset.x;
      if (x === "close") return closeModal();
      if (x === "run") { closeModal(); await call("run_job", { id: job.id }); toast("Sync started"); }
    };
  }
}

// ---------------------------------------------------------------------------
// Sync quality check
// ---------------------------------------------------------------------------
async function verifyJob(job) {
  modal(`Sync quality — ${job.name}`, `<div class="center"><div class="spinner"></div><div class="muted">Comparing every file on both sides with BLAKE3 checksums…</div></div>`, "", true);
  let r;
  try {
    r = await api.invoke("verify_job", { id: job.id });
  } catch (e) {
    $("#modal-body").innerHTML = `<div class="form-error">${esc(e)}</div>`;
    return;
  }
  if ($("#modal").hidden) return;
  const C = 2 * Math.PI * 45;
  const perfect = !(r.mismatched.length + r.missing_left.length + r.missing_right.length + r.unreadable.length);
  r.score = perfect ? 100 : Math.min(99.9, Math.floor(r.score * 10) / 10);
  const color = perfect ? "var(--green)" : r.score >= 90 ? "var(--yellow)" : "var(--red)";
  const list = (title, arr) => (arr.length ? `<h4 style="margin:14px 0 6px">${title} (${arr.length})</h4><div class="list">${arr.slice(0, 100).map((p) => `<div class="li"><div class="grow name" style="font-weight:500">${esc(p)}</div></div>`).join("")}</div>` : "");
  const twoWay = job.mode === "two_way";
  $("#modal-body").innerHTML = `
    <div class="score">
      <div class="ring"><svg viewBox="0 0 110 110"><circle class="bg" cx="55" cy="55" r="45"/><circle class="fg" cx="55" cy="55" r="45" stroke-dasharray="${C}" stroke-dashoffset="${C * (1 - r.score / 100)}" style="stroke:${color}"/></svg>
        <div class="num">${perfect ? 100 : r.score.toFixed(1)}%</div></div>
      <div>
        <div style="font-weight:700;font-size:16px;margin-bottom:6px">${perfect ? "Both sides are identical" : "Some files are not in sync"}</div>
        <div class="stats">
          <span>Files compared</span><b>${r.checked.toLocaleString()}</b>
          <span>Identical</span><b>${r.matched.toLocaleString()} (${bytes(r.bytes)})</b>
          <span>Different content</span><b>${r.mismatched.length}</b>
          <span>Missing</span><b>${r.missing_right.length + r.missing_left.length}</b>
        </div>
      </div>
    </div>
    ${!perfect ? `<div class="hint">Run “Sync now” to repair these. Differences can also mean files were changed moments ago, or conflicts waiting for you.</div>` : ""}
    ${list("Different content", r.mismatched)}
    ${list(twoWay ? "Only on the left" : "Missing at the destination", r.missing_right)}
    ${list(twoWay ? "Only on the right" : "Extra at the destination", r.missing_left)}
    ${list("Could not be read", r.unreadable)}`;
  $("#modal-foot").innerHTML = `<button class="btn" data-x="close">Close</button>${!perfect ? `<button class="btn btn-primary" data-x="sync">${ICON.sync} Sync now</button>` : ""}`;
  $("#modal-foot").onclick = (e) => {
    const x = e.target.closest("[data-x]")?.dataset.x;
    if (x === "sync") call("run_job", { id: job.id });
    if (x) closeModal();
  };
}

// ---------------------------------------------------------------------------
// Versions & recovery
// ---------------------------------------------------------------------------
async function showVersions(job) {
  modal(`Versions — ${job.name}`, `<div class="center"><div class="spinner"></div></div>`);
  const items = await call("list_versions", { id: job.id });
  if (!items.length) {
    $("#modal-body").innerHTML = `<div class="empty" style="padding:30px"><h2 style="font-size:17px">No previous versions yet</h2><p>${job.versioning.enabled ? "When Skink Sync replaces or deletes a file, the previous copy will appear here." : "Versioning is turned off for this job. Turn it on in Edit job."}</p></div>`;
    return;
  }
  const sideName = (s) => (job.mode === "two_way" ? (s === "left" ? "Left" : "Right") : s === "left" ? "Source" : "Destination");
  const draw = (q) => {
    const f = items.filter((v) => !q || v.path.toLowerCase().includes(q));
    $("#ver-list").innerHTML = f.slice(0, 400).map((v, i) => `
      <div class="li">
        <div class="grow"><div class="name" title="${esc(v.path)}">${esc(v.path)}</div><div class="sub">${esc(v.time)} · ${sideName(v.side)} · ${bytes(v.size)}</div></div>
        <button class="btn btn-sm" data-restore="${items.indexOf(v)}">${ICON.history} Restore</button>
      </div>`).join("") || `<div class="li muted">No match</div>`;
  };
  $("#modal-body").innerHTML = `
    <div class="field"><input class="input" id="ver-q" placeholder="Search ${items.length} versions…" /></div>
    <div class="list" id="ver-list"></div>
    <div class="hint" style="margin-top:10px">Restoring puts that version back in place (the current file is kept as a version too) and then synchronises it.</div>`;
  draw("");
  $("#ver-q").oninput = (e) => draw(e.target.value.toLowerCase());
  $("#ver-list").onclick = async (e) => {
    const b = e.target.closest("[data-restore]");
    if (!b) return;
    const v = items[+b.dataset.restore];
    b.disabled = true;
    await call("restore_version", { id: job.id, side: v.side, version: v.version }).finally(() => (b.disabled = false));
    toast(`Restored ${v.path.split("/").pop()}`);
  };
}

// ---------------------------------------------------------------------------
// Conflicts
// ---------------------------------------------------------------------------
async function showConflicts(job) {
  const items = await call("list_conflicts", { id: job.id });
  if (!items.length) {
    modal("Conflicts", `<div class="empty" style="padding:30px"><h2 style="font-size:17px">No conflicts</h2><p>When a file is changed on both sides between two syncs and the job is set to “Ask me”, it will wait here for your decision.</p></div>`, "", true);
    return;
  }
  const when = (ns) => new Date(ns / 1e6).toLocaleString();
  modal(`Conflicts — ${job.name}`, `<p class="muted" style="margin-top:0">These files changed on both sides. Choose which version to keep — the other one is saved in version history${job.versioning.enabled ? "" : " (versioning is off: it will be overwritten)"}.</p>
    <div class="list">${items.map((c, i) => `
      <div class="li" style="display:block" data-row="${i}">
        <div class="name">${esc(c.path)}</div>
        <div class="cmp"><div><b>Left</b>${when(c.left_mtime)} · ${bytes(c.left_size)}</div><div><b>Right</b>${when(c.right_mtime)} · ${bytes(c.right_size)}</div></div>
        <div class="row"><button class="btn btn-sm" data-c="left">Keep left</button><button class="btn btn-sm" data-c="right">Keep right</button><button class="btn btn-sm" data-c="both">Keep both</button></div>
      </div>`).join("")}</div>`);
  $("#modal-body").onclick = async (e) => {
    const b = e.target.closest("[data-c]");
    if (!b) return;
    const row = b.closest("[data-row]");
    const c = items[+row.dataset.row];
    row.querySelectorAll("button").forEach((x) => (x.disabled = true));
    try {
      await call("resolve_conflict", { id: job.id, path: c.path, choice: b.dataset.c });
      row.innerHTML = `<div class="row" style="color:var(--green)">${ICON.check} ${esc(c.path)} — resolved</div>`;
    } catch {
      row.querySelectorAll("button").forEach((x) => (x.disabled = false));
    }
  };
}

// ---------------------------------------------------------------------------
// Problems: files the last run couldn't sync. Unlike conflicts they don't wait for a choice —
// the run carried on — but each one is out of sync until fixed, so offer one-click fixes.
// ---------------------------------------------------------------------------
/** A run error is "<path>: <reason>". */
function splitProblem(s) {
  const i = s.indexOf(": ");
  return i < 0 ? { path: "", reason: s } : { path: s.slice(0, i), reason: s.slice(i + 2) };
}
/** A glob that matches exactly this path (brackets escape the glob metacharacters). */
const globExact = (p) => p.replace(/[*?[\]{}]/g, (c) => `[${c}]`);

function showProblems(job) {
  const errs = jobProblems(job);
  if (!errs.length) {
    modal("Problems", `<div class="empty" style="padding:30px"><h2 style="font-size:17px">No problems</h2><p>The last sync of this job copied everything it needed to. Files that can't be synced (locked, unreadable, or only stored in the cloud) show up here with a way to fix them.</p></div>`, "", true);
    return;
  }
  const items = errs.map(splitProblem);
  const rows = items.map((p, i) => {
    const online = p.reason.startsWith("online-only");
    const name = p.path ? p.path.split("/").pop() : "This job";
    const dir = p.path.includes("/") ? p.path.slice(0, p.path.lastIndexOf("/")) : "";
    const why = online
      ? `<b>Only in the cloud.</b> This file is online-only (OneDrive Files On-Demand or iCloud), so it isn't on this computer. Skink Sync won't open it, because that would make your cloud app download it in the background on every sync. Keep it on this device to have it backed up, or exclude it.`
      : esc(p.reason);
    return `<div class="li prob" data-row="${i}">
      <div class="prob-name">${ICON.alert}<div class="grow"><div class="name" title="${esc(p.path)}">${esc(name)}</div>${dir ? `<div class="sub" title="${esc(dir)}">${esc(dir)}</div>` : ""}</div></div>
      <div class="prob-why">${why}</div>
      ${p.path ? `<div class="row prob-acts">
        ${online ? `<button class="btn btn-sm btn-primary" data-p="keep_offline">Keep on this device</button>` : ""}
        <button class="btn btn-sm" data-p="reveal">${ICON.folder} Show in folder</button>
        <button class="btn btn-sm" data-p="exclude">Exclude from job</button>
      </div>` : ""}
    </div>`;
  }).join("");
  modal(`Problems — ${job.name}`,
    `<p class="muted" style="margin-top:0">${errs.length} file${errs.length > 1 ? "s" : ""} couldn't be synced in the last run. Everything else is up to date.${errs.length >= 200 ? " Showing the first 200." : ""}</p><div class="list">${rows}</div>`,
    `<button class="btn" data-x="close">Close</button><button class="btn btn-primary" data-x="retry">${ICON.sync} Retry now</button>`);
  $("#modal-body").onclick = async (e) => {
    const b = e.target.closest("[data-p]");
    if (!b) return;
    const row = b.closest("[data-row]");
    const p = items[+row.dataset.row];
    const acts = row.querySelector(".prob-acts");
    const done = (msg) => { acts.outerHTML = `<div class="row prob-done">${ICON.check} ${esc(msg)}</div>`; };
    acts.querySelectorAll("button").forEach((x) => (x.disabled = true));
    try {
      if (b.dataset.p === "reveal") {
        await call("problem_action", { id: job.id, path: p.path, action: "reveal" });
        acts.querySelectorAll("button").forEach((x) => (x.disabled = false));
      } else if (b.dataset.p === "keep_offline") {
        done(await call("problem_action", { id: job.id, path: p.path, action: "keep_offline" }) || "Downloading in your cloud app");
      } else if (b.dataset.p === "exclude") {
        const { status, ...cfg } = job;
        const pat = globExact(p.path);
        const exclude = [...((cfg.filters && cfg.filters.exclude) || []).filter((x) => x !== pat), pat];
        await call("save_job", { job: { ...cfg, filters: { ...cfg.filters, exclude } } });
        done("Excluded — this file is no longer synced (Edit job → Filters to undo)");
        call("run_job", { id: job.id });
      }
    } catch {
      acts.querySelectorAll("button").forEach((x) => (x.disabled = false));
    }
  };
  $("#modal-foot").onclick = (e) => {
    const x = e.target.closest("[data-x]")?.dataset.x;
    if (x === "retry") call("run_job", { id: job.id }).then(() => toast("Syncing again"));
    if (x) closeModal();
  };
}

// ---------------------------------------------------------------------------
// Licence: top-bar pills, activation gate, licence manager
// ---------------------------------------------------------------------------
const GEM = '<span class="gem">◆</span>';
let gateError = "";
let gateBusy = false;

function versionLabel() {
  const v = String(snap.version || "").split(/[ .]/);
  return `v${v[0] || "1"}.${v[1] || "0"} BETA`;
}

function sysInfo() {
  const ua = navigator.userAgent;
  const os = /Windows/.test(ua) ? "Windows" : /Mac/.test(ua) ? "macOS" : /Linux/.test(ua) ? "Linux" : "Unknown OS";
  return `Skink Sync ${snap.version} · ${os}`;
}

function mailto(subject, body) {
  const to = (snap.licence && snap.licence.support_email) || "";
  return `mailto:${to}?subject=${encodeURIComponent(subject)}&body=${encodeURIComponent(body)}`;
}

function openLink(url) {
  if (T) return call("open_link", { url });
  window.open(url, "_blank");
}

function renderLicence() {
  const l = snap.licence || { state: "none", licensed: false };
  $("#app-ver").textContent = versionLabel();
  const b = $("#btn-licence");
  b.className = "upill lic" + (l.state === "offline" ? " warn" : l.licensed ? "" : " off");
  b.innerHTML = l.licensed ? `${GEM} Licenced` : `${GEM} Get free licence`;
  b.title = l.licensed ? (l.state === "offline" ? l.message : "Licence active — manage") : "Activate Skink Sync";
  renderGate(l);
}

function renderGate(l) {
  const g = $("#gate");
  if (l.licensed) {
    g.hidden = true;
    return;
  }
  // Don't wipe what the user is typing on every background refresh.
  const typed = $("#gate-key") ? $("#gate-key").value : "";
  const wasOpen = !g.hidden;
  g.hidden = false;
  const alert =
    gateError ? `<div class="gate-alert err">${esc(gateError)}</div>`
    : l.state === "none" ? ""
    : `<div class="gate-alert ${l.state === "invalid" ? "err" : ""}">${esc(l.message)}</div>`;
  const recheck = l.state === "offline_expired"
    ? `<button class="btn btn-dark" data-g="check">${ICON.sync} Check now</button>` : "";
  g.innerHTML = `
    <div class="shape s-purple" style="right:0;top:80px;width:150px;height:300px;border-radius:150px 0 0 0"></div>
    <div class="shape s-yellow" style="left:6%;bottom:0;width:180px;height:90px;border-radius:180px 180px 0 0"></div>
    <div class="shape s-blue" style="right:12%;bottom:0;width:130px;height:130px;border-radius:130px 0 0 0"></div>
    <div class="gate-card">
      <img class="logo" src="brand.png" alt="Skink Sync" />
      <h1>Activate Skink Sync</h1>
      <p>Skink Sync is free — you just need a licence. It takes about a minute.</p>
      ${alert}
      <div class="gate-step">
        <div class="n">1</div>
        <div class="body"><b>Get your free licence</b>
          <div class="hint">Enter your name and email on the secure sign-up page. Your licence key is shown there and emailed to you.</div>
          <button class="btn btn-primary" data-g="signup">Sign up — it's free ${ICON.one}</button></div>
      </div>
      <div class="gate-step">
        <div class="n">2</div>
        <div class="body"><b>Paste your licence key</b>
          <div class="row" style="margin-top:8px">
            <input class="input key-input" id="gate-key" placeholder="Your licence key" autocomplete="off" spellcheck="false" value="${esc(typed)}" />
            <button class="btn btn-dark" data-g="activate" ${gateBusy ? "disabled" : ""}>${gateBusy ? "Activating…" : "Activate"}</button>
          </div>
          ${recheck ? `<div class="row" style="margin-top:10px">${recheck}</div>` : ""}</div>
      </div>
      <div class="gate-foot"><span>${esc(sysInfo())}</span><button data-g="support">Need help?</button></div>
    </div>`;
  if (!wasOpen) setTimeout(() => $("#gate-key") && $("#gate-key").focus(), 50);
}

async function activateKey() {
  const key = ($("#gate-key").value || "").trim();
  if (!key) { gateError = "Paste the licence key from your email first."; return renderGate(snap.licence); }
  gateBusy = true; gateError = ""; renderGate(snap.licence);
  try {
    snap.licence = await api.invoke("licence_activate", { key });
    toast("Licence activated — syncing is on");
  } catch (e) {
    gateError = String(e);
  } finally {
    gateBusy = false;
    renderLicence();
  }
}

$("#gate").addEventListener("click", async (e) => {
  const a = e.target.closest("[data-g]")?.dataset.g;
  if (a === "signup") openLink(snap.licence.checkout_url);
  if (a === "activate") activateKey();
  if (a === "support") openLink(mailto("Skink Sync licence help", `\n\n—\n${sysInfo()}`));
  if (a === "check") {
    gateError = "";
    snap.licence = await call("licence_check").catch(() => snap.licence);
    renderLicence();
  }
});
$("#gate").addEventListener("keydown", (e) => { if (e.key === "Enter" && e.target.id === "gate-key") activateKey(); });

$("#btn-bug").addEventListener("click", () =>
  openLink(mailto("Skink Sync bug report", `What happened:\n\n\nWhat I expected:\n\n\nSteps to reproduce:\n1.\n2.\n\n—\n${sysInfo()}`)));
$("#btn-support").addEventListener("click", () => openLink(mailto("Skink Sync support", `\n\n—\n${sysInfo()}`)));
$("#btn-licence").addEventListener("click", () => (snap.licence && snap.licence.licensed ? showLicence() : renderGate(snap.licence)));

function fmtDate(ms) {
  return ms ? new Date(ms).toLocaleString(undefined, { day: "numeric", month: "short", year: "numeric", hour: "2-digit", minute: "2-digit" }) : "—";
}

function showLicence() {
  const l = snap.licence;
  const cls = l.state === "offline" ? "warn" : "";
  const title = l.state === "offline" ? "Licenced — offline" : "Licence active";
  modal("Licence", `
    <div class="lic-status"><div class="big ${cls}">${ICON.shield}</div>
      <div><b>${title}</b><span class="muted">${esc(l.state === "offline" ? l.message : "Skink Sync is free for you to use. Thank you for signing up!")}</span></div></div>
    <div class="kv">
      <span>Licence key</span><b>${esc(l.key_hint)}</b>
      <span>This computer</span><b>${esc(l.device)}</b>
      <span>Activated</span><b>${fmtDate(l.activated_at)}</b>
      <span>Last checked</span><b>${fmtDate(l.last_validated)}</b>
      <span>Expires</span><b>${l.expires_at ? fmtDate(Date.parse(l.expires_at)) : "Never"}</b>
      ${l.grace_until ? `<span>Works offline until</span><b>${fmtDate(l.grace_until)}</b>` : ""}
    </div>
    <div class="hint">Moving to a new computer? Deactivate here first to free this computer's activation.</div>`,
    `<button class="btn btn-ghost" data-l="deactivate">Deactivate this computer</button>
     <button class="btn" data-l="check">${ICON.sync} Check now</button>
     <button class="btn btn-primary" data-l="close">Done</button>`, true);
  $("#modal-foot").onclick = async (e) => {
    const a = e.target.closest("[data-l]")?.dataset.l;
    if (a === "close") closeModal();
    if (a === "check") {
      snap.licence = await call("licence_check");
      renderLicence();
      if (snap.licence.licensed) showLicence(); else closeModal();
      toast(snap.licence.state === "active" ? "Licence checked — all good" : snap.licence.message, !snap.licence.licensed);
    }
    if (a === "deactivate") confirmDeactivate();
  };
}

function confirmDeactivate() {
  modal("Deactivate this computer?", `<p>Syncing on this computer <b>stops</b> until a licence is activated again. Your files and jobs are not changed, and you can reuse the same key here or on another computer.</p>`,
    `<button class="btn" data-x="cancel">Cancel</button><button class="btn btn-primary" data-x="ok">Deactivate</button>`, true);
  $("#modal-foot").onclick = async (e) => {
    const x = e.target.closest("[data-x]")?.dataset.x;
    if (x === "cancel") return showLicence();
    if (x === "ok") {
      snap.licence = await call("licence_deactivate");
      closeModal();
      renderLicence();
      toast("This computer was deactivated");
    }
  };
}

// ---------------------------------------------------------------------------
// Boot
// ---------------------------------------------------------------------------
(async () => {
  api = T
    ? { invoke: (c, a) => T.core.invoke(c, a), listen: (e, f) => T.event.listen(e, (ev) => f(ev.payload)) }
    : demoBackend();
  snap = await api.invoke("get_snapshot");
  render();
  api.listen("snapshot", (s) => {
    snap = s;
    render();
    renderPreviewProgress();
  });
  // Keep relative times fresh.
  setInterval(() => view === "jobs" && render(), 30000);
})();

// ---------------------------------------------------------------------------
// Demo backend for previewing the UI in a browser (not used inside the app).
// ---------------------------------------------------------------------------
function demoBackend() {
  const now = Date.now();
  const listeners = [];
  const state = {
    settings: { bandwidth_kbps: 5120, parallel: 2, paused: false, launch_at_login: true, start_minimized: false, notifications: true, tray_grayscale: false },
    running: "b",
    rate: 3_400_000,
    version: "1.0.0",
    licence: { state: "none", licensed: false, message: "Activate your free licence to start syncing.", checkout_url: "https://www.creem.io", support_email: "support@example.com", device: "Demo PC (Windows)" },
    connections: [
      { id: "nas", name: "Home NAS", kind: "sftp", host: "nas.local", port: 22, username: "kim", options: {} },
      { id: "b2", name: "Backblaze backups", kind: "s3", host: "https://s3.eu-central-003.backblazeb2.com", port: 0, username: "0031a…", options: { bucket: "kim-backups", region: "eu-central-003" } },
    ],
    activity: [
      { time: now - 60_000, job: "Photography", kind: "ok", message: "Synchronised: 14 copied (212 MB sent), 14 verified" },
      { time: now - 600_000, job: "Documents Backup", kind: "ok", message: "Integrity check: 100.0% — 4,812 of 4,812 files identical" },
      { time: now - 3_600_000, job: "Client Projects", kind: "warn", message: "1 conflict(s) need your decision" },
      { time: now - 7_200_000, job: "", kind: "info", message: "Skink Sync started" },
    ],
    jobs: [
      { ...structuredClone(DEFAULT_JOB), id: "a", name: "Documents Backup", left: "C:\\Users\\Kim\\Documents", right: "D:\\Cloud\\Backups\\Documents", mode: "backup",
        status: { state: "idle", watching: true, conflicts: 0, last_run: now - 240_000, next_run: now + 240_000, retry_at: now + 240_000, retries: 2, last_report: { files: 4812, errors: [
          "Clients/2026/Site scans/scan_cloud_0.e57: online-only: stored in the cloud, not on this computer",
          "Accounts/Ledger 2026.xlsx: The process cannot access the file because it is being used by another process. (os error 32)",
        ] } } },
      { ...structuredClone(DEFAULT_JOB), id: "b", name: "Photography", left: "C:\\Users\\Kim\\Pictures", right: "remote://nas/photos", mode: "two_way",
        status: { state: "running", watching: true, conflicts: 0, last_run: now - 3_600_000, progress: { phase: "Synchronising", done: 9, total: 24, bytes_done: 140e6, bytes_total: 380e6, current: "2026/December/IMG_4821.CR3" } } },
      { ...structuredClone(DEFAULT_JOB), id: "c", name: "Client Projects", left: "C:\\Projects", right: "C:\\Users\\Kim\\OneDrive\\Projects", mode: "two_way", conflict: "ask",
        status: { state: "idle", watching: true, conflicts: 1, last_run: now - 3_600_000, next_run: now + 1_200_000, last_report: { files: 1290, errors: [] } } },
    ],
  };
  const emit = () => listeners.forEach((f) => f(structuredClone(state)));
  const handlers = {
    get_snapshot: () => structuredClone(state),
    licence_activate: ({ key }) => {
      if (key.length < 8) throw "That doesn't look like a licence key — paste the full key from your email.";
      state.licence = { ...state.licence, state: "active", licensed: true, message: "", key_hint: key.slice(0, 4) + "••••" + key.slice(-4), activated_at: Date.now(), last_validated: Date.now(), expires_at: null };
      emit();
      return structuredClone(state.licence);
    },
    licence_check: () => structuredClone(state.licence),
    licence_deactivate: () => { state.licence = { ...state.licence, state: "none", licensed: false, message: "Activate your free licence to start syncing." }; emit(); return structuredClone(state.licence); },
    open_link: () => {},
    run_all: () => {},
    run_job: () => {},
    stop_job: () => {},
    set_paused: ({ paused }) => { state.settings.paused = paused; emit(); },
    pause_job: ({ id, paused }) => { const j = state.jobs.find((x) => x.id === id); if (j) { j.paused = paused; j.status.state = paused ? "idle" : "queued"; } emit(); },
    save_settings: ({ settings }) => { state.settings = settings; emit(); },
    save_job: ({ job }) => {
      if (!job.name) throw "Please give the job a name";
      if (!job.left || !job.right) throw "Both locations must be set";
      const i = state.jobs.findIndex((x) => x.id === job.id);
      if (i >= 0) state.jobs[i] = { ...job, status: state.jobs[i].status };
      else state.jobs.push({ ...job, id: String(Date.now()), status: { state: "queued", watching: true, conflicts: 0 } });
      emit();
    },
    delete_job: ({ id }) => { state.jobs = state.jobs.filter((x) => x.id !== id); emit(); },
    pick_folder: () => "C:\\Users\\Kim\\Music",
    open_folder: () => {},
    cancel_preview: () => null,
    preview_job: ({ job }) => new Promise((res) => setTimeout(() => res(job.id === "j3" ? { files: 812, to_right: 0, to_left: 0, bytes: 0, delete_left: 0, delete_right: 0, renames: 0, conflicts: 0, items: [], more: 0 } : {
      files: 4812, to_right: 3, to_left: 1, bytes: 26_400_000, delete_left: 0, delete_right: 2, renames: 1, conflicts: 1, more: 0,
      items: [
        { action: "delete_right", path: "Old/draft-v1.docx", size: 48_200 },
        { action: "delete_right", path: "Old/notes.txt", size: 1_200 },
        { action: "conflict", path: "Budget 2027.xlsx", size: 88_000 },
        { action: "copy_to_left", path: "Photos/IMG_2041.jpg", size: 4_100_000 },
        { action: "copy_to_right", path: "Projects/plan.pdf", size: 2_300_000 },
        { action: "copy_to_right", path: "Projects/site.mp4", size: 19_800_000 },
        { action: "copy_to_right", path: "Projects/readme.md", size: 2_000 },
        { action: "rename_right", path: "Reports/q3.xlsx", to: "Reports/Q3 final.xlsx", size: 120_000 },
      ] }), 600)),
    verify_job: () => new Promise((res) => setTimeout(() => res({ checked: 4812, matched: 4810, bytes: 9.4e9, mismatched: ["Reports/Q3 summary.xlsx"], missing_right: ["Notes/todo.txt"], missing_left: [], unreadable: [], score: 99.96 }), 900)),
    list_versions: () => [
      { side: "right", path: "Reports/Important_Report.docx", version: "x", time: "2026-12-15 09:12:44", size: 182_000 },
      { side: "right", path: "Reports/Important_Report.docx", version: "y", time: "2026-12-14 17:40:02", size: 179_500 },
      { side: "left", path: "Budget 2027.xlsx", version: "z", time: "2026-12-13 11:05:19", size: 54_200 },
    ],
    restore_version: () => {},
    list_conflicts: () => [{ path: "Acme/Proposal.docx", left_size: 120_000, left_mtime: (now - 3_000_000) * 1e6, right_size: 131_000, right_mtime: (now - 2_000_000) * 1e6 }],
    resolve_conflict: () => {},
    problem_action: ({ action }) => action === "keep_offline" ? "Downloading in your cloud app. Skink Sync copies it once it's on this computer." : "",
    save_connection: ({ connection, secret }) => {
      const c = { ...connection, id: connection.id || "c" + Date.now() };
      const i = state.connections.findIndex((x) => x.id === c.id);
      if (i >= 0) state.connections[i] = c; else state.connections.push(c);
      emit();
      return c;
    },
    delete_connection: ({ id }) => {
      if (state.jobs.some((j) => [j.left, j.right].some((p) => p.startsWith(`remote://${id}/`)))) throw "This connection is used by a job. Change or remove that job first.";
      state.connections = state.connections.filter((c) => c.id !== id); emit();
    },
    test_connection: ({ connection }) => new Promise((res, rej) => setTimeout(() => connection.host === "bad" ? rej("Could not reach bad:22 (connection refused)") : res(["backup", "media", "public"]), 600)),
    browse_remote: ({ path }) => new Promise((res) => setTimeout(() => res(path ? (path.split("/").length > 2 ? [] : ["2025", "2026", "Archive"]) : ["backup", "media", "public"]), 300)),
    create_remote_dir: () => {},
    connect_cloud: ({ kind, name, id }) => new Promise((res) => setTimeout(() => {
      const c = { id: id || "c" + Date.now(), name, kind, host: "", port: 0, username: "", options: { account: "kim@example.com" } };
      state.connections.push(c); emit(); res(c);
    }, 1200)),
    cancel_cloud_sign_in: () => {},
    forget_logins: () => { const n = state.connections.length; state.jobs.forEach((j) => { if ([j.left, j.right].some((p) => p.startsWith("remote://"))) j.enabled = false; }); state.connections = []; emit(); return n; },
    erase_all_data: () => { toast("(Demo) would erase all data and restart"); },
  };
  return {
    invoke: async (cmd, args) => handlers[cmd](args || {}),
    listen: (_e, f) => listeners.push(f),
  };
}
