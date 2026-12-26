#!/usr/bin/env node
/**
 * Validates `orca.yaml` and its shared bootstrap task in `mise.toml` for `mise run check`:
 *
 * 1. Parses `orca.yaml` strictly (rejects tab indentation, malformed lines, duplicate keys, and missing sections).
 * 2. Verifies `scripts.setup` runs `mise trust`, `mise install`, and `mise run setup` in order, does not duplicate
 *    `pnpm install` inline, and references only tasks declared in `mise.toml`.
 * 3. Verifies `setupAgentStartupPolicy` is a non-empty kebab-case value and `defaultTabs` is a non-empty list of titled tabs.
 * 4. Verifies `mise.toml` defines `[tasks.setup]` with `pnpm install --frozen-lockfile` and creates the expected
 *    local runtime directories (`.me/logs`, `.me/traces`, `data/routing`).
 *
 * Exit code is 0 when all checks pass and 1 otherwise. Logs are JSON lines on stderr.
 */
import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

/** Repository root directory. */
const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");

/** Local runtime directories that `[tasks.setup]` must create. */
const REQUIRED_RUNTIME_DIRS = [".me/logs", ".me/traces", "data/routing"];

/** Allowed kebab-case format for `setupAgentStartupPolicy`. */
const STARTUP_POLICY_PATTERN = /^[a-z][a-z0-9-]*$/;

/** Pattern matching a TOML table header line. */
const TOML_SECTION_PATTERN = /^\[([^\]]+)\]\s*(?:#.*)?$/;

/** Pattern matching a `[tasks.<name>]` table name. */
const TOML_TASK_NAME_PATTERN = /^tasks\.(?:"([^"]+)"|'([^']+)'|([A-Za-z0-9_:-]+))$/;

/** Pattern matching a `mise run <task>` command line in `scripts.setup`. */
const MISE_RUN_PATTERN = /^mise\s+run\s+(?:"([^"]+)"|'([^']+)'|([^\s]+))/;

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
 * Parses an optional `--root <dir>` argument from `process.argv`.
 *
 * @returns {string | null} Resolved target root path, or `null` when arguments are invalid.
 */
function parseTargetRoot() {
  const index = process.argv.indexOf("--root");
  if (index === -1) {
    return REPO_ROOT;
  }
  const value = process.argv[index + 1];
  if (value === undefined || value.length === 0 || value.startsWith("--")) {
    log("error", "orca_config.invalid_args", { message: "--root requires a directory path" });
    return null;
  }
  return resolve(value);
}

/**
 * Reads a UTF-8 file and returns its LF-normalized text or an error message.
 *
 * @param {string} filePath Absolute file path to read.
 * @returns {{ readonly text: string | null, readonly error: string | null }} File content or read error.
 */
function readNormalizedFile(filePath) {
  try {
    const raw = readFileSync(filePath, "utf8");
    return { text: raw.replace(/\r\n/g, "\n"), error: null };
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    return { text: null, error: message };
  }
}

/**
 * Counts leading ASCII spaces on a line, rejecting leading tab indentation.
 *
 * @param {string} line Raw line text without trailing newline.
 * @returns {number | null} Number of leading spaces, or `null` if a tab precedes content.
 */
function measureIndent(line) {
  let count = 0;
  while (count < line.length) {
    const ch = line[count];
    if (ch === " ") {
      count += 1;
      continue;
    }
    if (ch === "\t") {
      return null;
    }
    break;
  }
  return count;
}

/**
 * Removes matching surrounding single or double quotes from a YAML scalar string.
 *
 * @param {string} value Trimmed scalar text.
 * @returns {string} Unquoted scalar value.
 */
function unquoteScalar(value) {
  if (value.length >= 2) {
    const first = value[0];
    const last = value[value.length - 1];
    const hasMatchingQuotes = (first === '"' && last === '"') || (first === "'" && last === "'");
    if (hasMatchingQuotes) {
      return value.slice(1, -1);
    }
  }
  return value;
}

