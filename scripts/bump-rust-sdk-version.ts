#!/usr/bin/env bun

import { readFileSync, writeFileSync } from "node:fs";

const part = process.argv[2];
if (!part || !["patch", "minor", "major"].includes(part)) {
  console.error("usage: mise run sdk-rust patch|minor|major");
  process.exit(1);
}
const bump = part as "patch" | "minor" | "major";

const manifestPath = process.env.TAKO_RUST_SDK_MANIFEST ?? "sdk/rust/Cargo.toml";
const macrosManifestPath = process.env.TAKO_RUST_MACROS_MANIFEST ?? "sdk/rust/macros/Cargo.toml";
const lockPath = process.env.TAKO_CARGO_LOCK ?? "Cargo.lock";

function nextVersion(version: string, part: "patch" | "minor" | "major"): string {
  const match = version.match(/^(\d+)\.(\d+)\.(\d+)$/);
  if (!match) {
    throw new Error(`Rust SDK version must be MAJOR.MINOR.PATCH, got ${version}`);
  }

  let major = Number(match[1]);
  let minor = Number(match[2]);
  let patch = Number(match[3]);

  if (part === "major") {
    major += 1;
    minor = 0;
    patch = 0;
  } else if (part === "minor") {
    minor += 1;
    patch = 0;
  } else {
    patch += 1;
  }

  return `${major}.${minor}.${patch}`;
}

function manifestVersion(path: string): string {
  const match = readFileSync(path, "utf8").match(
    /^\[package\]\n(?:[^\n]*\n)*?^version = "([^"]+)"/m,
  );
  if (!match) {
    throw new Error(`could not find [package] version in ${path}`);
  }
  return match[1]!;
}

function updateManifest(path: string, version: string) {
  const input = readFileSync(path, "utf8");
  const output = input.replace(
    /(^\[package\]\n(?:[^\n]*\n)*?^version = ")([^"]+)(")/m,
    `$1${version}$3`,
  );

  if (output === input) {
    throw new Error(`could not find [package] version in ${path}`);
  }

  writeFileSync(path, output);
}

function updateMacroDependency(path: string, version: string) {
  const input = readFileSync(path, "utf8");
  const output = input.replace(/(tako-macros = \{ version = "=)[^"]+(")/, `$1${version}$2`);

  if (output === input) {
    throw new Error(`could not find the tako-macros dependency in ${path}`);
  }

  writeFileSync(path, output);
}

function updateLock(path: string, version: string) {
  const input = readFileSync(path, "utf8");
  const output = input.replace(
    /(\[\[package\]\]\nname = "tako(?:-macros)?"\nversion = ")([^"]+)(")/g,
    `$1${version}$3`,
  );

  for (const name of ["tako", "tako-macros"]) {
    if (
      !new RegExp(`\\[\\[package\\]\\]\\nname = "${name}"\\nversion = "${version}"`).test(output)
    ) {
      throw new Error(`could not find ${name} version ${version} in ${path}`);
    }
  }

  writeFileSync(path, output);
}

try {
  const oldVersion = manifestVersion(manifestPath);
  const macrosVersion = manifestVersion(macrosManifestPath);
  if (macrosVersion !== oldVersion) {
    throw new Error(`tako and tako-macros must share a version: ${oldVersion} != ${macrosVersion}`);
  }
  const newVersion = nextVersion(oldVersion, bump);
  updateManifest(manifestPath, newVersion);
  updateManifest(macrosManifestPath, newVersion);
  updateMacroDependency(manifestPath, newVersion);
  updateLock(lockPath, newVersion);
  console.log(`Rust SDK version: ${oldVersion} -> ${newVersion}`);
} catch (error) {
  console.error(error instanceof Error ? error.message : String(error));
  process.exit(1);
}
