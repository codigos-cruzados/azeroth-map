/**
 * Unit tests for `scripts/check-orca-config.mjs`.
 *
 * Uses Node's built-in `node:test` runner with zero external dependencies and synthetic temp directories only.
 */
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

/** Repository root directory. */
const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");

/** Path to the checker script under test. */
const CHECK_SCRIPT = resolve(REPO_ROOT, "scripts", "check-orca-config.mjs");

/** Baseline valid `orca.yaml` fixture. */
const VALID_ORCA_YAML = [
  "scripts:",
  "  setup: |",
  "    mise trust",
  "    mise install",
  "    mise run setup",
  "",
  "setupAgentStartupPolicy: wait-for-setup",
  "",
  "defaultTabs:",
  "  - title: Agent",
  "  - title: Shell",
  "",
].join("\n");

/** Baseline valid `mise.toml` fixture. */
const VALID_MISE_TOML = [
  "[tasks.setup]",
  'description = "Bootstrap checkout"',
  "run = [",
  '  "pnpm install --frozen-lockfile",',
  "  \"node -e \\\"['.me/logs','.me/traces','data/routing'].forEach(d=>require('node:fs').mkdirSync(d,{recursive:true}))\\\"\",",
  "]",
  "",
].join("\n");

/**
 * Creates a fresh temporary directory, passes it to `fn`, and removes it afterward.
 *
 * @param {(dir: string) => void} fn Test callback receiving the temp directory path.
 */
