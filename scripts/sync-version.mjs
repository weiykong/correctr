#!/usr/bin/env node
// The app version is `version` in src-tauri/Cargo.toml.
// Tauri reads it from there (tauri.conf.json has no version field).
// package.json and the root of package-lock.json must match.
//
//   node scripts/sync-version.mjs --check   # fail if they differ
//   node scripts/sync-version.mjs --print   # print the Cargo.toml version
//   node scripts/sync-version.mjs           # copy Cargo.toml into package.json and package-lock.json

import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const args = new Set(process.argv.slice(2));

const cargo = readFileSync(join(root, "src-tauri/Cargo.toml"), "utf8");
const match = cargo.match(/^version = "([^"]+)"/m);
if (!match) {
  console.error("version not found at the start of a line in src-tauri/Cargo.toml");
  process.exit(1);
}
const version = match[1];
if (!/^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/.test(version)) {
  console.error(`Cargo.toml version ${version} is not semver`);
  process.exit(1);
}

if (args.has("--print")) {
  process.stdout.write(`${version}\n`);
}

function rootVersions(path, count) {
  const text = readFileSync(join(root, path), "utf8");
  const found = [];
  const re = /"version": "([^"]+)"/g;
  let m;
  while ((m = re.exec(text)) && found.length < count) {
    found.push(m[1]);
  }
  return { text, found };
}

function replaceFirstVersions(text, version, count) {
  let n = 0;
  return text.replace(/"version": "[^"]+"/g, (hit) => {
    n += 1;
    return n <= count ? `"version": "${version}"` : hit;
  });
}

const pkg = rootVersions("package.json", 1);
const lock = rootVersions("package-lock.json", 2);
const mismatches = [];
if (pkg.found[0] !== version) {
  mismatches.push(`package.json version is ${pkg.found[0] ?? "missing"}`);
}
if (lock.found[0] !== version || lock.found[1] !== version) {
  mismatches.push(
    `package-lock.json root versions are ${lock.found[0] ?? "missing"} and ${lock.found[1] ?? "missing"}`,
  );
}

if (args.has("--check")) {
  if (mismatches.length) {
    console.error(
      `App version must come from src-tauri/Cargo.toml (${version}).\n` +
        mismatches.map((m) => `  - ${m}`).join("\n") +
        "\nRun: node scripts/sync-version.mjs",
    );
    process.exit(1);
  }
  if (!args.has("--print")) {
    console.log(`version ${version} matches Cargo.toml, package.json, and package-lock.json`);
  }
  process.exit(0);
}

if (args.has("--print")) {
  process.exit(0);
}

if (mismatches.length === 0) {
  console.log(`version ${version} already matches`);
  process.exit(0);
}

writeFileSync(join(root, "package.json"), replaceFirstVersions(pkg.text, version, 1));
writeFileSync(join(root, "package-lock.json"), replaceFirstVersions(lock.text, version, 2));
console.log(`set package.json and package-lock.json to ${version}`);
