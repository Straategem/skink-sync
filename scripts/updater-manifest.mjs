#!/usr/bin/env node
// Release helper for automatic updates. No dependencies.
//
//   node scripts/updater-manifest.mjs notes <version>
//       Prints the release notes for <version> from CHANGELOG.md (used as the GitHub release text).
//
//   node scripts/updater-manifest.mjs manifest <version> <latest.json> <assets.json>
//       Adds Skink Sync's own fields to the updater manifest that tauri-action produced, in place:
//         "notes"            the CHANGELOG section (shown in the app's update panel)
//         "skink": { type, min_supported, notes_url }
//         "platforms.*.size" the download size of each package (from `gh release view --json assets`)
//       The signed fields (version, url, signature) are never touched: the app verifies every package
//       against the public key built into it, so this file can't be used to slip in anything else.
//
// CHANGELOG.md format for a release:
//   ## [0.5.1] - 2027-01-03
//   Type: maintenance · Minimum supported version: 0.5.0
//   ### Improvements
//   - …
// Type is feature | maintenance | security. The minimum supported version is optional: copies older
// than it are told they are no longer supported and asked to update.

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const REPO = "https://github.com/Straategem/skink-sync";

export function section(changelog, version) {
  const lines = changelog.replace(/\r\n/g, "\n").split("\n");
  const head = (l) => l.match(/^##\s+\[?v?(\d+\.\d+\.\d+[^\]\s]*)\]?/);
  const start = lines.findIndex((l) => head(l)?.[1] === version);
  if (start < 0) return null;
  let end = lines.findIndex((l, i) => i > start && /^##\s/.test(l) && !/^###/.test(l));
  if (end < 0) end = lines.length;
  const body = lines.slice(start + 1, end);
  const metaIdx = body.findIndex((l) => /^\s*Type:/i.test(l));
  const meta = metaIdx >= 0 ? body[metaIdx] : "";
  const type = (meta.match(/Type:\s*(feature|maintenance|security)/i)?.[1] || "maintenance").toLowerCase();
  const min = meta.match(/Minimum supported version:\s*v?(\d+\.\d+\.\d+)/i)?.[1] || "";
  if (metaIdx >= 0) body.splice(metaIdx, 1);
  return { type, min_supported: min, notes: body.join("\n").trim() };
}

export function augment(manifest, version, info, assets) {
  if (manifest.version && manifest.version.replace(/^v/, "") !== version) {
    throw new Error(`latest.json is for ${manifest.version}, not ${version}`);
  }
  const sizes = new Map(assets.map((a) => [a.name, a.size]));
  for (const p of Object.values(manifest.platforms || {})) {
    const name = decodeURIComponent(String(p.url).split("/").pop());
    if (sizes.has(name)) p.size = sizes.get(name);
  }
  manifest.notes = info.notes;
  manifest.skink = { type: info.type, min_supported: info.min_supported, notes_url: `${REPO}/releases/tag/v${version}` };
  return manifest;
}

const SEMVER = /^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/;
const cmp = (a, b) => {
  const x = a.split(/[.-]/).slice(0, 3).map(Number), y = b.split(/[.-]/).slice(0, 3).map(Number);
  for (let i = 0; i < 3; i++) if (x[i] !== y[i]) return x[i] - y[i];
  return 0;
};

/**
 * The contract for the latest.json that installed copies read. Returns a list of problems (empty =
 * valid). CI refuses to publish a manifest with problems, so a broken release never reaches users.
 */
export function validateManifest(m, version) {
  const bad = [];
  if (!m || typeof m !== "object" || Array.isArray(m)) return ["the manifest must be a JSON object"];
  if (typeof m.version !== "string" || !SEMVER.test(m.version.replace(/^v/, ""))) bad.push("version must be a semantic version like 1.2.3");
  else if (version && m.version.replace(/^v/, "") !== version) bad.push(`version is ${m.version}, expected ${version}`);
  const platforms = m.platforms && typeof m.platforms === "object" && !Array.isArray(m.platforms) ? Object.entries(m.platforms) : [];
  if (!platforms.length) bad.push("platforms must list at least one platform");
  for (const [key, p] of platforms) {
    if (!/^(windows|darwin|linux)-(x86_64|aarch64|i686|armv7)(-[a-z]+)?$/.test(key)) bad.push(`platforms.${key}: unknown platform key`);
    if (!p || typeof p.url !== "string" || !p.url.startsWith("https://")) bad.push(`platforms.${key}.url must be an https URL`);
    if (!p || typeof p.signature !== "string" || p.signature.length < 40) bad.push(`platforms.${key}.signature is missing`);
    if (p && p.size !== undefined && !(Number.isInteger(p.size) && p.size > 0)) bad.push(`platforms.${key}.size must be a positive whole number`);
  }
  if (m.notes !== undefined && typeof m.notes !== "string") bad.push("notes must be text");
  if (m.skink !== undefined) {
    const k = m.skink;
    if (!["feature", "maintenance", "security"].includes(k.type)) bad.push("skink.type must be feature, maintenance or security");
    if (k.min_supported && !SEMVER.test(k.min_supported)) bad.push("skink.min_supported must be a semantic version or empty");
    else if (k.min_supported && SEMVER.test(m.version?.replace(/^v/, "") || "") && cmp(k.min_supported, m.version.replace(/^v/, "")) > 0) bad.push("skink.min_supported can't be newer than the release itself");
    if (k.notes_url && !String(k.notes_url).startsWith("https://github.com/")) bad.push("skink.notes_url must be a github.com link");
  }
  return bad;
}

function main() {
  const [mode, version, latestPath, assetsPath] = process.argv.slice(2);
  const changelog = fs.readFileSync(path.join(root, "CHANGELOG.md"), "utf8");
  const info = section(changelog, version);
  if (!info) {
    console.error(`CHANGELOG.md has no "## [${version}]" section. Add the release notes before tagging.`);
    process.exit(1);
  }
  if (mode === "notes") {
    process.stdout.write(info.notes + "\n");
  } else if (mode === "manifest") {
    const manifest = JSON.parse(fs.readFileSync(latestPath, "utf8"));
    const raw = JSON.parse(fs.readFileSync(assetsPath, "utf8"));
    const assets = Array.isArray(raw) ? raw : raw.assets || [];
    const out = augment(manifest, version, info, assets);
    const problems = validateManifest(out, version);
    if (problems.length) {
      console.error("latest.json is not valid, so it was not published:\n  - " + problems.join("\n  - "));
      process.exit(1);
    }
    fs.writeFileSync(latestPath, JSON.stringify(out, null, 2) + "\n");
    console.log(`latest.json: ${info.type} update ${version}, ${Object.keys(manifest.platforms || {}).length} platforms`);
  } else {
    console.error("usage: updater-manifest.mjs notes <version> | manifest <version> <latest.json> <assets.json>");
    process.exit(2);
  }
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) main();
