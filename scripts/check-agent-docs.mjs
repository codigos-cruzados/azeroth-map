#!/usr/bin/env node
/**
 * Validates agent documentation health for `mise run check`:
 *
 * 1. Runs `.claude/scripts/validate-artifacts.mjs --root <repo-root>` and fails on any validator error.
 * 2. Checks that LF-normalized root `AGENTS.md` stays at or below 22,000 UTF-8 bytes so Antigravity's
 *    24,000-byte per-file rule cap never truncates the trailing routing tables.
 *
 * Exit code is 0 when both checks pass and 1 otherwise. Logs are JSON lines on stderr.
 */
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

/** Repository root directory. */
const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");

/** Maximum allowed LF-normalized UTF-8 byte length for root `AGENTS.md` (2 KB margin under 24,000 B). */
const MAX_ROOT_AGENTS_BYTES = 22_000;

/**
 * Writes one structured JSON-line log record to stderr.
 *
 * @param {"info" | "warn" | "error"} level Severity level.
 * @param {string} event Constant event name.
 * @param {Record<string, unknown>} fields Structured fields to emit.
 */
function log(level, event, fields = {}) {
  process.stderr.write(`${JSON.stringify({ time: new Date().toISOString(), level, event, ...fields })}\n`);
}

/**
 * Parses the warning count reported by `validate-artifacts.mjs`.
 *
 * @param {string} output Combined validator stdout and stderr text.
 * @returns {number} Reported warning count, or `0` when absent.
 */
function parseWarningCount(output) {
  const match = output.match(/(\d+)\s+warning\(s\)/);
  if (match === null) {
    return 0;
  }
  return Number.parseInt(match[1], 10);
}

/**
 * Runs `.claude/scripts/validate-artifacts.mjs` against the repository root.
 *
 * @returns {{ readonly ok: boolean, readonly warnings: number }} Validation outcome and warning count.
 */
function runArtifactValidator() {
  const validatorPath = resolve(REPO_ROOT, ".claude", "scripts", "validate-artifacts.mjs");
  const result = spawnSync(process.execPath, [validatorPath, "--root", REPO_ROOT], {
    cwd: REPO_ROOT,
    encoding: "utf8",
  });
  if (result.error !== undefined) {
    log("error", "agent_docs.validator_spawn_failed", { message: result.error.message });
    return { ok: false, warnings: 0 };
  }
  const combined = `${result.stdout ?? ""}${result.stderr ?? ""}`;
  const warnings = parseWarningCount(combined);
  if (result.status !== 0) {
    log("error", "agent_docs.validator_failed", { status: result.status, output: combined.trim() });
    return { ok: false, warnings };
  }
  if (warnings > 0) {
    log("warn", "agent_docs.validator_warnings", { warnings, output: combined.trim() });
  }
  return { ok: true, warnings };
}

/**
 * Measures LF-normalized UTF-8 byte length of root `AGENTS.md`.
 *
 * @returns {number} Byte count after normalizing CRLF to LF.
 * @throws {Error} When `AGENTS.md` cannot be read.
 */
function measureRootAgentsBytes() {
  const raw = readFileSync(resolve(REPO_ROOT, "AGENTS.md"), "utf8");
  const normalized = raw.replace(/\r\n/g, "\n");
  return Buffer.byteLength(normalized, "utf8");
}

/**
 * Entry point running both agent-doc checks and setting `process.exitCode`.
 */
function main() {
  const validator = runArtifactValidator();
  const rootBytes = measureRootAgentsBytes();
  const withinBudget = rootBytes <= MAX_ROOT_AGENTS_BYTES;

  if (!withinBudget) {
    log("error", "agent_docs.root_bytes_exceeded", {
      root_bytes: rootBytes,
      max_root_bytes: MAX_ROOT_AGENTS_BYTES,
    });
  }

  if (!validator.ok || !withinBudget) {
    process.exitCode = 1;
    return;
  }

  log("info", "agent_docs.ok", {
    root_bytes: rootBytes,
    max_root_bytes: MAX_ROOT_AGENTS_BYTES,
    validator_warnings: validator.warnings,
  });
}

main();