/**
 * Strips an unquoted trailing `# comment` from a YAML scalar line.
 *
 * @param {string} raw Scalar text after a mapping colon.
 * @returns {string} Trimmed scalar value with any trailing comment removed.
 */
function stripYamlInlineComment(raw) {
  let inSingle = false;
  let inDouble = false;
  for (let i = 0; i < raw.length; i += 1) {
    const ch = raw[i];
    if (ch === "'" && !inDouble) {
      inSingle = !inSingle;
      continue;
    }
    if (ch === '"' && !inSingle) {
      inDouble = !inDouble;
      continue;
    }
    const isCommentStart = ch === "#" && !inSingle && !inDouble && (i === 0 || raw[i - 1] === " ");
    if (isCommentStart) {
      return raw.slice(0, i).trim();
    }
  }
  return raw.trim();
}

/**
 * Parses a YAML mapping key and raw value from a trimmed line.
 *
 * @param {string} trimmed Line text without leading whitespace.
 * @returns {{ readonly key: string, readonly value: string } | null} Parsed pair, or `null` when malformed.
 */
function parseKeyValue(trimmed) {
  const colonIndex = trimmed.indexOf(":");
  if (colonIndex <= 0) {
    return null;
  }
  const key = trimmed.slice(0, colonIndex).trim();
  const rest = trimmed.slice(colonIndex + 1);
  const hasValidSeparator = rest.length === 0 || rest[0] === " ";
  if (key.length === 0 || !hasValidSeparator) {
    return null;
  }
  return { key, value: stripYamlInlineComment(rest) };
}

/**
 * Consumes a YAML block scalar body starting after a `|` indicator line.
 *
 * @param {readonly string[]} lines All LF-normalized YAML lines.
 * @param {number} startIndex Index of the first line after the indicator.
 * @param {number} keyIndent Indentation level of the key owning the block scalar.
 * @param {string[]} errors Collector for parse errors.
 * @returns {{ readonly value: string, readonly nextIndex: number }} Block text and next unconsumed line index.
 */
function readBlockScalar(lines, startIndex, keyIndent, errors) {
  let blockIndent = -1;
  const collected = [];
  let index = startIndex;

  while (index < lines.length) {
    const line = lines[index];
    if (line.trim().length === 0) {
      collected.push("");
      index += 1;
      continue;
    }
    const indent = measureIndent(line);
    if (indent === null) {
      errors.push(`orca.yaml:${index + 1}: tab indentation is not allowed`);
      index += 1;
      continue;
    }
    if (indent <= keyIndent) {
      break;
    }
    if (blockIndent === -1) {
      blockIndent = indent;
    }
    collected.push(line.slice(Math.min(blockIndent, indent)));
    index += 1;
  }

  while (collected.length > 0 && collected[collected.length - 1] === "") {
    collected.pop();
  }
  return { value: collected.join("\n"), nextIndex: index };
}

/**
 * Parses the nested `scripts:` mapping of `orca.yaml`.
 *
 * @param {readonly string[]} lines All LF-normalized YAML lines.
 * @param {number} startIndex First line after `scripts:`.
 * @param {string[]} errors Collector for parse errors.
 * @returns {{ readonly scripts: Map<string, string>, readonly nextIndex: number }} Parsed scripts map and next line index.
 */
