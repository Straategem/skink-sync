// Fake licence server for testing Skink Sync on your own PC — no Creem account needed.
//
// It answers exactly like the real licence proxy (licence-proxy/src/index.js):
//   POST /activate {key, instance_name}   POST /validate {key, instance_id}   POST /deactivate {key, instance_id}
//
// Run:   node licence-proxy/dev-server.mjs            (listens on http://127.0.0.1:8787)
// Then start the app with SKINK_LICENCE_API=http://127.0.0.1:8787 — see scripts/test-licence.ps1.
//
// Test keys
//   any key of 8+ characters   → valid, up to 3 computers
//   TEST-REVOKED               → "Licence key not recognised" (404)
//   TEST-LIMIT                 → "already active on the maximum number of computers" (403)
//   TEST-EXPIRED               → activates, but status "expired"
// Admin (browser):  http://127.0.0.1:8787/            list keys and activations
//                   http://127.0.0.1:8787/revoke?key=…    revoke a key (next "Check now" blocks syncing)
//                   http://127.0.0.1:8787/restore?key=…   undo a revoke
//                   http://127.0.0.1:8787/offline?on=1    pretend the server is down (try on=0 to undo)
// State is kept in licence-proxy/dev-licences.json so it survives restarts.

import http from "node:http";
import fs from "node:fs";
import crypto from "node:crypto";

const PORT = Number(process.env.PORT || 8787);
const FILE = new URL("./dev-licences.json", import.meta.url);
const LIMIT = 3;

let db = { keys: {}, offline: false };
try { db = JSON.parse(fs.readFileSync(FILE, "utf8")); } catch {}
const save = () => fs.writeFileSync(FILE, JSON.stringify(db, null, 2));

function licence(key) {
  if (!db.keys[key]) db.keys[key] = { status: key === "TEST-EXPIRED" ? "expired" : "active", revoked: false, instances: [] };
  return db.keys[key];
}
const view = (l) => ({
  status: l.status,
  expires_at: l.status === "expired" ? "2026-01-01T00:00:00Z" : null,
  activation: l.instances.filter((i) => i.status === "active").length,
  activation_limit: LIMIT,
});
const log = (...a) => console.log(new Date().toLocaleTimeString(), ...a);

function send(res, code, body) {
  res.writeHead(code, { "content-type": "application/json" });
  res.end(JSON.stringify(body));
}

http.createServer(async (req, res) => {
  const url = new URL(req.url, `http://${req.headers.host}`);
  const q = url.searchParams;

  if (req.method === "GET") {
    if (url.pathname === "/revoke" || url.pathname === "/restore") {
      const l = db.keys[q.get("key")];
      if (!l) return send(res, 404, { message: "unknown key" });
      l.revoked = url.pathname === "/revoke";
      save(); log(`${url.pathname.slice(1)} ${q.get("key")}`);
      return send(res, 200, { ok: true, key: q.get("key"), revoked: l.revoked });
    }
    if (url.pathname === "/offline") {
      db.offline = q.get("on") === "1"; save(); log(`offline mode ${db.offline ? "ON" : "off"}`);
      return send(res, 200, { offline: db.offline });
    }
    return send(res, 200, { service: "skink-sync fake licence server", offline: db.offline, keys: db.keys });
  }

  if (db.offline) { req.destroy(); return; } // behave like an unreachable server
  if (req.method !== "POST") return send(res, 404, { message: "Not found" });
  let body = {};
  try { body = JSON.parse(await new Promise((ok) => { let d = ""; req.on("data", (c) => (d += c)); req.on("end", () => ok(d)); })); }
  catch { return send(res, 400, { message: "Invalid request" }); }
  const key = String(body.key || "").trim();

  if (url.pathname === "/activate") {
    if (key.length < 8 || !body.instance_name) return send(res, 400, { message: "Missing or invalid key" });
    if (key === "TEST-REVOKED") return send(res, 404, { message: "Licence key not recognised" });
    if (key === "TEST-LIMIT") return send(res, 403, { message: "This licence is already active on the maximum number of computers" });
    const l = licence(key);
    if (l.revoked) return send(res, 404, { message: "Licence key not recognised" });
    if (l.instances.filter((i) => i.status === "active").length >= LIMIT)
      return send(res, 403, { message: "This licence is already active on the maximum number of computers" });
    const inst = { id: "ins_" + crypto.randomBytes(6).toString("hex"), name: body.instance_name, status: "active" };
    l.instances.push(inst); save();
    log(`activate ${key} on "${inst.name}" → ${inst.id}`);
    return send(res, 200, { ...view(l), instance: inst });
  }

  const l = db.keys[key];
  const inst = l && l.instances.find((i) => i.id === body.instance_id);
  if (url.pathname === "/validate") {
    if (!l || !inst || l.revoked) { log(`validate ${key} → not valid`); return send(res, l?.revoked ? 410 : 404, { message: "This licence has been revoked or has expired" }); }
    log(`validate ${key} (${inst.name}) → ${l.status}`);
    return send(res, 200, { ...view(l), instance: inst });
  }
  if (url.pathname === "/deactivate") {
    if (!l || !inst) return send(res, 404, { message: "Licence key not recognised" });
    if (inst.status === "deactivated") return send(res, 409, { message: "This computer was already deactivated" });
    inst.status = "deactivated"; save();
    log(`deactivate ${key} (${inst.name})`);
    return send(res, 200, { ...view(l), instance: inst });
  }
  send(res, 404, { message: "Not found" });
}).listen(PORT, "127.0.0.1", () => {
  console.log(`Fake licence server on http://127.0.0.1:${PORT}  (Ctrl+C to stop)`);
  console.log("Any key of 8+ characters works. Admin page: http://127.0.0.1:" + PORT + "/");
});
