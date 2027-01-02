// Tests for the release helper that completes the auto-update manifest (node --test).
import test from "node:test";
import assert from "node:assert/strict";
import { section, augment, validateManifest } from "../scripts/updater-manifest.mjs";

const CHANGELOG = `# Changelog

## [Unreleased]
Type: feature

## [0.5.1] - 2027-01-03
Type: security · Minimum supported version: 0.5.0
### Fixes
- Closed a hole

## [0.5.0] - 2026-12-30
Type: feature
- First open-source release
`;

const sig = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIHRhdXJpIHNlY3JldCBrZXkK";
const base = () => ({
  version: "0.5.1",
  notes: "",
  pub_date: "2027-01-03T00:00:00Z",
  platforms: {
    "windows-x86_64": { url: "https://github.com/Straategem/skink-sync/releases/download/v0.5.1/Skink%20Sync_0.5.1_x64-setup.exe", signature: sig },
    "darwin-aarch64": { url: "https://github.com/Straategem/skink-sync/releases/download/v0.5.1/Skink.Sync.app.tar.gz", signature: sig },
  },
});

test("reads one version's notes, type and minimum from CHANGELOG.md", () => {
  const s = section(CHANGELOG, "0.5.1");
  assert.equal(s.type, "security");
  assert.equal(s.min_supported, "0.5.0");
  assert.equal(s.notes, "### Fixes\n- Closed a hole");
  assert.equal(section(CHANGELOG, "0.5.0").type, "feature");
  assert.equal(section(CHANGELOG, "0.5.0").min_supported, "");
  assert.equal(section(CHANGELOG, "9.9.9"), null, "a missing version is reported, not guessed");
});

test("adds notes, type and sizes without touching the signed fields", () => {
  const m = base();
  const before = JSON.stringify(m.platforms["windows-x86_64"]);
  const out = augment(m, "0.5.1", section(CHANGELOG, "0.5.1"), [{ name: "Skink Sync_0.5.1_x64-setup.exe", size: 4199097 }]);
  assert.equal(out.platforms["windows-x86_64"].size, 4199097, "size matched by the decoded file name");
  assert.equal(out.platforms["darwin-aarch64"].size, undefined, "no size invented for an unknown asset");
  const { size, ...signed } = out.platforms["windows-x86_64"];
  assert.equal(JSON.stringify(signed), before, "url and signature unchanged");
  assert.deepEqual(out.skink, { type: "security", min_supported: "0.5.0", notes_url: "https://github.com/Straategem/skink-sync/releases/tag/v0.5.1" });
  assert.deepEqual(validateManifest(out, "0.5.1"), []);
});

test("refuses to relabel a manifest built for another version", () => {
  assert.throws(() => augment(base(), "0.6.0", section(CHANGELOG, "0.5.1"), []), /not 0\.6\.0/);
});

test("the manifest contract rejects anything installed copies can't safely use", () => {
  const cases = [
    [null, /JSON object/],
    [{ ...base(), version: "latest" }, /semantic version/],
    [{ ...base(), platforms: {} }, /at least one platform/],
    [{ ...base(), platforms: { "windows-x86_64": { url: "http://example.com/x.exe", signature: sig } } }, /https URL/],
    [{ ...base(), platforms: { "windows-x86_64": { url: "https://example.com/x.exe", signature: "" } } }, /signature/],
    [{ ...base(), platforms: { "amiga-68k": { url: "https://example.com/x", signature: sig } } }, /unknown platform/],
    [{ ...base(), platforms: { "windows-x86_64": { url: "https://e.com/x", signature: sig, size: -1 } } }, /positive whole number/],
    [{ ...base(), skink: { type: "urgent" } }, /skink\.type/],
    [{ ...base(), skink: { type: "feature", min_supported: "0.9.0" } }, /newer than the release/],
    [{ ...base(), skink: { type: "feature", notes_url: "https://evil.example/notes" } }, /github\.com/],
  ];
  for (const [m, re] of cases) {
    const problems = validateManifest(m, m?.version === "latest" ? undefined : "0.5.1");
    assert.ok(problems.some((p) => re.test(p)), `${JSON.stringify(m)?.slice(0, 80)} -> ${problems.join("; ")}`);
  }
  assert.match(validateManifest(base(), "0.5.2").join(), /expected 0\.5\.2/);
});

test("the real CHANGELOG.md has a valid, typed section for every released version", async () => {
  const fs = await import("node:fs");
  const text = fs.readFileSync(new URL("../CHANGELOG.md", import.meta.url), "utf8");
  const versions = [...text.matchAll(/^## \[(\d+\.\d+\.\d+)\]/gm)].map((m) => m[1]);
  assert.ok(versions.length >= 1);
  for (const v of versions) {
    const s = section(text, v);
    assert.ok(["feature", "maintenance", "security"].includes(s.type), v);
    assert.ok(s.notes.length > 0, `${v} has notes`);
  }
});
