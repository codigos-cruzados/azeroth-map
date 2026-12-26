# Architecture, workflow and conventions: full root text

Passive reference, reached from root `AGENTS.md` "Healthy Baseline Rule", "Library documentation lookup" and "Anti-degradation governance". It holds the full text behind condensed root sections and any section the owner moves out of root to stay within the line budget. Root stays the active rule; where the two disagree, fix both in the same edit.

---

## Healthy Baseline Rule

You begin work assuming the source branch is GREEN: tests pass, lint clean, build succeeds, type-check clean.

### When verification fails after your changes

1. **Failures are YOURS unless proven pre-existing.** No "pre-existing" claim without evidence.

2. **Acceptable evidence** (one of the following):
   - Captured baseline output before editing, with the failing case appearing identically.
   - An open issue or known-flake annotation in the repo.
   - Red CI status on the source branch (or latest integration merge) for the identical case (cite the run link).

3. **Without evidence, fix it.** It is yours.

### When evidence DOES prove pre-existence: STOP and ASK

You do NOT decide whether to fix a pre-existing failure. The developer does. Surface the failure using this format and await an explicit decision:

```
PRE-EXISTING FAILURE [n/N]
- Check: <test/lint/build name>
- Evidence: <baseline run | issue number | CI run link>
- Drift if fixed: <N> file(s) outside scope, <low|med|high> risk, <small|medium|separate-PR>
- Not investigated. Recommendation: <defer | investigate first | fix (only if trivial)>

Decision options:
  (a) fix now in this PR
  (d) defer; will file a follow-up issue
  (n) defer; mention in PR description only
  (i) investigate further before deciding

Default if no answer (headless mode): (n)
```

Rules for the surface:

- **Surface ASAP, before investigating.** Offer "investigate first" only when needed; the developer decides.
- **Default recommendation: defer.** Recommend "fix" only when the fix is trivially small in a file already being modified.
- **Default action when no answer: defer with PR note (n).** Never silently fix.
- **Apply same flow if YOUR change exposed a pre-existing bug** (a test now reaches a previously unreachable broken path, lint catches a long-existing violation, etc.). Treat it identically.

### Authorization marker (required when developer says "fix")

If the developer authorizes (a), the off-scope fix MUST carry an authorization marker in BOTH places:

**1. Commit message** with `chore(unscoped):` prefix, following the project commit message format (`unscoped` is a legal scope, not an exception):

```
chore(unscoped): Fix <the pre-existing failure>

Authorized during work on #<issue> to reach a healthy baseline.
Outside the issue's scope.

Refs: #<issue>
Co-Authored-By: <Model> <model noreply address>
```

The `Refs:` trailer names the issue the work belongs to; drop it when there is none.

The off-scope fix lives in its own commit, not bundled with the in-scope work.

**2. PR description** with a `## Pre-existing fixes` section:

```
## Pre-existing fixes
- <path>: <one-line description> (authorized during work on #<issue>)
```

The marker is a convention, not an automated gate: reviewers do not emit findings if it is omitted.

### Baseline capture strategy

Two valid strategies. Pick based on suite duration:

- **Lazy with stash** (preferred for slow suites): capture baseline only if verification fails after changes. Stash changes (`git stash -u`), run verification on the clean source branch, capture output, unstash (`git stash pop`), and compare.
- **Upfront** (preferred for fast suites, under ~30 seconds): run verification before editing, capture output, and compare after.

Either strategy provides acceptable evidence.

## Agent discipline

The full text lives in `.claude/references/agent-discipline.md`, copied verbatim from the scaffolding skill; root carries the short form. It is not duplicated here.

## Library documentation lookup

When you need authoritative, version-specific API docs for a library this repo uses, query the **context7** MCP, not memorized snippets.

- **Wired in**: see `.mcp.json` at the repo root. Claude Code prompts once for approval on the first session in this project; approve it and it stays connected. `.claude/settings.json` pre-allowlists the tool names, so individual lookups do not prompt.
- **Workflow**: call `resolve-library-id` to find the slug, then `query-docs` with the topic you care about. Older context7 versions name this tool `get-library-docs`.
- **Strong default**: if a change touches a library API and you have not opened the project's source for that area in this session, query context7 before writing the code.
- **When NOT to call it**: trivial questions, things already documented in this repo's docs, anything you can confirm by reading the project's own source.
- **Higher rate limits (optional)**: set `CONTEXT7_API_KEY` in your shell (or in `.claude/settings.local.json` env) for paid-tier limits.
- **Fallback: WebSearch on official docs, never blogs / SO / random gists.** If context7 returns "library not found" or the topic is too narrow for it, fall back to WebSearch scoped to the vendor's official documentation domain (`site:` operators). The official-doc table for this project's stack:

| Domain | Covers |
|---|---|
| `vite.dev` | Vite (`apps/web`) |
| `doc.rust-lang.org`, `docs.rs` | Rust and crates (`crates`) |
| `tailwindcss.com` | Tailwind CSS (`apps/web`) |
| `vitest.dev` | Vitest (`api`, `apps/web`, `packages/engine`, `packages/api-client`) |
| `svelte.dev` | Svelte 5 (`apps/web`) |
| `hono.dev` | Hono (`api`) |
| `postgis.net` | PostGIS (`db`, `api`) |
| `www.w3.org` | WebGPU and WGSL specifications (`packages/engine`) |
| `developer.mozilla.org` | Web standards |
| `nodejs.org` | Node.js stdlib |

  Cite the source URL whenever you base a code decision on it. **Stack Overflow, Medium, dev.to, random blogs, gists and old GitHub issues are not authoritative.** If the only "answer" you find is on those, surface that uncertainty to the developer before writing code.

## Anti-degradation governance

The root `AGENTS.md` budget is **<= 400 lines**, counted as `wc -l` counts them, and `node .claude/scripts/validate-artifacts.mjs` reports a WARN (`root-line-soft-budget`) above three quarters of it, a WARN (`root-line-tolerance`) above it up to the 10% tolerance (budget * 1.10, rounded down), and an ERROR (`root-line-budget`) past the tolerance. The budget is never above 500; a higher value is itself an ERROR (`root-line-budget-max`). Each subproject index (`<subproject>/AGENTS.md`) and each cookbook fragment (`<subproject>/cookbooks/*.md`) has a budget of **<= 120 lines**, reported as a WARN (`index-line-budget`, `cookbook-fragment-budget`).

- **Placement**: root holds project-wide rules and navigation: what each subproject is, where to read next, and rules that apply across subprojects. Anything specific to one directory lives in that subproject's index or cookbook. A subproject index routes each task to one fragment through its "Read before" table (`| Task | Fragment |`), kept outside AUTOGEN markers; every fragment is routed and every row names a fragment that exists. A fragment over budget is split by task, never trimmed.
- **Generated references are never hand-edited**: every file listed in `.claude/references/.generated.json` is emitted by the scaffolding skill, which records there the sha256 of what it wrote (computed with every CR byte removed, so an LF or CRLF checkout hashes the same). The validator WARNs `generated-reference-edited` when a listed file differs or is missing. Repo-specific facts go to an `AGENTS.md`; a wrong generic rule is fixed in the skill and regenerated.
- **Rule purity**: root and every reference declare active invariants only: schemas, closed vocabularies, regexes, failure criteria. No historical chronicles ("formerly X, now Y"), debate logs or conversational quotes. Transitions belong in git commits and PR descriptions; deliberations belong in ADRs/RFCs. Full rule: `.claude/references/agent-discipline.md`.
- **Author** (whoever edits root): keeps normative rules in root. Operational detail (runbooks, measured inventories, command catalogues, long examples) and history go to `.claude/references/`, leaving at most a one-line pointer in root. A new reference gets that inline pointer in the root section that uses it; only a reference no root section points at gets a row in root's "Passive references on demand" table, with the task that triggers reading it.
- **Hand edits go outside AUTOGEN markers**: a regeneration discards whatever is inside one (see the markers section below).
- **Validator** (`node .claude/scripts/validate-artifacts.mjs`): enforces balanced and unique AUTOGEN markers, no heading duplicated across a marker, the AI-generation disclosure in the commit and PR formats, and the root line budget, and warns on the soft root, index and fragment budgets, unrouted fragments and dangling routing rows, and edited generated files.
- **Owner** (the team member who owns the agent docs): approves every move between root and a reference. **Detail is never deleted to meet the budget: it moves**, verbatim, to the reference whose row matches the task that needs it. Where no reference fits, it goes below the "Moved from root" sentinel at the end of this file.

Where moved content goes:

| Content | Destination |
|---|---|
| Full text of a condensed root section | this file |
| Historical Lessons Learned entries | `.claude/references/troubleshooting.md` |
| Full Code Path Parity rows, with hash commands | `.claude/references/code-path-parity.md` |
| Anything else operational | this file, below the sentinel, under the root heading it came from |

### `AGENTIC-SETUP:AUTOGEN` markers: what they mean now

A matched pair of `AGENTIC-SETUP:AUTOGEN` HTML comments (one suffixed `START`, one `END`, both naming the same block) marks a region the scaffolding skill may regenerate, **discarding whatever is inside**.

The marker syntax is described here, not quoted: `validate-artifacts.mjs` and `pl-validate-agent-docs` count a literal example as a real marker. Read a real one in root `AGENTS.md` for the exact form.

- **Content that is a measured fact about this repo does not live inside a marker.** Root emits "Branch types", "Verification before push", "Cross-cutting patterns", "Scratchpad" and "Per-subproject guidance" without markers for that reason, and each subproject index emits its "Read before" routing table the same way. When you correct a block that is still wrapped and the correction is a measured fact, remove its two marker comments in the same edit.
- **Markers stay only where the content really is a template**: the overview, the policy blocks copied from the scaffolding skill's canonical formats, and the `*-header` blocks that hold nothing but a pointer to a format reference.
- **Both "Add ... below this line" sentinels are load-bearing** and stay: Lessons Learned entries and Code Path Parity rows go *below* them, outside any marker.
- **Opting out of regeneration**: a section whose heading is present but whose marker pair was removed is hand-owned; a re-run diffs it and rewrites only a sentence that contradicts a current generated rule, replacing it with that rule and reporting the rewrite. A section with neither heading nor markers is emitted again. Conditional sections are re-evaluated on every run.
- **A regeneration is not idempotent against these files.** If you run the scaffolding skill again, diff the result and keep the hand-authored blocks.

---

## Moved from root

<!-- Add entries below this line: moved sections, each under the root heading it came from. The skill only appends below (a new heading, skipped when it exists) and never edits existing entries. -->

## Agentic setup

- `CLAUDE.md` imports root `AGENTS.md`. `.gemini/settings.json` makes Gemini read it too. `.agents/skills.json` exposes `.claude/skills` to Antigravity without duplicating files.
- Nested `AGENTS.md` files in `apps/web`, `packages/engine`, `packages/api-client`, `api` and `crates` hold that package's commands and hard constraints. They link to `docs/` by path and never copy doc text.
- Claude Code: `.claude/settings.json` (committed) holds the permission rules and the hooks in `.claude/hooks/` (path guard, formatter on edit, and the `check:fast` stop check). Project skills are in `.claude/skills/` and subagents in `.claude/agents/`. `.claude/settings.local.json` stays local and is never committed.
- Antigravity bridges `.claude/hooks/` and `.claude/settings.json` via the user's global hook; `.mcp.json` wires `context7`, `playwright` and `chrome-devtools` for Claude Code while Antigravity uses global `mcp_config.json` (details in `ONBOARDING.md`).
- Module boundaries are enforced twice: `eslint.config.js` (editor and `mise run lint`) and `.dependency-cruiser.cjs` (`mise run boundaries`). The Rust crate graph is checked by `scripts/check-crate-graph.mjs`; `deny.toml` configures cargo-deny.

## Branch workflow