function readScriptsSection(lines, startIndex, errors) {
  /** @type {Map<string, string>} */
  const scripts = new Map();
  let childIndent = -1;
  let index = startIndex;

  while (index < lines.length) {
    const line = lines[index];
    const trimmed = line.trim();
    if (trimmed.length === 0 || trimmed.startsWith("#")) {
      index += 1;
      continue;
    }
    const indent = measureIndent(line);
    if (indent === null) {
      errors.push(`orca.yaml:${index + 1}: tab indentation is not allowed`);
      index += 1;
      continue;
    }
    if (indent === 0) {
      break;
    }
    if (childIndent === -1) {
      childIndent = indent;
    }
    if (indent !== childIndent) {
      errors.push(`orca.yaml:${index + 1}: unexpected indentation inside scripts`);
      index += 1;
      continue;
    }
    const entry = parseKeyValue(trimmed);
    if (entry === null) {
      errors.push(`orca.yaml:${index + 1}: expected "key: value" inside scripts`);
      index += 1;
      continue;
    }
    if (scripts.has(entry.key)) {
      errors.push(`orca.yaml:${index + 1}: duplicate script key "${entry.key}"`);
    }
    const isBlockIndicator = /^\|[-+]?$/.test(entry.value);
    if (isBlockIndicator) {
      const block = readBlockScalar(lines, index + 1, childIndent, errors);
      scripts.set(entry.key, block.value);
      index = block.nextIndex;
      continue;
    }
    if (entry.value.length === 0) {
      errors.push(`orca.yaml:${index + 1}: script "${entry.key}" must have a value or block scalar`);
      index += 1;
      continue;
    }
    scripts.set(entry.key, unquoteScalar(entry.value));
    index += 1;
  }

  return { scripts, nextIndex: index };
}

/**
 * Parses the `defaultTabs:` sequence of `orca.yaml`.
 *
 * @param {readonly string[]} lines All LF-normalized YAML lines.
 * @param {number} startIndex First line after `defaultTabs:`.
 * @param {string[]} errors Collector for parse errors.
 * @returns {{ readonly tabs: Array<Map<string, string>>, readonly nextIndex: number }} Parsed tab entries and next line index.
 */
function readDefaultTabsSection(lines, startIndex, errors) {
  /** @type {Array<Map<string, string>>} */
  const tabs = [];
  let itemIndent = -1;
  let index = startIndex;

  while (index < lines.length) {
    const line = lines[index];
    const trimmed = line.trim();
    if (trimmed.length === 0 || trimmed.startsWith("#")) {
      index += 1;
      continue;
    }
    const indent = measureIndent(line);
    if (indent === null) {
      errors.push(`orca.yaml:${index + 1}: tab indentation is not allowed`);
      index += 1;
      continue;
    }
    if (indent === 0 && !trimmed.startsWith("- ")) {
      break;
    }
    if (trimmed.startsWith("- ")) {
      if (itemIndent === -1) {
        itemIndent = indent;
      }
      if (indent !== itemIndent) {
        errors.push(`orca.yaml:${index + 1}: inconsistent list indentation inside defaultTabs`);
        index += 1;
        continue;
      }
      /** @type {Map<string, string>} */
      const tab = new Map();
      const entry = parseKeyValue(trimmed.slice(2).trim());
      if (entry === null) {
        errors.push(`orca.yaml:${index + 1}: expected "- key: value" inside defaultTabs`);
        index += 1;
        continue;
      }
      tab.set(entry.key, unquoteScalar(entry.value));
      tabs.push(tab);
      index += 1;
      continue;
    }
    if (tabs.length === 0 || indent <= itemIndent) {
      errors.push(`orca.yaml:${index + 1}: unexpected line inside defaultTabs`);
      index += 1;
      continue;
    }
    const entry = parseKeyValue(trimmed);
    if (entry === null) {
      errors.push(`orca.yaml:${index + 1}: expected "key: value" inside defaultTabs item`);
      index += 1;
      continue;
    }
    const currentTab = tabs[tabs.length - 1];
    if (currentTab.has(entry.key)) {
      errors.push(`orca.yaml:${index + 1}: duplicate key "${entry.key}" inside defaultTabs item`);
    }
    currentTab.set(entry.key, unquoteScalar(entry.value));
    index += 1;
  }

  return { tabs, nextIndex: index };
}

/**
 * Parses `orca.yaml` into the structured fields enforced by this checker.
 *
 * @param {string} text LF-normalized contents of `orca.yaml`.
 * @returns {{ readonly config: ParsedOrcaConfig, readonly errors: string[] }} Parsed config and syntax errors.
 */
