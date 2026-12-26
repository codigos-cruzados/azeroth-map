#!/usr/bin/env node
/**
 * PreToolUse guard for Claude Code (wired in `.claude/settings.json`).
 *
 * Blocks any tool call whose input touches a forbidden path:
 *
 * - `.me/sessions/` (exported session transcripts, never agent context), and
 * - the WoW install `<WOW_INSTALL>/_forever_` (a read-only data source; `WOW_INSTALL` resolves from the environment,
 *   then `<CLAUDE_PROJECT_DIR>/.env`, falling back to the owner's default install path).
 *
 * The hook reads the tool-call JSON on stdin. When a path matches, it writes the reason to stderr and exits with
 * code 2, which makes Claude Code reject the call and show the reason to the agent. Otherwise it exits with 0.
 * A malformed hook input fails open (exit 0) and is logged, so a broken hook never blocks the whole session.
 *
 * Logs are JSON lines on stderr. They never contain file contents, only the tool name and the rule that matched.
 */
import { existsSync, readFileSync } from "node:fs";
import { resolve } from "node:path";

/**
 * Default WoW install root used when neither `process.env.WOW_INSTALL` nor `.env` sets `WOW_INSTALL`.
 */
const DEFAULT_WOW_INSTALL = "G:/BattleNet/World of Warcraft";

/**
 * Tool input fields that carry a path or a path-like pattern, per tool. Text bodies (`content`, `old_string`,
 * `new_string`) are not scanned, so writing documentation that mentions a forbidden path is allowed.
 *
 * @type {Readonly<Record<string, readonly string[]>>}
 */
const PATH_FIELDS = {
  Read: ["file_path"],
  Edit: ["file_path"],
  Write: ["file_path"],
  NotebookEdit: ["notebook_path"],
  Glob: ["path", "pattern"],
  Grep: ["path", "glob"],
  Bash: ["command"],
};

/**
 * Escapes regex metacharacters so a literal filesystem path can be embedded safely inside a `RegExp`.
 *
 * @param {string} text Raw text to escape.
 * @returns {string} Escaped regex source fragment.
 */
function escapeRegExp(text) {
  return text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

/**
 * Removes surrounding matching quotes or an unquoted inline comment from a `.env` value.
 *
 * @param {string} raw Raw value substring after `=`.
 * @returns {string} Trimmed unquoted value.
 */
function parseEnvValue(raw) {
  const trimmed = raw.trim();
  if (trimmed.length === 0 || trimmed.startsWith("#")) {
    return "";
  }
  const doubleQuoted = trimmed.match(/^"([^"]*)"(?:\s*#.*)?$/);
  if (doubleQuoted !== null) {
    return doubleQuoted[1].trim();
  }
  const singleQuoted = trimmed.match(/^'([^']*)'(?:\s*#.*)?$/);
  if (singleQuoted !== null) {
    return singleQuoted[1].trim();
  }
  const commentMatch = trimmed.match(/^(.*?)\s+#/);
  const withoutComment = commentMatch === null ? trimmed : commentMatch[1];
  return withoutComment.trim();
}

/**
 * Resolves the configured WoW install root from `process.env.WOW_INSTALL`, else `<projectDir>/.env`, else
 * {@link DEFAULT_WOW_INSTALL}.
 *
 * @param {string} projectDir Repository root directory containing an optional `.env` file.
 * @returns {string} Resolved WoW install root path.
 */
function resolveWowInstall(projectDir) {
  const fromEnv = typeof process.env.WOW_INSTALL === "string" ? process.env.WOW_INSTALL.trim() : "";
  if (fromEnv.length > 0) {
    return fromEnv;
  }

  const envPath = resolve(projectDir, ".env");
  if (existsSync(envPath)) {
    try {
      const content = readFileSync(envPath, "utf8");
      const lines = content.split(/\r?\n/);
      for (const line of lines) {
        const trimmed = line.trim();
        if (trimmed.length === 0 || trimmed.startsWith("#")) {
          continue;
        }
        const match = trimmed.match(/^(?:export\s+)?WOW_INSTALL\s*=\s*(.*)$/);
        if (match !== null) {
          const parsed = parseEnvValue(match[1]);
          if (parsed.length > 0) {
            return parsed;
          }
        }
      }
    } catch (error) {
      log("warn", "guard.dotenv_read_failed", { message: error instanceof Error ? error.message : String(error) });
    }
  }

  return DEFAULT_WOW_INSTALL;
}

/**
 * Builds the forbidden path rules for the current project root, protecting `.me/sessions/` and `<WOW_INSTALL>/_forever_`
 * across Windows, Git Bash, and POSIX path notations.
 *
 * @param {string} projectDir Repository root directory.
 * @returns {ReadonlyArray<{ readonly name: string, readonly pattern: RegExp, readonly reason: string }>} Active rules.
 */