function withTempDir(fn) {
  const dir = mkdtempSync(join(tmpdir(), "wowmap-orca-config-"));
  try {
    fn(dir);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

/**
 * Runs `scripts/check-orca-config.mjs` with optional CLI arguments.
 *
 * @param {readonly string[]} args CLI arguments passed to the script.
 * @returns {{ readonly status: number | null, readonly stderr: string }} Exit status and stderr output.
 */
function runCheck(args = []) {
  const result = spawnSync(process.execPath, [CHECK_SCRIPT, ...args], {
    cwd: REPO_ROOT,
    encoding: "utf8",
  });
  assert.ifError(result.error);
  return { status: result.status, stderr: result.stderr ?? "" };
}

/**
 * Parses the last JSON-line log record written to stderr.
 *
 * @param {string} stderr Raw stderr text.
 * @returns {Record<string, unknown>} Parsed log object.
 */
function parseLastJsonLine(stderr) {
  const lines = stderr
    .trim()
    .split(/\r?\n/)
    .filter((line) => line.startsWith("{"));
  assert.ok(lines.length > 0, `expected at least one JSON log line, got: ${stderr}`);
  return /** @type {Record<string, unknown>} */ (JSON.parse(lines[lines.length - 1]));
}

/**
 * Writes synthetic `orca.yaml` and `mise.toml` files into `dir` and runs the checker against it.
 *
 * @param {string} dir Target temp directory.
 * @param {string | null} orcaYaml Contents of `orca.yaml`, or `null` to omit.
 * @param {string | null} miseToml Contents of `mise.toml`, or `null` to omit.
 * @returns {{ readonly status: number | null, readonly record: Record<string, unknown> }} Exit status and parsed log record.
 */
function runWithFixtures(dir, orcaYaml, miseToml) {
  if (orcaYaml !== null) {
    writeFileSync(join(dir, "orca.yaml"), orcaYaml, "utf8");
  }
  if (miseToml !== null) {
    writeFileSync(join(dir, "mise.toml"), miseToml, "utf8");
  }
  const res = runCheck(["--root", dir]);
  return { status: res.status, record: parseLastJsonLine(res.stderr) };
}

test("check-orca-config passes on the repository root", () => {
  const res = runCheck();
  assert.equal(res.status, 0, res.stderr);
  const record = parseLastJsonLine(res.stderr);
  assert.equal(record.event, "orca_config.ok");
  assert.equal(record.startup_policy, "wait-for-setup");
  assert.equal(record.default_tabs, 2);
});

test("check-orca-config accepts CRLF fixtures with comments and quoted tasks", () => {
  withTempDir((dir) => {
    const orca = [
      "# Workspace config",
      "scripts:",
      "  setup: |",
      "    # Trust before install",
      "    mise trust",
      "    mise install",
      "    mise run setup",
      '    mise run "extra:prep"',
      "",
      'setupAgentStartupPolicy: "wait-for-setup" # policy note',
      "",
      "defaultTabs:",
      '  - title: "Agent"',
      "  - title: Shell",
      "",
    ].join("\r\n");
    const mise = `${VALID_MISE_TOML}\n[tasks."extra:prep"]\nrun = "echo ok"\n`.replace(/\n/g, "\r\n");

    const { status, record } = runWithFixtures(dir, orca, mise);
    assert.equal(status, 0, JSON.stringify(record));
    assert.equal(record.event, "orca_config.ok");
  });
});

test("check-orca-config fails cleanly when orca.yaml or mise.toml is missing", () => {
  withTempDir((dir) => {
    const { status, record } = runWithFixtures(dir, null, VALID_MISE_TOML);
    assert.equal(status, 1);
    assert.equal(record.event, "orca_config.read_failed");
  });

  withTempDir((dir) => {
    const { status, record } = runWithFixtures(dir, VALID_ORCA_YAML, null);
    assert.equal(status, 1);
    assert.equal(record.event, "orca_config.read_failed");
  });
});

test("check-orca-config rejects tab indentation and duplicate top-level keys", () => {
  withTempDir((dir) => {
    const tabbed = VALID_ORCA_YAML.replace("  setup:", "\tsetup:");
    const { status, record } = runWithFixtures(dir, tabbed, VALID_MISE_TOML);
    assert.equal(status, 1);
    assert.equal(record.event, "orca_config.invalid");
    assert.match(JSON.stringify(record.errors), /tab indentation/);
  });

  withTempDir((dir) => {
    const dup = `${VALID_ORCA_YAML}\nsetupAgentStartupPolicy: wait-for-setup\n`;
    const { status, record } = runWithFixtures(dir, dup, VALID_MISE_TOML);
    assert.equal(status, 1);
    assert.equal(record.event, "orca_config.invalid");
    assert.match(JSON.stringify(record.errors), /duplicate top-level key/);
  });
});

test("check-orca-config rejects out-of-order setup steps and direct pnpm install", () => {
  withTempDir((dir) => {
    const outOfOrder = VALID_ORCA_YAML.replace(
      "    mise trust\n    mise install\n    mise run setup",
      "    mise install\n    mise trust\n    mise run setup",
    );
    const { status, record } = runWithFixtures(dir, outOfOrder, VALID_MISE_TOML);
    assert.equal(status, 1);
    assert.match(JSON.stringify(record.errors), /mise trust.*before.*mise install/);
  });

  withTempDir((dir) => {
    const inlinePnpm = VALID_ORCA_YAML.replace("    mise run setup", "    mise exec -- pnpm install --frozen-lockfile");
    const { status, record } = runWithFixtures(dir, inlinePnpm, VALID_MISE_TOML);
    assert.equal(status, 1);
    const serialized = JSON.stringify(record.errors);
    assert.match(serialized, /delegate bootstrap to/);
    assert.match(serialized, /invoking pnpm install directly/);
  });
});

test("check-orca-config rejects references to missing mise.toml tasks", () => {
  withTempDir((dir) => {
    const missingTask = VALID_ORCA_YAML.replace("    mise run setup", "    mise run setup\n    mise run nonexistent");
    const { status, record } = runWithFixtures(dir, missingTask, VALID_MISE_TOML);
    assert.equal(status, 1);
    assert.match(JSON.stringify(record.errors), /missing mise\.toml task.*nonexistent/);
  });
});

test("check-orca-config handles brackets inside quoted TOML array commands", () => {
  withTempDir((dir) => {
    const reversedMise = [
      "[tasks.setup]",
      'description = "Bootstrap checkout"',
      "run = [",
      "  \"node -e \\\"['.me/logs','.me/traces','data/routing'].forEach(d=>require('node:fs').mkdirSync(d,{recursive:true}))\\\"\",",
      '  "pnpm install --frozen-lockfile",',
      "]",
      "",
    ].join("\n");
    const { status, record } = runWithFixtures(dir, VALID_ORCA_YAML, reversedMise);
    assert.equal(status, 0, JSON.stringify(record));
    assert.equal(record.event, "orca_config.ok");
  });
});

test("check-orca-config rejects drifted [tasks.setup] in mise.toml", () => {
  withTempDir((dir) => {
    const noSetup = '[tasks.install]\nrun = "pnpm install"\n';
    const { status, record } = runWithFixtures(dir, VALID_ORCA_YAML, noSetup);
    assert.equal(status, 1);
    assert.match(JSON.stringify(record.errors), /missing required \[tasks\.setup\]/);
  });

  withTempDir((dir) => {
    const unfrozen = VALID_MISE_TOML.replace("pnpm install --frozen-lockfile", "pnpm install");
    const { status, record } = runWithFixtures(dir, VALID_ORCA_YAML, unfrozen);
    assert.equal(status, 1);
    assert.match(JSON.stringify(record.errors), /--frozen-lockfile/);
  });

  withTempDir((dir) => {
    const missingDir = VALID_MISE_TOML.replace(",'data/routing'", "");
    const { status, record } = runWithFixtures(dir, VALID_ORCA_YAML, missingDir);
    assert.equal(status, 1);
    assert.match(JSON.stringify(record.errors), /data\/routing/);
  });

  withTempDir((dir) => {
    const commentedOut = VALID_MISE_TOML.replace(
      '  "pnpm install --frozen-lockfile",',
      '  # "pnpm install --frozen-lockfile",',
    );
    const { status, record } = runWithFixtures(dir, VALID_ORCA_YAML, commentedOut);
    assert.equal(status, 1);
    assert.match(JSON.stringify(record.errors), /--frozen-lockfile/);
  });
});

test("check-orca-config rejects invalid startup policy and empty tab entries", () => {
  withTempDir((dir) => {
    const badPolicy = VALID_ORCA_YAML.replace("wait-for-setup", "Bad_Policy");
    const { status, record } = runWithFixtures(dir, badPolicy, VALID_MISE_TOML);
    assert.equal(status, 1);
    assert.match(JSON.stringify(record.errors), /setupAgentStartupPolicy/);
  });

  withTempDir((dir) => {
    const emptyTitle = VALID_ORCA_YAML.replace("  - title: Shell", "  - title: ");
    const { status, record } = runWithFixtures(dir, emptyTitle, VALID_MISE_TOML);
    assert.equal(status, 1);
    assert.match(JSON.stringify(record.errors), /defaultTabs\[1\]/);
  });
});

test("check-orca-config fails cleanly when --root has no directory value", () => {
  const res = runCheck(["--root"]);
  assert.equal(res.status, 1);
  assert.equal(parseLastJsonLine(res.stderr).event, "orca_config.invalid_args");
});