function parseOrcaYaml(text) {
  const lines = text.split("\n");
  /** @type {string[]} */
  const errors = [];
  /** @type {Set<string>} */
  const seenKeys = new Set();
  /** @type {Map<string, string>} */
  let scripts = new Map();
  let hasScripts = false;
  /** @type {string | null} */
  let startupPolicy = null;
  /** @type {Array<Map<string, string>>} */
  let defaultTabs = [];
  let hasDefaultTabs = false;

  let index = 0;
  while (index < lines.length) {
    const line = lines[index];
    const trimmed = line.trim();
    if (trimmed.length === 0 || trimmed.startsWith("#")) {
      index += 1;
      continue;
    }
    const indent = measureIndent(line);
    if (indent === null) {
      errors.push(`orca.yaml:${index + 1}: tab indentation is not allowed`);
      index += 1;
      continue;
    }
    if (indent !== 0) {
      errors.push(`orca.yaml:${index + 1}: unexpected top-level indentation`);
      index += 1;
      continue;
    }
    const entry = parseKeyValue(trimmed);
    if (entry === null) {
      errors.push(`orca.yaml:${index + 1}: expected top-level "key: value"`);
      index += 1;
      continue;
    }
    if (seenKeys.has(entry.key)) {
      errors.push(`orca.yaml:${index + 1}: duplicate top-level key "${entry.key}"`);
    }
    seenKeys.add(entry.key);

    if (entry.key === "scripts") {
      hasScripts = true;
      if (entry.value.length !== 0) {
        errors.push(`orca.yaml:${index + 1}: scripts must be a nested mapping`);
        index += 1;
        continue;
      }
      const section = readScriptsSection(lines, index + 1, errors);
      scripts = section.scripts;
      index = section.nextIndex;
      continue;
    }

    if (entry.key === "defaultTabs") {
      hasDefaultTabs = true;
      if (entry.value.length !== 0) {
        errors.push(`orca.yaml:${index + 1}: defaultTabs must be a YAML list`);
        index += 1;
        continue;
      }
      const section = readDefaultTabsSection(lines, index + 1, errors);
      defaultTabs = section.tabs;
      index = section.nextIndex;
      continue;
    }

    if (entry.key === "setupAgentStartupPolicy") {
      startupPolicy = unquoteScalar(entry.value);
      index += 1;
      continue;
    }

    index += 1;
  }

  const config = { hasScripts, scripts, startupPolicy, hasDefaultTabs, defaultTabs };
  return { config, errors };
}

/**
 * Extracts all `[tasks.<name>]` sections and their uncommented bodies from `mise.toml`.
 *
 * @param {string} text LF-normalized contents of `mise.toml`.
 * @returns {Map<string, string[]>} Map of task name to section body lines.
 */
function parseMiseTasks(text) {
  /** @type {Map<string, string[]>} */
  const tasks = new Map();
  let currentTask = null;

  for (const line of text.split("\n")) {
    const trimmed = line.trim();
    const sectionMatch = TOML_SECTION_PATTERN.exec(trimmed);
    if (sectionMatch !== null) {
      const taskMatch = TOML_TASK_NAME_PATTERN.exec(sectionMatch[1].trim());
      if (taskMatch !== null) {
        const name = taskMatch[1] ?? taskMatch[2] ?? taskMatch[3];
        currentTask = name;
        if (!tasks.has(name)) {
          tasks.set(name, []);
        }
      } else {
        currentTask = null;
      }
      continue;
    }
    if (currentTask !== null && !trimmed.startsWith("#")) {
      tasks.get(currentTask).push(trimmed);
    }
  }

  return tasks;
}

/**
 * Removes inline TOML `# comments` outside single or double quotes.
 *
 * @param {string} line Single TOML line.
 * @returns {string} Line text with any trailing comment stripped.
 */
function stripTomlInlineComment(line) {
  let inSingle = false;
  let inDouble = false;
  let escaped = false;

  for (let i = 0; i < line.length; i += 1) {
    const ch = line[i];
    if (escaped) {
      escaped = false;
      continue;
    }
    if (ch === "\\" && inDouble) {
      escaped = true;
      continue;
    }
    if (ch === "'" && !inDouble) {
      inSingle = !inSingle;
      continue;
    }
    if (ch === '"' && !inSingle) {
      inDouble = !inDouble;
      continue;
    }
    if (ch === "#" && !inSingle && !inDouble) {
      return line.slice(0, i);
    }
  }

  return line;
}

