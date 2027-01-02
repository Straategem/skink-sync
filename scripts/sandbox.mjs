#!/usr/bin/env node
// One-step local sandbox: a throwaway settings folder with demo jobs and sample files, so the real
// app can be run and tested without touching your own Skink Sync settings or files. No dependencies.
//
//   npm run sandbox            create (or refresh) ./.sandbox and print how to use it
//   npm run sandbox -- --reset delete ./.sandbox first, then create it again
//   npm run sandbox -- --dev   create it, then start the app (`tauri dev`) pointed at it
//
// Everything lives in ./.sandbox (git-ignored):
//   .sandbox/home/              SKINK_SYNC_HOME: config.json, state/, versions/, activity.json
//   .sandbox/data/<job>/{a,b}/  the two sides of each demo job, pre-filled on side "a"
// Connection secrets use memory instead of the system keychain (SKINK_SECRETS_MEMORY=1).

import fs from "node:fs";
import path from "node:path";
import { spawn } from "node:child_process";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
// SKINK_SANDBOX_DIR puts the sandbox elsewhere (the tests use a temporary folder).
const box = path.resolve(process.env.SKINK_SANDBOX_DIR || path.join(root, ".sandbox"));
const home = path.join(box, "home");
const data = path.join(box, "data");
const args = new Set(process.argv.slice(2));

if (args.has("--reset")) fs.rmSync(box, { recursive: true, force: true });

const write = (p, content) => {
  fs.mkdirSync(path.dirname(p), { recursive: true });
  if (!fs.existsSync(p)) fs.writeFileSync(p, content);
};

// Sample files chosen to exercise the engine: nesting, Unicode, spaces, a long name, an empty file,
// a file big enough for block-level (delta) copies, and names the default filters skip.
function fill(dir) {
  write(path.join(dir, "readme.txt"), "Skink Sync sandbox. Edit me and watch the other side update.\n");
  write(path.join(dir, "notes", "2027", "january.md"), "# January\n\n- Try renaming this file.\n");
  write(path.join(dir, "Fotos – Ünïcødé", "café.txt"), "Unicode names must survive every store.\n");
  write(path.join(dir, "folder with spaces", "a file with spaces.txt"), "spaces\n");
  write(path.join(dir, "long", `${"a-rather-long-file-name-".repeat(6)}end.txt`), "long name\n");
  write(path.join(dir, "empty.dat"), "");
  write(path.join(dir, "Thumbs.db"), "ignored by the default filters\n");
  const big = path.join(dir, "media", "big.bin");
  if (!fs.existsSync(big)) {
    fs.mkdirSync(path.dirname(big), { recursive: true });
    const chunk = Buffer.alloc(1024 * 1024);
    for (let i = 0; i < chunk.length; i++) chunk[i] = (i * 31 + 7) & 0xff;
    const fd = fs.openSync(big, "w");
    for (let i = 0; i < 6; i++) fs.writeSync(fd, chunk); // 6 MB: above the delta-copy threshold
    fs.closeSync(fd);
  }
}

// Fields mirror src-tauri/src/engine/config.rs (Job, Schedule, Filters, Versioning). Anything left
// out takes its default, the same way a settings file from an older version would.
const job = (id, name, mode, conflict = "keep_both") => {
  const a = path.join(data, id, "a");
  const b = path.join(data, id, "b");
  fill(a);
  fs.mkdirSync(b, { recursive: true });
  return {
    id, name, left: a, right: b, mode, enabled: true, watch: true,
    schedule: { interval_minutes: 15, daily_at: "" },
    filters: { exclude: ["Thumbs.db", "*.tmp"], include: [], max_size_mb: 0, modified_within_days: 0 },
    verify: true, delta: true,
    versioning: { enabled: true, keep: 10, max_age_days: 30 },
    conflict, paused: false, allow_mass_delete: false,
  };
};

const configPath = path.join(home, "config.json");
if (!fs.existsSync(configPath)) {
  const config = {
    settings: { bandwidth_kbps: 0, parallel: 2, paused: false, launch_at_login: false, start_minimized: false, notifications: false, tray_grayscale: false, update_check: false, update_interval_hours: 24, update_auto_download: false },
    jobs: [
      job("sandbox-two-way", "Sandbox: two-way", "two_way"),
      job("sandbox-backup", "Sandbox: backup", "backup"),
      job("sandbox-mirror", "Sandbox: mirror", "mirror", "prefer_left"),
    ],
    connections: [],
  };
  fs.mkdirSync(home, { recursive: true });
  fs.writeFileSync(configPath, JSON.stringify(config, null, 2) + "\n");
  console.log(`Created ${path.relative(root, configPath)} with ${config.jobs.length} demo jobs.`);
} else {
  console.log(`${path.relative(root, configPath)} already exists (use --reset to start again).`);
}

const env = { ...process.env, SKINK_SYNC_HOME: home, SKINK_SECRETS_MEMORY: "1" };

if (args.has("--dev")) {
  console.log("Starting `tauri dev` with the sandbox settings…");
  const p = spawn("npx", ["tauri", "dev"], { cwd: root, env, stdio: "inherit", shell: process.platform === "win32" });
  p.on("exit", (code) => process.exit(code ?? 0));
} else {
  console.log(`
Sandbox ready in ${path.relative(root, box)}/ (git-ignored). Use it with:

  PowerShell:  $env:SKINK_SYNC_HOME = "${home}"; $env:SKINK_SECRETS_MEMORY = "1"; npm run dev
  bash/zsh:    SKINK_SYNC_HOME="${home}" SKINK_SECRETS_MEMORY=1 npm run dev

or simply:     npm run sandbox -- --dev

Only the interface, with demo data and no Rust build:  npm run ui`);
}
