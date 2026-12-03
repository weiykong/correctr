#!/usr/bin/env node
// Print one CHANGELOG.md section for the release workflow.
//
//   node scripts/changelog-notes.mjs 0.1.0
//   node scripts/changelog-notes.mjs --check          # 0.1.0 section is non-empty
//   node scripts/changelog-notes.mjs --check 0.1.0

import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const args = process.argv.slice(2);
const check = args.includes("--check");
const version = args.find((a) => !a.startsWith("--")) || (check ? "0.1.0" : "");
if (!version) {
  console.error("usage: changelog-notes.mjs [--check] <version>");
  process.exit(1);
}

const text = readFileSync(join(root, "CHANGELOG.md"), "utf8");
const lines = text.split(/\r?\n/);
const escaped = version.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
const header = new RegExp(`^## \\[${escaped}\\](?:\\s|$)`);
const start = lines.findIndex((line) => header.test(line));
if (start < 0) {
  console.error(`CHANGELOG.md has no "## [${version}]" section`);
  process.exit(1);
}

const body = [];
for (let i = start + 1; i < lines.length; i++) {
  if (lines[i].startsWith("## ")) break;
  body.push(lines[i]);
}
const notes = [lines[start], ...body].join("\n").trim();
const prose = body.join("\n").trim();
if (!prose) {
  console.error(`CHANGELOG.md section ${version} is empty`);
  process.exit(1);
}

if (check) {
  console.log(`changelog section ${version} ok (${prose.length} chars)`);
  process.exit(0);
}

process.stdout.write(`${notes}\n`);
