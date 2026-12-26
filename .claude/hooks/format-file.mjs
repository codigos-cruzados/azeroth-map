#!/usr/bin/env node
/**
 * PostToolUse formatter for Claude Code (wired in `.claude/settings.json` on Edit and Write).
 *
 * After an edit, formats and lints the touched file by its extension, using the tools the repository already
 * pins:
 *
 * - `.ts`, `.js`, `.mjs`, `.cjs`: ESLint with `--fix`, then Prettier.
 * - `.svelte`, `.json`, `.md`, `.css`, `.yml`, `.yaml`: Prettier.
 * - `.rs`: rustfmt.
 *
 * It never fails the edit: the hook always exits with 0. When a tool reports problems, they are returned to the
 * agent as `additionalContext` in the hook output, so the agent sees them and can fix them. Tools that are not
 * installed yet are skipped with a log line. The hook reads its input from stdin and logs JSON lines on stderr.
 */
import { spawnSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { extname, isAbsolute, join, resolve } from "node:path";

/**
 * Maximum number of characters of tool output returned to the agent per file.
 */
const MAX_REPORT_CHARS = 4000;

/**
 * Timeout for one formatter run, in milliseconds.
 */
const TOOL_TIMEOUT_MS = 60_000;

/**
 * Writes one structured log record as a JSON line on stderr.
 *
 * @param {"debug" | "info" | "warn" | "error"} level Severity of the record.
 * @param {string} event Stable English event name, for example `format.failed`.
 * @param {Record<string, unknown>} fields Extra fields. Never contains file contents.
 * @returns {void}
 */
function log(level, event, fields = {}) {
  process.stderr.write(`${JSON.stringify({ time: new Date().toISOString(), level, event, component: "format-file", ...fields })}\n`);
}

/**
 * Project root: the directory Claude Code sets in `CLAUDE_PROJECT_DIR`, or the working directory.
 *
 * @returns {string} Absolute path of the project root.
 */
function projectRoot() {
  return resolve(process.env.CLAUDE_PROJECT_DIR ?? process.cwd());
}

/**
 * Describes one formatting step: the executable, its arguments and a short label for the logs.
 *
 * @typedef {object} ToolStep
 * @property {string} label Short name of the tool, for example `prettier`.
 * @property {string} executable Path of the executable to run (a Node script or a binary).
 * @property {string[]} args Arguments, with the file as the last one.
 * @property {boolean} viaNode When true, the executable is a JavaScript file run with the current Node binary.
 */

/**
 * Chooses the formatting steps for one file, by its extension. Steps whose tool is not installed are skipped.
 *
 * @param {string} filePath Absolute path of the touched file.
 * @param {string} root Absolute path of the project root.
 * @returns {ToolStep[]} The steps to run, in order.
 */
function stepsFor(filePath, root) {
  const extension = extname(filePath).toLowerCase();
  const eslint = join(root, "node_modules", "eslint", "bin", "eslint.js");
  const prettier = join(root, "node_modules", "prettier", "bin", "prettier.cjs");
  /** @type {ToolStep[]} */
  const steps = [];

  if ([".ts", ".js", ".mjs", ".cjs"].includes(extension)) {
    steps.push({ label: "eslint", executable: eslint, args: ["--fix", "--no-warn-ignored", filePath], viaNode: true });
  }
  if ([".ts", ".js", ".mjs", ".cjs", ".svelte", ".json", ".md", ".css", ".yml", ".yaml"].includes(extension)) {
    steps.push({ label: "prettier", executable: prettier, args: ["--write", filePath], viaNode: true });
  }
  if (extension === ".rs") {
    steps.push({ label: "rustfmt", executable: "rustfmt", args: ["--edition", "2024", filePath], viaNode: false });
  }
  return steps.filter((step) => !step.viaNode || existsSync(step.executable));
}

/**
 * Runs one formatting step and returns its outcome. A tool that is not installed on this machine is skipped
 * and counts as passed.
 *
 * @param {ToolStep} step The step to run.
 * @param {string} root Absolute path of the project root, used as the working directory.
 * @returns {{ ok: boolean, output: string }} Whether the step passed, and the combined output of a failed run.
 */
function runStep(step, root) {
  const command = step.viaNode ? process.execPath : step.executable;
  const args = step.viaNode ? [step.executable, ...step.args] : step.args;
  const started = Date.now();
  const result = spawnSync(command, args, {
    cwd: root,
    encoding: "utf8",
    timeout: TOOL_TIMEOUT_MS,
    windowsHide: true,
  });
  if (result.error?.code === "ENOENT") {
    log("info", "format.skipped", { tool: step.label, reason: "tool not installed" });
    return { ok: true, output: "" };
  }
  const output = `${result.stdout ?? ""}${result.stderr ?? ""}`.trim();
  const ok = result.error === undefined && result.status === 0;
  log(ok ? "info" : "warn", ok ? "format.ok" : "format.failed", {
    tool: step.label,
    status: result.status,
    durationMs: Date.now() - started,
    error: result.error?.message,
  });
  return { ok, output };
}

/**
 * Formats and lints one file and collects the messages of the tools that failed.
 *
 * @param {string} filePath Absolute path of the touched file.
 * @param {string} root Absolute path of the project root.
 * @returns {string[]} One message per failed step, empty when every step passed or none ran.
 */
function formatFile(filePath, root) {
  /** @type {string[]} */
  const messages = [];
  for (const step of stepsFor(filePath, root)) {
    const outcome = runStep(step, root);
    if (!outcome.ok) {
      messages.push(`${step.label} reported problems in ${filePath}:\n${outcome.output.slice(0, MAX_REPORT_CHARS)}`);
    }
  }
  return messages;
}

/**
 * Hook entry point: reads the tool input, formats the file and prints the hook output.
 *
 * @returns {void}
 */
function main() {
  let hookInput = {};
  try {
    const raw = readFileSync(0, "utf8");
    hookInput = raw.trim() === "" ? {} : JSON.parse(raw);
  } catch (error) {
    log("error", "format.invalid_input", { message: error instanceof Error ? error.message : String(error) });
    return;
  }

  const toolInput = /** @type {{ tool_input?: { file_path?: unknown } }} */ (hookInput).tool_input ?? {};
  const rawPath = typeof toolInput.file_path === "string" ? toolInput.file_path : "";
  if (rawPath === "") {
    log("debug", "format.skipped", { reason: "no file_path" });
    return;
  }

  const root = projectRoot();
  const filePath = isAbsolute(rawPath) ? rawPath : resolve(root, rawPath);
  if (!existsSync(filePath)) {
    log("debug", "format.skipped", { reason: "file missing" });
    return;
  }

  const messages = formatFile(filePath, root);
  if (messages.length > 0) {
    // Exit 0 keeps the edit; the messages reach the agent as additional context.
    process.stdout.write(
      `${JSON.stringify({
        hookSpecificOutput: {
          hookEventName: "PostToolUse",
          additionalContext: messages.join("\n\n"),
        },
      })}\n`,
    );
  }
}

main();
