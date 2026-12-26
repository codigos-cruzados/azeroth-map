#!/usr/bin/env node
/**
 * Enforces the Rust crate graph of `docs/webgpu-architecture.md` (sections 2 and 19).
 *
 * The workspace holds nine crates. The pure crates must stay pure, so each crate may depend
 * on the workspace crates listed in {@link ALLOWED_WORKSPACE_DEPENDENCIES} and on nothing else internal:
 *
 * - `wowread` (pure parsers) depends on no workspace crate.
 * - `navmesh` (pure adapter over the Recast and Detour port) depends on no workspace crate and is the only
 *   crate that may declare `navmesh-rs`.
 * - `routedata` (pure route-data formats) depends on no workspace crate.
 * - `router` (pure route planner types) depends on `navmesh` and `routedata`.
 * - `bakers` (pure transforms) depends on `wowread` and `navmesh`.
 * - `impostor` (headless GPU baker) depends on `bakers`.
 * - `basis` (safe Basis Universal encoder) depends on `impostor`.
 * - `routerd` (I/O, threads, HTTP, logging) depends on `router`, `navmesh` and `routedata`.
 * - `cli` (I/O, threads, logging) depends on `wowread`, `bakers`, `navmesh`, `routedata`, `impostor` and `basis`.
 *
 * The graph is read from `cargo metadata`. Usage:
 *
 * - `node scripts/check-crate-graph.mjs` runs `cargo metadata` in the repository root.
 * - `node scripts/check-crate-graph.mjs <metadata.json>` reads a saved `cargo metadata` document instead.
 *
 * The exit code is 0 when the graph follows the rules and 1 otherwise. Logs are JSON lines on stderr.
 */
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

/**
 * Workspace crates that each pure or I/O crate may depend on. A crate missing from this map is a violation,
 * so a new crate needs a decision before it lands.
 *
 * @type {ReadonlyMap<string, readonly string[]>}
 */
const ALLOWED_WORKSPACE_DEPENDENCIES = new Map([
  ["wowread", []],
  ["navmesh", []],
  ["routedata", []],
  ["router", ["navmesh", "routedata"]],
  ["bakers", ["wowread", "navmesh"]],
  ["impostor", ["bakers"]],
  ["basis", ["impostor"]],
  ["routerd", ["router", "navmesh", "routedata"]],
  ["cli", ["wowread", "bakers", "navmesh", "routedata", "impostor", "basis"]],
]);

/**
 * Repository root, used as the working directory of `cargo metadata`.
 */
const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");

/**
 * Writes one structured log record as a JSON line on stderr.
 *
 * @param {"debug" | "info" | "warn" | "error"} level Severity of the record.
 * @param {string} event Stable event name in English, for example `crate_graph.violation`.
 * @param {Record<string, unknown>} fields Extra fields of the record. Never contains secrets.
 * @returns {void}
 */
function log(level, event, fields = {}) {
  process.stderr.write(`${JSON.stringify({ time: new Date().toISOString(), level, event, ...fields })}\n`);
}

/**
 * Loads the `cargo metadata` document, either from a file given on the command line or by running cargo.
 *
 * @param {string | undefined} metadataPath Path of a saved metadata document, or undefined to run cargo.
 * @returns {CargoMetadata} The parsed metadata document.
 * @throws {Error} When cargo exits with a non-zero status or the output is not valid JSON.
 */
function loadMetadata(metadataPath) {
  if (metadataPath !== undefined) {
    log("info", "crate_graph.metadata_file", { path: metadataPath });
    return /** @type {CargoMetadata} */ (JSON.parse(readFileSync(metadataPath, "utf8")));
  }
  const started = Date.now();
  const result = spawnSync("cargo", ["metadata", "--format-version", "1", "--no-deps"], {
    cwd: REPO_ROOT,
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
  });
  if (result.error !== undefined) {
    log("error", "crate_graph.cargo_failed", { message: result.error.message });
    throw result.error;
  }
  if (result.status !== 0) {
    log("error", "crate_graph.cargo_failed", { status: result.status, stderr: result.stderr.slice(0, 2000) });
    throw new Error(`cargo metadata exited with status ${String(result.status)}`);
  }
  log("info", "crate_graph.cargo_metadata", { durationMs: Date.now() - started });
  return /** @type {CargoMetadata} */ (JSON.parse(result.stdout));
}

/**
 * Checks every workspace crate against {@link ALLOWED_WORKSPACE_DEPENDENCIES}.
 *
 * A dependency counts as internal when its name is a workspace member and it has no registry source (path
 * dependency). Development and build dependencies count too, so a test helper cannot reintroduce a cycle.
 *
 * @param {CargoMetadata} metadata The `cargo metadata` document.
 * @returns {string[]} One message per violation. An empty array means the graph is valid.
 */
function findViolations(metadata) {
  const members = new Map(metadata.packages.map((crate) => [crate.name, crate]));
  /** @type {string[]} */
  const violations = [];

  for (const expected of ALLOWED_WORKSPACE_DEPENDENCIES.keys()) {
    if (!members.has(expected)) {
      violations.push(`crate ${expected} is missing from the workspace`);
    }
  }

  for (const crate of metadata.packages) {
    const allowed = ALLOWED_WORKSPACE_DEPENDENCIES.get(crate.name);
    if (allowed === undefined) {
      violations.push(`crate ${crate.name} has no entry in the allow-list; decide its graph rule first`);
      continue;
    }
    for (const dependency of crate.dependencies) {
      const isInternal = members.has(dependency.name) && dependency.source === null;
      if (isInternal && !allowed.includes(dependency.name)) {
        violations.push(
          `crate ${crate.name} must not depend on ${dependency.name} (allowed: ${allowed.join(", ") || "none"})`,
        );
      }
      const isLibrary = dependency.name === "navmesh-rs" && dependency.source !== null;
      if (isLibrary && crate.name !== "navmesh") {
        violations.push(`crate ${crate.name} must not depend on navmesh-rs (only navmesh may)`);
      }
    }
  }
  return violations;
}

/**
 * Runs the check and sets the process exit code.
 *
 * @returns {void}
 */
function main() {
  const metadataPath = process.argv[2] === undefined ? undefined : resolve(process.argv[2]);
  const metadata = loadMetadata(metadataPath);
  const violations = findViolations(metadata);
  if (violations.length === 0) {
    log("info", "crate_graph.ok", { crates: [...ALLOWED_WORKSPACE_DEPENDENCIES.keys()] });
    return;
  }
  for (const message of violations) {
    log("error", "crate_graph.violation", { message });
  }
  process.exitCode = 1;
}

try {
  main();
} catch (error) {
  log("error", "crate_graph.failed", {
    message: error instanceof Error ? error.message : String(error),
    stack: error instanceof Error ? error.stack : undefined,
  });
  process.exitCode = 1;
}

/**
 * Subset of the `cargo metadata` document that this check reads.
 *
 * @typedef {object} CargoMetadata
 * @property {CargoPackage[]} packages Workspace packages (with `--no-deps`, the workspace members only).
 */

/**
 * One package of the `cargo metadata` document.
 *
 * @typedef {object} CargoPackage
 * @property {string} name Crate name.
 * @property {CargoDependency[]} dependencies Declared dependencies of the crate.
 */

/**
 * One declared dependency of a crate.
 *
 * @typedef {object} CargoDependency
 * @property {string} name Dependency crate name.
 * @property {string | null} source Registry or git source; null for path dependencies.
 */
