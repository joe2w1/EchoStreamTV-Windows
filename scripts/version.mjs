// The app version lives in VERSION. These files carry a copy, which must match it:
//   package.json, package-lock.json (twice), src-tauri/Cargo.toml, src-tauri/Cargo.lock,
//   src-tauri/tauri.conf.json.
// The Rust code reads its version from Cargo.toml (CARGO_PKG_VERSION) and the frontend from
// VERSION (vite.config.ts), so nothing else needs editing for a new version.
//
//   node scripts/version.mjs            check every copy; exit 1 and list the ones that differ
//   node scripts/version.mjs set 1.9.0  write the version to VERSION and every copy
import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const SEMVER = /^\d+\.\d+\.\d+$/;

// Each copy: a file, a pattern whose group 2 is the version, and how many times it must occur.
const COPIES = [
  { file: "package.json", re: /^(  "version": ")([^"]+)(")/m, count: 1 },
  { file: "package-lock.json", re: /^(  "name": "echostream-tv-windows",\r?\n  "version": ")([^"]+)(")/m, count: 1 },
  { file: "package-lock.json", re: /^(    "": \{\r?\n      "name": "echostream-tv-windows",\r?\n      "version": ")([^"]+)(")/m, count: 1 },
  { file: "src-tauri/Cargo.toml", re: /^(\[package\]\r?\nname = "echostream-tv"\r?\nversion = ")([^"]+)(")/m, count: 1 },
  { file: "src-tauri/Cargo.lock", re: /^(name = "echostream-tv"\r?\nversion = ")([^"]+)(")/m, count: 1 },
  { file: "src-tauri/tauri.conf.json", re: /^(  "version": ")([^"]+)(")/m, count: 1 },
];

const read = (f) => readFileSync(join(root, f), "utf8");
const [cmd, arg] = process.argv.slice(2);

if (cmd === "set") {
  if (!SEMVER.test(arg ?? "")) {
    console.error(`Usage: node scripts/version.mjs set <major.minor.patch> (got "${arg ?? ""}")`);
    process.exit(2);
  }
  writeFileSync(join(root, "VERSION"), `${arg}\n`);
  for (const { file, re } of COPIES) {
    const text = read(file);
    if (!re.test(text)) {
      console.error(`${file}: the version field was not found; nothing more was written.`);
      process.exit(1);
    }
    writeFileSync(join(root, file), text.replace(re, `$1${arg}$3`));
  }
  console.log(`Version set to ${arg} in VERSION and ${COPIES.length} copies.`);
} else if (cmd === undefined || cmd === "check") {
  const version = read("VERSION").trim();
  const problems = [];
  if (!SEMVER.test(version)) problems.push(`VERSION: "${version}" is not major.minor.patch`);
  for (const { file, re } of COPIES) {
    const m = read(file).match(re);
    if (!m) problems.push(`${file}: version field not found`);
    else if (m[2] !== version) problems.push(`${file}: ${m[2]} (VERSION is ${version})`);
  }
  if (problems.length) {
    console.error(`Version mismatch. Fix with: node scripts/version.mjs set ${version}\n  ${problems.join("\n  ")}`);
    process.exit(1);
  }
  console.log(`Version ${version}: VERSION and all ${COPIES.length} copies match.`);
} else {
  console.error("Usage: node scripts/version.mjs [check | set <major.minor.patch>]");
  process.exit(2);
}
