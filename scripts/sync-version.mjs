import { readFile, writeFile } from "node:fs/promises";
import { resolve } from "node:path";

const WORKSPACE_CRATES = new Set(["xcfx-node", "xcfx-node-napi", "xcfx-state"]);

const rootDir = resolve(import.meta.dirname, "..");
const checkOnly = process.argv.includes("--check");

const packageJson = JSON.parse(
  await readFile(resolve(rootDir, "package.json"), "utf8"),
);
const version = packageJson.version;
if (typeof version !== "string" || version.length === 0) {
  throw new Error("Root package.json must define a non-empty version string.");
}

const cargoTomlPath = resolve(rootDir, "Cargo.toml");
const cargoToml = await readFile(cargoTomlPath, "utf8");
const updatedCargoToml = updateWorkspaceVersion(cargoToml, version);

const cargoLockPath = resolve(rootDir, "Cargo.lock");
const cargoLock = await readFile(cargoLockPath, "utf8");
const updatedCargoLock = updateCargoLockVersions(cargoLock, version);

if (checkOnly) {
  const mismatches = [];
  if (cargoToml !== updatedCargoToml) mismatches.push("Cargo.toml");
  if (cargoLock !== updatedCargoLock) mismatches.push("Cargo.lock");
  if (mismatches.length > 0) {
    console.error(
      `Version mismatch with package.json (${version}): ${mismatches.join(", ")}. Run "node scripts/sync-version.mjs" to sync.`,
    );
    process.exit(1);
  }
  console.log(`Versions in sync (${version}).`);
} else {
  if (cargoToml !== updatedCargoToml) {
    await writeFile(cargoTomlPath, updatedCargoToml, "utf8");
  }
  if (cargoLock !== updatedCargoLock) {
    await writeFile(cargoLockPath, updatedCargoLock, "utf8");
  }
}

function updateWorkspaceVersion(content, targetVersion) {
  let inWorkspacePackage = false;
  let replaced = false;
  const lines = content.split(/\r?\n/);
  const eol = content.includes("\r\n") ? "\r\n" : "\n";

  const updated = lines.map((line) => {
    const trimmed = line.trim();
    if (trimmed.startsWith("[")) {
      inWorkspacePackage = trimmed === "[workspace.package]";
      return line;
    }
    if (
      inWorkspacePackage &&
      !replaced &&
      /^version\s*=\s*"[^"]*"/.test(trimmed)
    ) {
      replaced = true;
      return line.replace(/(version\s*=\s*)"[^"]*"/, `$1"${targetVersion}"`);
    }
    return line;
  });

  if (!replaced) {
    throw new Error(
      "Could not find [workspace.package] version in Cargo.toml.",
    );
  }
  return updated.join(eol);
}

function updateCargoLockVersions(content, targetVersion) {
  let currentPackage = null;
  const found = new Set();
  const lines = content.split(/\r?\n/);
  const eol = content.includes("\r\n") ? "\r\n" : "\n";

  const updated = lines.map((line) => {
    const trimmed = line.trim();
    if (trimmed === "[[package]]") {
      currentPackage = null;
      return line;
    }
    const nameMatch = /^name\s*=\s*"([^"]+)"/.exec(trimmed);
    if (nameMatch !== null) {
      currentPackage = nameMatch[1];
      return line;
    }
    if (
      currentPackage !== null &&
      WORKSPACE_CRATES.has(currentPackage) &&
      /^version\s*=\s*"[^"]*"/.test(trimmed)
    ) {
      found.add(currentPackage);
      const next = line.replace(
        /(version\s*=\s*)"[^"]*"/,
        `$1"${targetVersion}"`,
      );
      currentPackage = null;
      return next;
    }
    return line;
  });

  for (const crateName of WORKSPACE_CRATES) {
    if (!found.has(crateName)) {
      throw new Error(`Could not find package "${crateName}" in Cargo.lock.`);
    }
  }
  return updated.join(eol);
}