/**
 * Counts net `[` minus `]` brackets outside single and double quoted TOML strings.
 *
 * @param {string} line Single comment-stripped TOML fragment.
 * @returns {number} Net bracket depth delta for this fragment.
 */
function countBracketDelta(line) {
  let delta = 0;
  let inSingle = false;
  let inDouble = false;
  let escaped = false;

  for (let i = 0; i < line.length; i += 1) {
    const ch = line[i];
    if (escaped) {
      escaped = false;
      continue;
    }
    if (ch === "\\" && inDouble) {
      escaped = true;
      continue;
    }
    if (ch === "'" && !inDouble) {
      inSingle = !inSingle;
      continue;
    }
    if (ch === '"' && !inSingle) {
      inDouble = !inDouble;
      continue;
    }
    if (!inSingle && !inDouble) {
      if (ch === "[") {
        delta += 1;
      } else if (ch === "]") {
        delta -= 1;
      }
    }
  }

  return delta;
}

/**
 * Extracts the raw `run = ...` expression text from a parsed TOML task body.
 *
 * @param {readonly string[]} bodyLines Uncommented lines inside a `[tasks.<name>]` section.
 * @returns {string} Concatenated `run` assignment text, or empty string when absent.
 */
function extractTaskRunText(bodyLines) {
  const startIndex = bodyLines.findIndex((line) => /^run\s*=/.test(line));
  if (startIndex === -1) {
    return "";
  }
  const firstValue = stripTomlInlineComment(bodyLines[startIndex])
    .replace(/^run\s*=\s*/, "")
    .trim();
  if (!firstValue.startsWith("[")) {
    return firstValue;
  }
  const parts = [firstValue];
  let depth = countBracketDelta(firstValue);
  let index = startIndex + 1;
  while (index < bodyLines.length && depth > 0) {
    const cleaned = stripTomlInlineComment(bodyLines[index]).trim();
    parts.push(cleaned);
    depth += countBracketDelta(cleaned);
    index += 1;
  }
  return parts.join(" ");
}

/**
 * Validates `orca.yaml` contents against `mise.toml` task definitions and drift invariants.
 *
 * @param {ParsedOrcaConfig} config Parsed `orca.yaml` structure.
 * @param {ReadonlyMap<string, readonly string[]>} tasks Tasks declared in `mise.toml`.
 * @returns {string[]} Validation errors; empty when valid.
 */
