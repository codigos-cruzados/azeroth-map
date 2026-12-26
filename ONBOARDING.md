# Onboarding — azeroth-atlas agent toolkit

## Day one

1. Install Claude Code, Node, the GitHub CLI `gh` and [mise](https://mise.jdx.dev), then run `gh auth login` (github.com, HTTPS, browser login).
2. In the clone: `mise install` (installs the pinned tools, gitleaks included), then `pnpm install` (its `prepare` script runs `lefthook install`), so gitleaks checks every commit before it is created.
3. Create `.claude/settings.local.json` (gitignored, like the `.claude/*.proposed` exemplars, so a fresh clone has neither) with this content: it pre-approves the MCP servers. Add an optional key only when your OS user or shell environment does not already define it ("Optional keys" below).

   ```json
   {
     "enabledMcpjsonServers": ["context7", "playwright", "chrome-devtools"]
   }
   ```
4. Restart Claude Code (or `/restart`) and approve the project hooks from `.claude/settings.json`; the MCP servers are pre-approved by step 3.
5. Check the setup: `gh auth status` lists your account; `node .claude/hooks/test-hooks.mjs` prints a one-line summary (`--verbose` for every case); `node .claude/skills/pl-review-pr/scripts/auth-probe.mjs` checks that the review engine reaches GitHub with your `gh` login.
6. Work: `/pl-address-issue <#N or a sentence>`; before committing on your own, `/pl-review-working-tree`. The guardrails are in root `AGENTS.md` -> "Blocked actions".

Then read root `AGENTS.md` (the rules) and the subproject `AGENTS.md` closest to the code you touch; the closest one wins.

## Credentials

GitHub needs no key in any file: `gh auth login` keeps the token in your OS credential store, and every skill and the review engine (`gh auth token`) use that login. Never put a `GITHUB_TOKEN` or `GH_TOKEN` in `.claude/settings.local.json`: it would override your login for every `gh` call.

### Optional keys

Add one to the `env` block of `.claude/settings.local.json` only when your shell does not already define it, and never as an empty string (an empty key hides your user-level variable). Names are exact: no aliases.

| Key | Needed by | Where to get it |
|---|---|---|
| `CONTEXT7_API_KEY` | library docs lookups, optional | `context7.com`; raises rate limits |
| `REVIEW_PR_AUTHOR`, `REVIEW_PR_MODEL` | `/pl-review-pr` comment footer, optional | Your handle; the model name for a manual run |

## How the agent works

- **Source of truth:** root `AGENTS.md` + the closest subproject `AGENTS.md`. `CLAUDE.md` is a one-line alias to `AGENTS.md`.
- **Two modes:** *triage* (exploratory — investigate and propose, no edits) vs *implementation* (action verbs — follow the cookbook and verify; once the gates pass on a `feature/` or `bugfix/` branch, commit, push and open the PR without asking, unless you say otherwise or pass `--no-push`). When ambiguous the agent defaults to triage and asks.
- **Library docs:** the agent queries the `context7` MCP for version-specific API docs, falling back to official-doc domains via WebSearch — never blogs / Stack Overflow as authority.
- **Healthy Baseline:** the agent assumes the branch is green; failures after its edits are its own unless proven pre-existing, and pre-existing failures are surfaced for your decision, never silently fixed.

## Agents (`.claude/agents/`)

| Agent | Use it for |
|---|---|
| `issue-implementer` | Executes the Step 7 plan handed over by `/pl-address-issue`: applies the subproject cookbook and runs lint/build/type-check. Never branches, opens a PR or writes to an issue; commits or pushes only when the hand-off says to. |
| `logic-reviewer` | Correctness only: wrong output, crashes, data loss, races, leaks, regressions. Runs by default whenever non-test code changes. |
| `security-reviewer` | Runtime security only: injection, authn/authz, multi-tenant leakage, PII in logs, unsafe deserialization. **On request** - `--with security` or `--profile full`. |
| `architecture-reviewer` | Does the implementation follow the agreed design. **Optional** — runs only when you supply the design (`--design <path>`), also under `--profile full`. Without it, it aborts rather than guessing. |
| `patterns-reviewer` | Cookbook compliance: file map, conventions, Code Path Parity, known pitfalls. **On request** - `--with patterns` or `--profile full`, and only when a touched subproject has a cookbook. |
| `secrets-reviewer` | Secrets and personal data written into the repo (code, tests, fixtures, docs, config) and the gitleaks configuration. **Always** - every review, every profile, documentation included; `--no-secrets` turns it off. A documentation-only change runs this reviewer alone. |
| `test-reviewer` | The changed tests: behavior coverage, tests that lock in internals, anti-patterns, synthetic test data. Runs whenever a test file changes, every profile. |

You never dispatch these yourself; the two review skills below fan out to them, merge their
reports and verify every finding against the real diff. `logic`, `security`, `secrets`, `test` and
`patterns` run on Haiku, `architecture` on Sonnet, all at high effort; `--model`
overrides it for one run.

**They are not adversarial and they do not nitpick.** Each carries a closed emission filter: a
finding must be inside that agent's concern, quotable from the diff, introduced by your change,
and attached to a concrete bad outcome. Style, naming, formatting and "you could also write it
this way" are never findings. Every finding stops approval until it is resolved; severity (`blocker` / `warning`) only measures its impact.

## Skills (`.claude/skills/`)

Every workflow below is a **skill**; this repo has no slash commands. Invoke a skill by its `/name`.

| Skill | What it does | Common flags |
|---|---|---|
| `/pl-address-issue <#N or a sentence>` | Branch (`feature/` or `bugfix/` from the issue title), plan, implement, run the e2e and review; once the gates pass, commit, push, open the PR and run the issue writes, then report. An issue number or plain words both work. | `--bugfix`, `--worktree`, `--no-issue`, `--no-push` |
| `/pl-review-working-tree` | Review your uncommitted change before you commit; every finding stops it until resolved. Local only. `--destination` defaults to the branch upstream, then `main`. | `--profile default\|full`, `--with patterns,security`, `--design <path>`, `--no-secrets`, `--concerns <list>` |
| `/pl-review-pr <PR-id\|url>` | Review one PR and post the verified inline comments with one verdict after your yes. A `default` review a `full` review already covered on the same head is reported and skipped. | `--profile default\|full`, `--with patterns,security`, `--design <path>`, `--no-secrets`, `--force` |
| `/pl-address-review [PR-number\|path]` | Apply PR review feedback to its branch; no argument means the current branch's PR. Once the fixes verify, commits and pushes without asking; resolves the addressed threads when you ask. Never replies, never merges. | `--no-push` |
| `/pl-attach-evidence <#N>` | Post the resolution comment with links to the evidence (CI artifacts, optional uploads), and close the issue or move its card to Done when you pass `--close` or ask; writes without asking and reports what it wrote. `/pl-address-issue` runs it after the push. | `--attach <path>`, `--run <id>`, `--close`, `--comment-only`, `--no-comment` |
| `/pl-draft-lesson [PR-number]` | Propose a durable lesson into `.claude/references/lesson-proposals.md`; ask to promote it into `AGENTS.md`. | - |
| `/pl-validate-agent-docs [subproject-path]` | Check every `AGENTS.md` against the code. Monthly sweep; reports only. | - |

## Integrations (through `gh`)

- **GitHub Issues** - the agent reads issues with `gh issue view`. Its writes run without asking, each listed in the final report: a resolution comment with links to the evidence after the push, and the closing status (the issue closed) only when you pass `--close` or ask for it. `--no-comment` or your words skip the comment. Issue create/edit happens only when you ask; deletes are denied.
- **GitHub** - reads are free (PRs, diffs, checks, runs). Writes: **opening a PR** (`gh pr create`, run by `/pl-address-issue` after the push once the gates pass, with `Closes #N`), **recording a review verdict** (`gh pr review`, only when you explicitly ask; on your own PR GitHub allows only a comment), **`/pl-review-pr` posting inline comments** (deterministic verifier + human y/n), and **resolving review threads** you agreed to (`/pl-address-review`). Deleting a repository, issue, release, run or project is denied outright.
- **Evidence** - CI runs keep their reports as Actions artifacts for 7 days; the resolution comment links the run.

## Branch model

- Branches: `feature/<slug>` and `bugfix/<slug>`, the slug from the issue title, both cut from `main` in place and merged back through a PR whose body says `Closes #N`. There is no other prefix. See root `AGENTS.md` -> "Branch types".
- **Merging is manual by default, with local opt-in**: `gh pr merge` is unlisted in shared `allow` (so it prompts by default) and agents leave PRs unmerged unless you ask or add `"Bash(gh pr merge*)"` and `"PowerShell(gh pr merge*)"` to `permissions.allow` in gitignored `.claude/settings.local.json`.
- **Defaults, not gates:** an issue, a branch plus a PR, and green verification are what the agent does by default. When you ask for work without an issue, a direct commit to `main` or a skipped check, the agent does it and names it in its report. Only the `.claude/hooks/` guardrails, the gitleaks hook and the settings `deny` list block anything; root `AGENTS.md` -> "Blocked actions" lists them.

## Conventions worth knowing on day one

- **Lessons Learned / Code Path Parity:** living sections in each `AGENTS.md`. When a fix teaches something durable, `/pl-draft-lesson` writes a proposal to `.claude/references/lesson-proposals.md`; promoting it into `AGENTS.md` is your call.
- **Scratchpad:** keep notes/plans out of the source tree; use the project's gitignored scratchpad folder.
- **Secrets and personal data:** never commit a credential or real personal data, tests and fixtures included; test data is synthetic (`user@example.com`). gitleaks blocks the commit and CI scans the full history; root `AGENTS.md` -> "Secrets and personal data".
- **E2E for web changes:** if this repo has an end-to-end suite, a change to a web frontend ships its happy-path e2e (new or updated). If a web change is delivered without one, record the justification in the PR/commit. See the e2e subproject's `AGENTS.md`.

<!-- Team additions (custom agents, commands, project-specific onboarding) go below. The skill never edits below this line. -->

## Antigravity (agy) dual-harness notes

- **Rules**: Antigravity discovers root and subproject `AGENTS.md` files hierarchically without `CLAUDE.md`. Root `AGENTS.md` stays under Antigravity's 24,000-byte per-file rule cap.
- **Skills**: `.agents/skills.json` registers `.claude/skills` (`pl-*` skills) for Antigravity with zero file duplication.
- **Hooks and denies**: `.claude/settings.json` and `.claude/hooks/*.mjs` are bridged in Antigravity by the user's global `enforce-repo-rules.mjs` `PreToolUse` hook; no `.agents/hooks.json` is needed.
- **MCP**: Antigravity does not read repo-root `.mcp.json` (it wires `context7`, `playwright` and `chrome-devtools`); configure the servers you need in `~/.gemini/config/mcp_config.json`.
- **Repo tasks**: `mise run annotations` inspects open map review annotations; `mise run check` and `mise run test` run typechecks and unit tests.

## Machine-local paths

- Copy `.env.example` to gitignored `.env` and set `WOW_INSTALL` to your WoW Forever install folder (the parent of `Data/` and `.build.info`). Docker Compose and `.claude/hooks/guard-paths.mjs` both read `WOW_INSTALL` (falling back to the repository owner's default when unset).
- Optional personal paths (such as `WOW_FOREVER_KB_DIR` or extra tool-path denies for your install location) belong in gitignored `.claude/settings.local.json` or your shell environment, never in tracked docs.
