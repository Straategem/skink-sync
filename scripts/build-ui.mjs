// Produce an obfuscated, minified copy of the UI for the shipped build.
//
// `ui/` stays human-readable: it is the source, and it is what the browser preview and `tauri dev`
// serve. `tauri build` runs this script first (see tauri.conf.json `beforeBuildCommand`) to generate
// `ui-dist/`, which is what gets embedded in the release binary. Keeping the two apart means casual
// inspection of the shipped app sees mangled, string-encoded JavaScript instead of the source, while
// development stays easy.
//
// Run manually with:  node scripts/build-ui.mjs

import { readFileSync, writeFileSync, mkdirSync, copyFileSync, rmSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
// The obfuscator/minifier packages are imported lazily, only on the non-raw path below, so `--raw`
// (dev and CI) runs with Node alone and needs no `npm install`.

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const src = join(root, "ui");
const out = join(root, "ui-dist");
// `--raw` (used by `tauri dev`) copies the source across untouched so development stays debuggable;
// the default path obfuscates, for `tauri build`.
const raw = process.argv.includes("--raw");

rmSync(out, { recursive: true, force: true });
mkdirSync(out, { recursive: true });

if (raw) {
  for (const f of ["index.html", "app.js", "styles.css", "brand.png", "brand-mark.png"]) copyFileSync(join(src, f), join(out, f));
  console.log("ui-dist built (raw copy, for dev).");
  process.exit(0);
}

// --- JavaScript: obfuscate (includes minification) ---------------------------------------------
// Settings chosen to be strong but safe for this vanilla-JS app:
//  - string array + base64 hides literals (Tauri command names, URLs, messages) from a `strings`
//    dump; they still decode to identical values at runtime.
//  - identifiers are mangled, but globals and object keys are left alone, because command names and
//    JSON field names are sent to the Rust backend and must not change.
//  - selfDefending / debugProtection are OFF on purpose: they break under some WebViews and only
//    annoy legitimate users; they are not worth the reliability risk here.
const { default: JavaScriptObfuscator } = await import("javascript-obfuscator");
const { default: CleanCSS } = await import("clean-css");
const { minify: minifyHtml } = await import("html-minifier-terser");

const js = readFileSync(join(src, "app.js"), "utf8");
const obf = JavaScriptObfuscator.obfuscate(js, {
  compact: true,
  identifierNamesGenerator: "mangled-shuffled",
  renameGlobals: false,
  transformObjectKeys: false,
  stringArray: true,
  stringArrayThreshold: 1,
  stringArrayEncoding: ["base64"],
  stringArrayRotate: true,
  stringArrayShuffle: true,
  stringArrayIndexShift: true,
  splitStrings: true,
  splitStringsChunkLength: 10,
  numbersToExpressions: true,
  simplify: true,
  unicodeEscapeSequence: false,
  selfDefending: false,
  debugProtection: false,
  disableConsoleOutput: false,
}).getObfuscatedCode();
writeFileSync(join(out, "app.js"), obf);

// --- CSS: minify ------------------------------------------------------------------------------
const css = readFileSync(join(src, "styles.css"), "utf8");
writeFileSync(join(out, "styles.css"), new CleanCSS({ level: 2 }).minify(css).styles);

// --- HTML: minify -----------------------------------------------------------------------------
const html = readFileSync(join(src, "index.html"), "utf8");
writeFileSync(
  join(out, "index.html"),
  await minifyHtml(html, {
    collapseWhitespace: true,
    removeComments: true,
    minifyCSS: true,
    minifySVG: false,
  }),
);

// --- Static assets ----------------------------------------------------------------------------
for (const f of ["brand.png", "brand-mark.png"]) copyFileSync(join(src, f), join(out, f));

console.log("ui-dist built (obfuscated).");
