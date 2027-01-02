// Contract test: the sandbox's config.json must match the Rust settings types exactly. A wrong
// enum value (say "left_wins" instead of "prefer_left") would make the app treat the whole file as
// unreadable and start with no jobs, so every value is checked against src-tauri/src/engine/config.rs.
import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";

const rust = fs.readFileSync(new URL("../src-tauri/src/engine/config.rs", import.meta.url), "utf8");
const snake = (s) => s.replace(/([a-z])([A-Z])/g, "$1_$2").toLowerCase();

function enumVariants(name) {
  const body = rust.match(new RegExp(`pub enum ${name} \\{([\\s\\S]*?)\\n\\}`))?.[1];
  assert.ok(body, `enum ${name} not found in config.rs`);
  return [...body.matchAll(/^\s+([A-Z][A-Za-z]+),/gm)].map((m) => snake(m[1]));
}
function structFields(name) {
  const body = rust.match(new RegExp(`pub struct ${name} \\{([\\s\\S]*?)\\n\\}`))?.[1];
  assert.ok(body, `struct ${name} not found in config.rs`);
  return [...body.matchAll(/^\s+pub ([a-z_]+):/gm)].map((m) => m[1]);
}
const keysOk = (obj, struct) => {
  const allowed = structFields(struct);
  for (const k of Object.keys(obj)) assert.ok(allowed.includes(k), `${struct} has no field "${k}" (has: ${allowed.join(", ")})`);
};

test("npm run sandbox writes a settings file the app accepts, with sample data", () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "skink-sandbox-"));
  try {
    const r = spawnSync(process.execPath, ["scripts/sandbox.mjs"], { cwd: new URL("..", import.meta.url), env: { ...process.env, SKINK_SANDBOX_DIR: dir }, encoding: "utf8" });
    assert.equal(r.status, 0, r.stderr);
    const config = JSON.parse(fs.readFileSync(path.join(dir, "home", "config.json"), "utf8"));

    keysOk(config, "Config");
    keysOk(config.settings, "Settings");
    const modes = enumVariants("SyncMode"), conflicts = enumVariants("ConflictPolicy");
    assert.deepEqual(modes, ["two_way", "backup", "mirror"]);
    assert.equal(config.jobs.length, 3);
    for (const j of config.jobs) {
      keysOk(j, "Job");
      keysOk(j.schedule, "Schedule");
      keysOk(j.filters, "Filters");
      keysOk(j.versioning, "Versioning");
      assert.ok(modes.includes(j.mode), `mode ${j.mode}`);
      assert.ok(conflicts.includes(j.conflict), `conflict ${j.conflict} (valid: ${conflicts.join(", ")})`);
      assert.ok(fs.readdirSync(j.left).length > 3, "side a is pre-filled");
      assert.ok(fs.existsSync(j.right), "side b exists");
      assert.ok(j.left.startsWith(dir), "nothing is written outside the sandbox");
    }
    assert.equal(new Set(config.jobs.map((j) => j.mode)).size, 3, "one job per mode");
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