- **`feature/<slug>`**: new work, an improvement, a task. Base: `main`; merges back via PR.
- **`bugfix/<slug>`**: a fix for a defect (an issue labelled `bug`). Base: `main`; merges back via PR.
- `<slug>` is a short kebab-case slug of the issue title (or of the task summary when there is no issue), with no issue number. No other prefix exists.
- Create branches with `/pl-address-issue` (it picks the prefix from the issue's `bug` label; `--bugfix` / `--feature` override); the skill documents its flags.
- **Branch in place**: In standalone single-checkout CLI sessions, run `git pull --ff-only` on `main`, then `git switch -c <prefix>/<slug>`; use a dedicated worktree only on request. Inside an Orca-managed child worktree (`orca.yaml` and `.worktreeinclude` already provisioned the isolated checkout and env files), work directly on the worktree's branch without switching `main` or nesting `.worktrees/`.
- **Work goes through a branch and a PR by default.** The PR body says `Closes #N` for the issue it resolves; every commit carries `Refs: #N`. When the developer asks for a direct commit to `main`, make it and name it in the final report.
- **On a `feature/` or `bugfix/` branch, commit, push and open the PR without asking** once the gates pass (tests, lint and format where configured, and the review step): `gh pr create` into `main`, then report the commit hash and the PR URL. A failing gate stops everything: no commit, push, PR or issue write. The developer opts out in words or with `--no-push`. On `main`, commit or push only on the developer's word. Never `--force` a shared branch, never rewrite shared history.
- **Merging is manual by default, with local opt-in.** Do not run `gh pr merge` on your own initiative unless the developer asks or pre-authorizes `gh pr merge` in gitignored `.claude/settings.local.json` (`permissions.allow`). When pre-authorized there (overriding `/pl-address-issue` Step 11's manual-merge default), wait for required CI checks to pass, run `gh pr merge <n> --squash --delete-branch` into `main`, switch back to `main`, and fast-forward pull.

## Blocked actions

**What is blocked.** Only the `PreToolUse` hooks in `.claude/hooks/` and the `deny` list in `.claude/settings.json` block a call. Every other rule in root `AGENTS.md` is a default the agent follows and reports on when the developer chooses otherwise.

- **Shell commands** (`block-dangerous-commands` hook, Bash and PowerShell): `git push --force`, `-f` or a `+refspec` (also denied in settings); `git push --force-with-lease` except to a named `feature/` or `bugfix/` branch (`git push --force-with-lease origin <branch>`); `git reset --hard`; `git branch -D` / `--delete --force`; skipping git hooks (`--no-verify`, `--skip-pre-commit`, `git commit -n`, `git -c core.hooksPath=...`); a recursive delete of `.git`, `/`, a drive root, `~`/`$HOME` or `.` (the repo root); `git add` / `git stage` of a real `.env*` file or a `secrets/` path (env templates such as `.example.env`, `.prod.example.env`, legacy `.env.example` are allowed); a repo-wide `eslint` or `prettier --write` run (no path, `.`, `*`, `**/`); `--break-system-packages`; shells nested too deep to inspect.
- **File edits** (`block-protected-paths` hook): `.env*` (env templates allowed), `secrets/`, lockfiles (`package-lock.json`, `pnpm-lock.yaml`, `yarn.lock`), `.deploy/**/*.env`, `configs.production.json`, the leak-gate configs `lefthook.yml` and `.gitleaks.toml`, and the repo-specific patterns in the hook; focused tests (`.only`, `fdescribe`, `fit`) in any test file.
- **Denied in settings**: every GitHub delete (`gh repo delete`, `gh issue delete`, `gh release delete`, `gh project delete`, `gh project item-delete`, `gh run delete`, `gh label delete`, `gh cache delete`, `gh secret delete`, `gh variable delete`, `gh api` with `-X DELETE` / `--method DELETE`). `gh api repos/...` calls that send a method or fields prompt for confirmation; `gh pr merge` (unless allowlisted locally in `.claude/settings.local.json`), `gh pr close` and other unlisted writes prompt too.
- **Blocked actions go to the developer as one script.** When a task needs one or more actions that a `deny` rule or a hook blocks, do not retry them or look for another route. Write them, in order, into a single Bash script `.me/<task>/run-blocked.sh` (starting with `set -e`), show it with one line per action and why, and ask the developer to run `! bash .me/<task>/run-blocked.sh`. The `!` prefix runs Bash, also on Windows, so the script is never PowerShell. Continue once the developer confirms it ran.

## Verification before push

| Stack | Gate |
|---|---|
| TypeScript: `api`, `apps/web`, `packages/engine`, `packages/api-client` | `mise run lint`, `mise run typecheck`, `mise run boundaries`; tests with `mise run test` (vitest in `api`, `apps/web`, `packages/engine`, `packages/api-client`) |
| Web bundle: `apps/web` | `mise run bundle-size` (builds, then checks the 150 KB gzip shell budget) |
| Rust: `crates` | `mise run rust:check`, `mise run crates:check`; tests with `mise run test` (`cargo test --workspace`) |
| Agent docs | `mise run agent-docs:check` (`validate-artifacts.mjs` and root `AGENTS.md` <= 22,000 B LF) |

If a check fails, fix it before pushing by default. When the developer chooses to push with a failing or skipped check, push and name that check in the PR description and final report; `--no-verify` and skip-flags stay blocked. Failures are subject to the Healthy Baseline Rule.

## Scratchpad

- Everything that is not versioned goes in ONE folder per task: `.me/<slug>/`, the slug of the work's branch (e.g. `.me/add-login/` for `feature/add-login`). That covers issue briefs, plans, agent-generated docs, logs and command output, disposable scripts, sample repos, proposed file copies, binary fixtures and experiment notes. `.me/` is gitignored, except `.me/research/`, which is versioned.
- Never write scratch output to `/tmp`, `%TEMP%`, a tool-provided scratchpad or any other location. Every subagent prompt names the task folder explicitly.
- Do NOT drop `NOTES.md`, `IMPLEMENTATION_PLAN.md`, or similar files into source trees. Use the scratchpad.
- Place manual git worktrees under `.me/<task>/worktrees/<slug>`, never under `.worktrees/`: ESLint (`mise run check:fast` / `mise run lint`) ignores `.me/**` but walks `.worktrees/`.

## Triage vs implementation mode

<!-- AGENTIC-SETUP:AUTOGEN:triage-vs-implementation START -->
Not every request requires code changes. Determine the correct mode before acting.

**Implementation mode** - when the request uses action verbs: "fix", "implement", "open a PR", "address", "build", "add", "create".
- Follow the relevant subproject's AGENTS.md cookbook.
- Run verification commands before declaring done.
- Commit, push and open a PR only as "Workflow rules" says.

**Triage mode** - when the request is exploratory: "look into this", "can you check", "what would it take to", "is this a bug?".
- Investigate, summarize findings, propose a plan.
- Do not start editing code without confirmation.
- If the path is unclear from the issue and the codebase, ask before guessing.

When the trigger is ambiguous, default to triage and ask.
<!-- AGENTIC-SETUP:AUTOGEN:triage-vs-implementation END -->

## Data changes

<!-- AGENTIC-SETUP:AUTOGEN:data-changes START -->
- **An agent never writes to a non-local database.** No migration run, no data script, no "just this once". Shared environments get the change from whoever runs the release, as part of the release.
- Only the migrations of the repository's own migration system (a versioned migration tool), run by that system, are committed and reviewed in the PR; the generator never adds one. An ad-hoc data script is never versioned in any repository: it lives in the gitignored scratchpad `.me/<slug>/`, is idempotent, dry-run by default, and writes only with an explicit `--apply`.
- The rollback point is stored before overwriting or deleting anything not recomputable, in its own task-named table: never a marker field on the touched records, never the migration tool's ledger.
- Database-resident content (configuration, templates, prompts) is data: editing it travels the same way.
- The PR description carries the vehicle (a migration in the diff, or an ad-hoc data script outside it), the tables it changes and the order relative to the deploy. When a release drops the reader's tolerance for a stored legacy value, the data change runs **before** the deploy and the PR says why.
- Full rules: `.claude/references/data-changes.md`.
<!-- AGENTIC-SETUP:AUTOGEN:data-changes END -->

## PR description format

In this repository `.github/pull_request_template.md` sets the sections; see `.claude/references/pr-format.md`, section 0.

<!-- AGENTIC-SETUP:AUTOGEN:pr-description START -->
Sections, in this order: `## Title & Issue Link`, `## What Changed`, `## Why It Changed`, `## How It Was Tested`, then the conditional sections in the order the bullets below list them, and `## Visuals & Context`, closed by the disclosure footer. Full template and worked example: `.claude/references/pr-format.md`; read it before drafting a description.

- **Title**: the commit subject convention (`<type>(<scope>): <subject>`). The body's first line is `Closes #N` for the issue the PR resolves (`Refs: #N` for an issue it only touches); `Issue: none` when there is no issue.
- **Section headings**: fixed English tokens, never translated; content follows the project docs language.
- **`How It Was Tested`**: executed commands and real output only; declare unverified steps on a `No verificado: <what> - <why>` line (a fixed token, like the headings).
- **`Declared change`**: optional heads-up on shared boundaries.
- **`Pre-existing fixes`**: required when fixing off-scope failures authorized under the Healthy Baseline Rule.
- **`Visuals & Context`**: real artifacts only, never placeholder URLs; `N/A` needs a stated reason.
- **AI-generation disclosure**: required one-line italic footer naming skill, model and the account it is published under (or `not reviewed by a human before publishing` when opened by an autonomous workflow).
<!-- AGENTIC-SETUP:AUTOGEN:pr-description END -->
