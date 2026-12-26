/**
 * Unit tests for `.claude/hooks/guard-paths.mjs` and `scripts/check-agent-docs.mjs`.
 *
 * Uses Node's built-in `node:test` runner with zero external dependencies and synthetic temp paths only.
 */
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

/** Repository root directory. */
const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");

/** Path to the `guard-paths.mjs` hook script under test. */
const GUARD_HOOK = resolve(REPO_ROOT, ".claude", "hooks", "guard-paths.mjs");

/** Path to the `check-agent-docs.mjs` validation script under test. */
const CHECK_SCRIPT = resolve(REPO_ROOT, "scripts", "check-agent-docs.mjs");

/** Byte cap enforced by `scripts/check-agent-docs.mjs`. */
const MAX_ROOT_AGENTS_BYTES = 22_000;

/**
 * Creates a fresh temporary directory, passes it to `fn`, and always removes it afterward.
 *
 * @param {(dir: string) => void} fn Test callback receiving the temp directory path.
 */
function withTempDir(fn) {
  const dir = mkdtempSync(join(tmpdir(), "wowmap-agent-docs-"));
  try {
    fn(dir);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

/**
 * Builds a copy of `process.env` with explicit additions and deletions (`undefined` removes a key).
 *
 * @param {Record<string, string | undefined>} overrides Environment variable overrides.
 * @returns {NodeJS.ProcessEnv} Isolated environment map for child process spawning.
 */
function makeEnv(overrides) {
  const env = { ...process.env };
  for (const [key, value] of Object.entries(overrides)) {
    if (value === undefined) {
      delete env[key];
    } else {
      env[key] = value;
    }
  }
  return env;
}

/**
 * Invokes `.claude/hooks/guard-paths.mjs` with the given stdin payload and environment overrides.
 *
 * @param {string} stdin Raw stdin text passed to the hook.
 * @param {Record<string, string | undefined>} envOverrides Environment overrides (e.g. `CLAUDE_PROJECT_DIR`, `WOW_INSTALL`).
 * @returns {{ readonly status: number | null, readonly stderr: string }} Exit status and stderr output.
 */
function runGuardHook(stdin, envOverrides) {
  const result = spawnSync(process.execPath, [GUARD_HOOK], {
    input: stdin,
    encoding: "utf8",
    env: makeEnv(envOverrides),
  });
  assert.ifError(result.error);
  return { status: result.status, stderr: result.stderr ?? "" };
}

/**
 * Invokes `scripts/check-agent-docs.mjs` with optional CLI arguments.
 *
 * @param {readonly string[]} args CLI arguments forwarded to `check-agent-docs.mjs`.
 * @returns {{ readonly status: number | null, readonly stderr: string }} Exit status and stderr output.
 */
function runCheckScript(args = []) {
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
 * @param {string} stderr Raw stderr text containing JSON lines.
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
 * Builds `AGENTS.md` content with an exact LF-normalized UTF-8 byte length.
 *
 * @param {number} totalBytes Desired LF byte length.
 * @returns {string} Synthetic `AGENTS.md` text with trailing newline.
 */
function makeAgentsContent(totalBytes) {
  const header = "# AGENTS.md\n\n";
  const bodyLength = totalBytes - Buffer.byteLength(header, "utf8") - 1;
  assert.ok(bodyLength >= 0, "totalBytes must accommodate header and newline");
  return `${header}${"a".repeat(bodyLength)}\n`;
}

test("guard-paths blocks .me/sessions/ across Read and Bash tools", () => {
  withTempDir((dir) => {
    const readRes = runGuardHook(
      JSON.stringify({ tool_name: "Read", tool_input: { file_path: ".me/sessions/a.jsonl" } }),
      {
        CLAUDE_PROJECT_DIR: dir,
        WOW_INSTALL: undefined,
      },
    );
    assert.equal(readRes.status, 2);
    assert.equal(parseLastJsonLine(readRes.stderr).rule, "session-transcripts");

    const bashRes = runGuardHook(
      JSON.stringify({ tool_name: "Bash", tool_input: { command: "cat .me/sessions/b.jsonl" } }),
      {
        CLAUDE_PROJECT_DIR: dir,
        WOW_INSTALL: undefined,
      },
    );
    assert.equal(bashRes.status, 2);
    assert.equal(parseLastJsonLine(bashRes.stderr).rule, "session-transcripts");
  });
});

test("guard-paths falls back to the owner default WOW_INSTALL when unset", () => {
  withTempDir((dir) => {
    const res = runGuardHook(
      JSON.stringify({
        tool_name: "Read",
        tool_input: { file_path: "G:\\BattleNet\\World of Warcraft\\_forever_\\Data\\x" },
      }),
      { CLAUDE_PROJECT_DIR: dir, WOW_INSTALL: undefined },
    );
    assert.equal(res.status, 2);
    assert.equal(parseLastJsonLine(res.stderr).rule, "wow-install-windows");
  });
});

test("guard-paths escapes regex metacharacters and blocks Windows and Git Bash WOW_INSTALL paths", () => {
  withTempDir((dir) => {
    const wowInstall = "D:/Custom (WoW)+/Client";
    const winRes = runGuardHook(
      JSON.stringify({ tool_name: "Read", tool_input: { file_path: "D:\\Custom (WoW)+\\Client\\_forever_\\Data\\a" } }),
      { CLAUDE_PROJECT_DIR: dir, WOW_INSTALL: wowInstall },
    );
    assert.equal(winRes.status, 2);
    assert.equal(parseLastJsonLine(winRes.stderr).rule, "wow-install-windows");

    const bashRes = runGuardHook(
      JSON.stringify({ tool_name: "Bash", tool_input: { command: 'ls "/d/Custom (WoW)+/Client/_forever_/"' } }),
      { CLAUDE_PROJECT_DIR: dir, WOW_INSTALL: wowInstall },
    );
    assert.equal(bashRes.status, 2);
    assert.equal(parseLastJsonLine(bashRes.stderr).rule, "wow-install-git-bash");

    const nonMatchRes = runGuardHook(
      JSON.stringify({ tool_name: "Read", tool_input: { file_path: "D:\\Custom XWoWY\\Client\\_forever_\\Data\\a" } }),
      { CLAUDE_PROJECT_DIR: dir, WOW_INSTALL: wowInstall },
    );
    assert.equal(nonMatchRes.status, 0);
  });
});

test("guard-paths avoids doubling trailing /_forever_ in WOW_INSTALL", () => {
  withTempDir((dir) => {
    const res = runGuardHook(
      JSON.stringify({ tool_name: "Read", tool_input: { file_path: "D:\\WowClient\\_forever_\\Data\\a" } }),
      { CLAUDE_PROJECT_DIR: dir, WOW_INSTALL: "D:/WowClient/_forever_" },
    );
    assert.equal(res.status, 2);
    assert.equal(parseLastJsonLine(res.stderr).rule, "wow-install-windows");
  });
});

test("guard-paths parses double-quoted, single-quoted, unquoted, export, and comment-only .env entries", () => {
  const cases = [
    {
      name: "double-quoted with comment",
      envText: 'WOW_INSTALL="D:/Double Quoted/WoW" # inline note\n',
      target: "D:\\Double Quoted\\WoW\\_forever_\\Data\\a",
      expectedRule: "wow-install-windows",
    },
    {
      name: "single-quoted with comment",
      envText: "WOW_INSTALL='D:/Single Quoted/WoW' # inline note\n",
      target: "D:\\Single Quoted\\WoW\\_forever_\\Data\\a",
      expectedRule: "wow-install-windows",
    },
    {
      name: "unquoted with comment",
      envText: "WOW_INSTALL=D:/Plain Path/WoW # trailing note\n",
      target: "D:\\Plain Path\\WoW\\_forever_\\Data\\a",
      expectedRule: "wow-install-windows",
    },
    {
      name: "export prefix",
      envText: "export WOW_INSTALL=D:/Exported/WoW\n",
      target: "D:\\Exported\\WoW\\_forever_\\Data\\a",
      expectedRule: "wow-install-windows",
    },
    {
      name: "comment-only falls back to default",
      envText: "WOW_INSTALL= # intentionally blank\n",
      target: "G:\\BattleNet\\World of Warcraft\\_forever_\\Data\\a",
      expectedRule: "wow-install-windows",
    },
  ];

  for (const entry of cases) {
    withTempDir((dir) => {
      writeFileSync(join(dir, ".env"), entry.envText, "utf8");
      const res = runGuardHook(JSON.stringify({ tool_name: "Write", tool_input: { file_path: entry.target } }), {
        CLAUDE_PROJECT_DIR: dir,
        WOW_INSTALL: undefined,
      });
      assert.equal(res.status, 2, entry.name);
      assert.equal(parseLastJsonLine(res.stderr).rule, entry.expectedRule, entry.name);
    });
  }
});

test("guard-paths blocks POSIX WOW_INSTALL paths", () => {
  withTempDir((dir) => {
    const res = runGuardHook(
      JSON.stringify({ tool_name: "Read", tool_input: { file_path: "/opt/games/wow/_forever_/Data/a" } }),
      {
        CLAUDE_PROJECT_DIR: dir,
        WOW_INSTALL: "/opt/games/wow",
      },
    );
    assert.equal(res.status, 2);
    assert.equal(parseLastJsonLine(res.stderr).rule, "wow-install-posix");
  });
});

test("guard-paths allows normal repository files", () => {
  withTempDir((dir) => {
    const normalRes = runGuardHook(
      JSON.stringify({ tool_name: "Read", tool_input: { file_path: "packages/engine/src/index.ts" } }),
      { CLAUDE_PROJECT_DIR: dir, WOW_INSTALL: "D:/Games/WoW" },
    );
    assert.equal(normalRes.status, 0);
  });
});

test("guard-paths ignores forbidden paths inside Write.content bodies", () => {
  withTempDir((dir) => {
    const bodyRes = runGuardHook(
      JSON.stringify({
        tool_name: "Write",
        tool_input: {
          file_path: "docs/example.md",
          content: "Do not touch .me/sessions/foo or D:/Games/WoW/_forever_/Data.",
        },
      }),
      { CLAUDE_PROJECT_DIR: dir, WOW_INSTALL: "D:/Games/WoW" },
    );
    assert.equal(bodyRes.status, 0);
  });
});

test("guard-paths fails open on empty stdin", () => {
  withTempDir((dir) => {
    const emptyRes = runGuardHook("", { CLAUDE_PROJECT_DIR: dir, WOW_INSTALL: undefined });
    assert.equal(emptyRes.status, 0);
  });
});

test("guard-paths fails open and logs guard.invalid_input on malformed JSON stdin", () => {
  withTempDir((dir) => {
    const badJsonRes = runGuardHook("{not-json", { CLAUDE_PROJECT_DIR: dir, WOW_INSTALL: undefined });
    assert.equal(badJsonRes.status, 0);
    assert.equal(parseLastJsonLine(badJsonRes.stderr).event, "guard.invalid_input");
  });
});

test("check-agent-docs passes on the repository root with zero warnings", () => {
  const res = runCheckScript();
  assert.equal(res.status, 0, res.stderr);
  const record = parseLastJsonLine(res.stderr);
  assert.equal(record.event, "agent_docs.ok");
  assert.equal(record.validator_warnings, 0);
  assert.equal(record.max_root_bytes, MAX_ROOT_AGENTS_BYTES);
  assert.ok(typeof record.root_bytes === "number" && record.root_bytes <= MAX_ROOT_AGENTS_BYTES);
});

test("check-agent-docs enforces the 22,000-byte LF cap after normalizing CRLF", () => {
  withTempDir((dir) => {
    mkdirSync(join(dir, ".claude"), { recursive: true });
    const exactLf = makeAgentsContent(MAX_ROOT_AGENTS_BYTES);
    writeFileSync(join(dir, "AGENTS.md"), exactLf.replace(/\n/g, "\r\n"), "utf8");

    const passRes = runCheckScript(["--root", dir]);
    assert.equal(passRes.status, 0, passRes.stderr);
    const passRecord = parseLastJsonLine(passRes.stderr);
    assert.equal(passRecord.event, "agent_docs.ok");
    assert.equal(passRecord.root_bytes, MAX_ROOT_AGENTS_BYTES);

    writeFileSync(join(dir, "AGENTS.md"), makeAgentsContent(MAX_ROOT_AGENTS_BYTES + 1), "utf8");
    const failRes = runCheckScript(["--root", dir]);
    assert.equal(failRes.status, 1);
    const failRecord = parseLastJsonLine(failRes.stderr);
    assert.equal(failRecord.event, "agent_docs.root_bytes_exceeded");
    assert.equal(failRecord.root_bytes, MAX_ROOT_AGENTS_BYTES + 1);
  });
});

test("check-agent-docs fails when an agent file has invalid frontmatter", () => {
  withTempDir((dir) => {
    const agentsDir = join(dir, ".claude", "agents");
    mkdirSync(agentsDir, { recursive: true });
    writeFileSync(join(dir, "AGENTS.md"), makeAgentsContent(64), "utf8");
    writeFileSync(join(agentsDir, "broken.md"), "no frontmatter here\n", "utf8");

    const invalidRes = runCheckScript(["--root", dir]);
    assert.equal(invalidRes.status, 1);
    assert.equal(parseLastJsonLine(invalidRes.stderr).event, "agent_docs.validator_failed");
  });
});

test("check-agent-docs fails cleanly when AGENTS.md is missing", () => {
  withTempDir((dir) => {
    mkdirSync(join(dir, ".claude"), { recursive: true });
    const missingRes = runCheckScript(["--root", dir]);
    assert.equal(missingRes.status, 1);
    assert.equal(parseLastJsonLine(missingRes.stderr).event, "agent_docs.root_read_failed");
  });
});

test("check-agent-docs fails cleanly when --root has no directory value", () => {
  const argsRes = runCheckScript(["--root"]);
  assert.equal(argsRes.status, 1);
  assert.equal(parseLastJsonLine(argsRes.stderr).event, "agent_docs.invalid_args");
});
