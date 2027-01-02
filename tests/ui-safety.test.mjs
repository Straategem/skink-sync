// Tests for the UI's HTML escaping (node --test). The UI is one plain browser script with no build
// step, so the helpers are lifted out of ui/app.js by name and evaluated on their own.
import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import vm from "node:vm";

const src = fs.readFileSync(new URL("../ui/app.js", import.meta.url), "utf8");
function lift(name) {
  const one = src.match(new RegExp(`^const ${name} = .*;$`, "m"));
  if (one) return one[0];
  const start = src.search(new RegExp(`^function ${name}\\(`, "m"));
  assert.ok(start >= 0, `ui/app.js must define ${name}`);
  const end = src.indexOf("\n}\n", start);
  return src.slice(start, end + 2);
}
const ctx = vm.createContext({});
vm.runInContext(`${lift("esc")}\n${lift("notesHtml")}\nthis.esc = esc; this.notesHtml = notesHtml;`, ctx);
const { esc, notesHtml } = ctx;

const HOSTILE = [
  `<img src=x onerror=alert(1)>`,
  `"><script>alert(1)</script>`,
  `' onmouseover='alert(1)`,
  `a&b<c>d"e'f`,
];

test("esc() neutralises every HTML-significant character", () => {
  assert.equal(esc(`a&b<c>d"e'f`), "a&amp;b&lt;c&gt;d&quot;e&#39;f");
  for (const h of HOSTILE) assert.doesNotMatch(esc(h), /[<>"']/, h);
  assert.equal(esc(null), "");
  assert.equal(esc(undefined), "");
  assert.equal(esc(42), "42");
});

test("release notes are formatted but can never inject markup", () => {
  const html = notesHtml(`### Fixes <script>x</script>\n- **bold** and \`code\`\n- <img src=x onerror=alert(1)>\nplain "text"`);
  assert.match(html, /<h4>Fixes &lt;script&gt;x&lt;\/script&gt;<\/h4>/);
  assert.match(html, /<li><b>bold<\/b> and <code>code<\/code><\/li>/);
  assert.doesNotMatch(html, /<img|<script/);
  assert.match(html, /<p>plain &quot;text&quot;<\/p>/);
  assert.match(notesHtml(""), /No release notes/);
});

test("dialog titles and toasts are set as plain text, so names shown in them can't inject markup", () => {
  // modal(`Versions — ${job.name}`, …) and toast(`${out.name} added`) interpolate user-chosen names
  // without esc(). That is safe only because these two sinks use textContent. If either ever
  // switches to innerHTML, every caller must escape first, and this test will say so.
  assert.match(lift("modal"), /\$\("#modal-title"\)\.textContent = title;/);
  assert.match(lift("toast"), /\.textContent = msg;/);
  assert.doesNotMatch(lift("toast"), /innerHTML/);
});