function buildForbiddenRules(projectDir) {
  /** @type {Array<{ readonly name: string, readonly pattern: RegExp, readonly reason: string }>} */
  const rules = [
    {
      name: "session-transcripts",
      pattern: /(?:^|[^a-z0-9_.-])\.me\/sessions(?:\/|$|[\s'"`])/,
      reason: ".me/sessions/ holds exported session transcripts. Agents never read, search or edit them (AGENTS.md).",
    },
  ];

  const rawRoot = resolveWowInstall(projectDir);
  const normalizedRoot = normalise(rawRoot).replace(/\/+$/, "");
  const baseRoot = normalizedRoot.endsWith("/_forever_")
    ? normalizedRoot.slice(0, -"/_forever_".length)
    : normalizedRoot;
  if (baseRoot.length === 0 || baseRoot === "/") {
    return rules;
  }

  const installLabel = "The WoW install (<WOW_INSTALL>/_forever_) is read-only and off limits to tools.";
  const windowsMatch = baseRoot.match(/^([a-z]):\/(.+)$/);
  if (windowsMatch !== null) {
    const drive = windowsMatch[1];
    const rest = windowsMatch[2];
    const winTarget = `${drive}:/${rest}/_forever_`;
    const bashTarget = `/${drive}/${rest}/_forever_`;
    rules.push({
      name: "wow-install-windows",
      pattern: new RegExp(`(?:^|[^a-z0-9])${escapeRegExp(winTarget)}(?:/|$|[\\s'"\`])`),
      reason: installLabel,
    });
    rules.push({
      name: "wow-install-git-bash",
      pattern: new RegExp(`(?:^|[^a-z0-9])${escapeRegExp(bashTarget)}(?:/|$|[\\s'"\`])`),
      reason: installLabel,
    });
    return rules;
  }

  const posixTarget = `${baseRoot}/_forever_`;
  rules.push({
    name: "wow-install-posix",
    pattern: new RegExp(`(?:^|[^a-z0-9])${escapeRegExp(posixTarget)}(?:/|$|[\\s'"\`])`),
    reason: installLabel,
  });
  return rules;
}

/**
 * Writes one structured log record as a JSON line on stderr.
 *
 * @param {"debug" | "info" | "warn" | "error"} level Severity of the record.
 * @param {string} event Stable English event name, for example `guard.blocked`.
 * @param {Record<string, unknown>} fields Extra fields. Never contains file contents or secrets.
 * @returns {void}
 */
function log(level, event, fields = {}) {
  process.stderr.write(`${JSON.stringify({ time: new Date().toISOString(), level, event, component: "guard-paths", ...fields })}\n`);
}

/**
 * Reads all of standard input as text.
 *
 * @returns {string} The raw hook input, or an empty string when stdin is empty.
 * @throws {Error} When stdin cannot be read.
 */
function readStdin() {
  return readFileSync(0, "utf8");
}

/**
 * Normalises a string for matching: lower case, forward slashes, no repeated slashes.
 *
 * @param {string} value The raw value taken from the tool input.
 * @returns {string} The normalised value.
 */
function normalise(value) {
  return value.toLowerCase().replace(/\\/g, "/").replace(/\/{2,}/g, "/");
}

/**
 * Collects the path-like string values of one tool call.
 *
 * @param {string} toolName Name of the tool, for example `Edit` or `Bash`.
 * @param {Record<string, unknown>} toolInput The `tool_input` object of the hook input.
 * @returns {string[]} The values to check. Empty when the tool has no path fields.
 */
function pathValues(toolName, toolInput) {
  const fields = PATH_FIELDS[toolName] ?? [];
  /** @type {string[]} */
  const values = [];
  for (const field of fields) {
    const value = toolInput[field];
    if (typeof value === "string" && value.length > 0) {
      values.push(value);
    }
  }
  return values;
}

/**
 * Finds the first forbidden rule that one of the values matches.
 *
 * @param {string[]} values Raw path-like values from the tool input.
 * @param {ReadonlyArray<{ readonly name: string, readonly pattern: RegExp, readonly reason: string }>} rules Active rules.
 * @returns {{ readonly name: string, readonly reason: string, readonly value: string } | undefined} The matching
 * rule and the value that matched, or undefined when every value is allowed.
 */
function findViolation(values, rules) {
  for (const value of values) {
    const normalised = normalise(value);
    for (const rule of rules) {
      if (rule.pattern.test(normalised)) {
        return { name: rule.name, reason: rule.reason, value };
      }
    }
  }
  return undefined;
}

/**
 * Runs the guard for one hook input and returns the process exit code.
 *
 * @param {string} rawInput The raw JSON of the hook input from stdin.
 * @returns {0 | 2} 2 when the tool call must be blocked, 0 otherwise.
 */
function guard(rawInput) {
  /** @type {{ tool_name?: unknown, tool_input?: unknown }} */
  let hookInput;
  try {
    hookInput = rawInput.trim() === "" ? {} : JSON.parse(rawInput);
  } catch (error) {
    log("error", "guard.invalid_input", { message: error instanceof Error ? error.message : String(error) });
    return 0;
  }

  const toolName = typeof hookInput.tool_name === "string" ? hookInput.tool_name : "unknown";
  const toolInput =
    typeof hookInput.tool_input === "object" && hookInput.tool_input !== null
      ? /** @type {Record<string, unknown>} */ (hookInput.tool_input)
      : {};

  const projectDir = resolve(process.env.CLAUDE_PROJECT_DIR ?? ".");
  const violation = findViolation(pathValues(toolName, toolInput), buildForbiddenRules(projectDir));
  if (violation === undefined) {
    log("debug", "guard.allowed", { tool: toolName });
    return 0;
  }

  log("warn", "guard.blocked", { tool: toolName, rule: violation.name });
  process.stderr.write(`Blocked ${toolName}: ${violation.reason} Use another path. Project root: ${projectDir}\n`);
  return 2;
}

/**
 * Hook entry point: reads stdin, runs the guard and sets the exit code.
 *
 * @returns {void}
 */
function main() {
  let rawInput = "";
  try {
    rawInput = readStdin();
  } catch (error) {
    log("error", "guard.stdin_failed", { message: error instanceof Error ? error.message : String(error) });
    process.exitCode = 0;
    return;
  }
  process.exitCode = guard(rawInput);
}

main();