function validateConfig(config, tasks) {
  /** @type {string[]} */
  const errors = [];

  if (!config.hasScripts) {
    errors.push('orca.yaml: missing required top-level key "scripts"');
  }
  const setupScript = config.scripts.get("setup");
  if (setupScript === undefined || setupScript.trim().length === 0) {
    errors.push("orca.yaml: scripts.setup is missing or empty");
  } else {
    const commands = setupScript
      .split("\n")
      .map((line) => line.trim())
      .filter((line) => line.length > 0 && !line.startsWith("#"));

    const trustIndex = commands.findIndex((cmd) => /^mise\s+trust(?:\s|$)/.test(cmd));
    const installIndex = commands.findIndex((cmd) => /^mise\s+install(?:\s|$)/.test(cmd));
    const setupTaskIndex = commands.findIndex((cmd) => /^mise\s+run\s+setup(?:\s|$)/.test(cmd));

    if (trustIndex === -1) {
      errors.push('orca.yaml: scripts.setup must run "mise trust"');
    }
    if (installIndex === -1) {
      errors.push('orca.yaml: scripts.setup must run "mise install"');
    }
    if (trustIndex !== -1 && installIndex !== -1 && trustIndex >= installIndex) {
      errors.push('orca.yaml: scripts.setup must run "mise trust" before "mise install"');
    }
    if (setupTaskIndex === -1) {
      errors.push('orca.yaml: scripts.setup must delegate bootstrap to "mise run setup"');
    }
    if (installIndex !== -1 && setupTaskIndex !== -1 && installIndex >= setupTaskIndex) {
      errors.push('orca.yaml: scripts.setup must run "mise install" before "mise run setup"');
    }

    for (const cmd of commands) {
      if (/\bpnpm\s+install\b/.test(cmd)) {
        errors.push(
          'orca.yaml: scripts.setup must delegate to "mise run setup" instead of invoking pnpm install directly',
        );
      }
      const runMatch = MISE_RUN_PATTERN.exec(cmd);
      if (runMatch !== null) {
        const taskName = runMatch[1] ?? runMatch[2] ?? runMatch[3];
        if (!tasks.has(taskName)) {
          errors.push(`orca.yaml: scripts.setup references missing mise.toml task "${taskName}"`);
        }
      }
    }
  }

  if (config.startupPolicy === null || !STARTUP_POLICY_PATTERN.test(config.startupPolicy)) {
    errors.push("orca.yaml: setupAgentStartupPolicy must be a non-empty kebab-case value");
  }

  if (!config.hasDefaultTabs || config.defaultTabs.length === 0) {
    errors.push("orca.yaml: defaultTabs must contain at least one tab entry");
  } else {
    for (let i = 0; i < config.defaultTabs.length; i += 1) {
      const title = config.defaultTabs[i].get("title");
      if (title === undefined || title.trim().length === 0) {
        errors.push(`orca.yaml: defaultTabs[${i}] must define a non-empty title`);
      }
    }
  }

  const setupTaskBody = tasks.get("setup");
  if (setupTaskBody === undefined) {
    errors.push("mise.toml: missing required [tasks.setup] section");
  } else {
    const runText = extractTaskRunText(setupTaskBody);
    if (!runText.includes("pnpm install --frozen-lockfile")) {
      errors.push('mise.toml: [tasks.setup] must run "pnpm install --frozen-lockfile"');
    }
    for (const dir of REQUIRED_RUNTIME_DIRS) {
      if (!runText.includes(dir)) {
        errors.push(`mise.toml: [tasks.setup] must create runtime directory "${dir}"`);
      }
    }
  }

  return errors;
}

/**
 * Entry point validating `orca.yaml` and `mise.toml` in `--root` (or the repository root).
 */
function main() {
  const targetRoot = parseTargetRoot();
  if (targetRoot === null) {
    process.exitCode = 1;
    return;
  }

  const orcaFile = readNormalizedFile(resolve(targetRoot, "orca.yaml"));
  const miseFile = readNormalizedFile(resolve(targetRoot, "mise.toml"));
  const readErrors = [];
  if (orcaFile.error !== null) {
    readErrors.push(`orca.yaml: ${orcaFile.error}`);
  }
  if (miseFile.error !== null) {
    readErrors.push(`mise.toml: ${miseFile.error}`);
  }
  if (readErrors.length > 0) {
    log("error", "orca_config.read_failed", { errors: readErrors });
    process.exitCode = 1;
    return;
  }

  const parsed = parseOrcaYaml(orcaFile.text);
  const tasks = parseMiseTasks(miseFile.text);
  const validationErrors = [...parsed.errors, ...validateConfig(parsed.config, tasks)];

  if (validationErrors.length > 0) {
    log("error", "orca_config.invalid", { errors: validationErrors });
    process.exitCode = 1;
    return;
  }

  log("info", "orca_config.ok", {
    startup_policy: parsed.config.startupPolicy,
    default_tabs: parsed.config.defaultTabs.length,
    runtime_dirs: REQUIRED_RUNTIME_DIRS,
  });
}

main();

/**
 * Parsed subset of `orca.yaml`.
 *
 * @typedef {object} ParsedOrcaConfig
 * @property {boolean} hasScripts Whether the top-level `scripts` key was present.
 * @property {Map<string, string>} scripts Script name to command text mapping.
 * @property {string | null} startupPolicy Value of `setupAgentStartupPolicy`, if present.
 * @property {boolean} hasDefaultTabs Whether the top-level `defaultTabs` key was present.
 * @property {Array<Map<string, string>>} defaultTabs Tab entries in `defaultTabs`.
 */
