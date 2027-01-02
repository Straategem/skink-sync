#!/usr/bin/env node
// `npm run verify`: everything that must pass before a commit is pushed, in order, stopping at the
// first failure. No dependencies beyond Rust, Node and (optionally) cargo-audit.
//
//   1. lint       node --check on every script; cargo clippy --all-targets -D warnings
//                 (clippy also type-checks all Rust code, tests included; the UI is plain JS)
//   2. test       node --test tests/*.test.mjs; cargo test (unit + integration; ignored live tests skipped)
//   3. security   cargo audit (RustSec, policy in src-tauri/.cargo/audit.toml); npm audit
//   4. build      cargo build --release (the production binary; `npm run build` makes installers)
//
// Flags: --offline  skip the audits (they need the network)
//        --quick    lint + test only
// Tip (Windows): set CARGO_TARGET_DIR to a short path such as C:\t; long paths break linking.

import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const tauri = path.join(root, "src-tauri");
const flags = new Set(process.argv.slice(2));
const win = process.platform === "win32";
const results = [];

function run(label, cmd, args, opts = {}) {
  const t = Date.now();
  console.log(`\n\x1b[1m▶ ${label}\x1b[0m  (${[cmd, ...args].join(" ")})`);
  // A shell is only needed for npm/cargo shims on Windows; an absolute path (node itself, which
  // may live under "C:\\Program Files") must run directly or the space splits the command.
  const r = spawnSync(cmd, args, { cwd: opts.cwd || root, stdio: "inherit", shell: win && !path.isAbsolute(cmd) });
  const secs = ((Date.now() - t) / 1000).toFixed(1);
  if (r.status !== 0) {
    results.push(`✖ ${label} (${secs}s)`);
    console.error(`\n\x1b[31m✖ ${label} failed.\x1b[0m\n\n${results.join("\n")}`);
    process.exit(r.status || 1);
  }
  results.push(`✔ ${label} (${secs}s)`);
}

const has = (cmd, args = ["--version"]) => spawnSync(cmd, args, { stdio: "ignore", shell: win }).status === 0;

// 1. Lint
const scripts = ["ui/app.js", ...fs.readdirSync(path.join(root, "scripts")).filter((f) => f.endsWith(".mjs")).map((f) => `scripts/${f}`), ...fs.readdirSync(path.join(root, "tests")).filter((f) => f.endsWith(".mjs")).map((f) => `tests/${f}`)];
for (const s of scripts) {
  const r = spawnSync(process.execPath, ["--check", s], { cwd: root, stdio: "inherit" });
  if (r.status !== 0) { console.error(`✖ syntax error in ${s}`); process.exit(1); }
}
results.push(`✔ lint: node --check (${scripts.length} files)`);
run("lint: cargo clippy (warnings are errors; baseline in Cargo.toml [lints])", "cargo", ["clippy", "--all-targets", "--release", "--", "-D", "warnings"], { cwd: tauri });

// 2. Tests
run("test: JavaScript (node --test)", process.execPath, ["--test", ...fs.readdirSync(path.join(root, "tests")).filter((f) => f.endsWith(".test.mjs")).map((f) => `tests/${f}`)]);
run("test: Rust (cargo test)", "cargo", ["test", "--release"], { cwd: tauri });

if (flags.has("--quick")) finish();

// 3. Security
if (flags.has("--offline")) {
  results.push("– security: skipped (--offline)");
} else {
  if (has("cargo", ["audit", "--version"])) run("security: cargo audit", "cargo", ["audit"], { cwd: tauri });
  else results.push("– security: cargo audit not installed (cargo install cargo-audit --locked); CI runs it");
  run("security: npm audit", "npm", ["audit", "--audit-level=moderate"]);
}

// 4. Production build
run("build: cargo build --release", "cargo", ["build", "--release"], { cwd: tauri });
finish();

function finish() {
  console.log(`\n\x1b[32m✔ verify passed\x1b[0m\n${results.join("\n")}`);
  process.exit(0);
}
