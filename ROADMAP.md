# Roadmap

pipetrain plans the merge order of pull requests across repos. This file says where it is going. It is a direction, not a promise: nothing here has a date, and the order can change when real use says so.

## Principles

- **Read-only by default.** The default commands never write to GitHub. Anything that writes is a separate, explicit, opt-in mode.
- **Stable contracts.** `plan --json` (schema 1) and `plan --emit queue` only ever gain fields or lines. Tools that consume them keep working.
- **When in doubt, serial.** An edge the planner cannot prove goes in series and shows its reason. Wrong-but-slow beats wrong-and-broken.
- **Config first.** Rules that differ between teams (layers, gates, branch naming) live in the config, not in the code.

## Done

- `plan`: dependency order from `Depends-On`, package bumps, same deploy target, DDL/infra pauses, layers, parallel lanes, with the reason of every edge and a `?` for what it cannot decide.
- Discovery of the day's train branch, branches shared across repos, `--all` for any released PR, or explicit `org/repo#n`.
- Already-merged checks by commit and by file content (catches squash merges).
- Deploy-branch bundle suggestions that save pipeline runs.
- `--json` (schema 1), `--emit queue`, colored output with origin and order maps.
- Typed errors that say what happened and what to do next.
- `doctor`: checks the token source, API reach, rate limit, config and org visibility, with the exact command to fix each problem.
- Profiles (`--profile`, `profiles`, `orgs`, `init`), selected by flag, working folder, `default_profile` or the only profile, and an explicit repo order in the config (`[[order]]`).
- Automatic dependency order from the manifests (NuGet and npm): when a repo references a package that another repo in the plan publishes, the publisher goes first and the reason names the package. A project with no `PackageId` publishes its assembly or project name. An explicit `[[order]]` wins, and repos that reference each other raise a `dependency-cycle` question. Dependencies between ecosystems (NuGet to npm) cannot be detected and stay explicit.

- Queue output carries a `# bundle` comment per suggested deploy branch.
- Queue output carries a `# wait` comment before a PR that bumps a package published earlier in the queue. Checking the feed stays with the runner.
- `pipetrain order suggest` prints the discovered chain as an `[[order]]` block, read-only.

- A local cache for data that never changes for a key (the paths of a PR keyed by base tip and head sha, trees and manifests by commit sha, blob ids by head sha), with `--no-cache` and `--refresh` on `plan` and `order suggest`. Mutable data such as reviews, checks and branch tips is never cached, and neither is a token or a diff. The second run of a real queue went from 38 to 11 requests with the same output.
- A progress spinner on stderr for `plan` and `order suggest`, drawn only on a terminal after 300 ms, off with `--no-progress`, `--json`, `CI=true` or a redirected `--emit queue`. stdout is never touched.
- A DDL or infra PR that must follow another PR by a package, dependency or target edge is a late gate: it runs after its predecessors with the pause right before it, instead of a question. `--json` marks it with `gate_late`.
- The summaries show how long the run took: a `time` line in `plan`, `... in 3.2 s` on the `order suggest` request line, a `time` line in `doctor` and `stats.elapsed_ms` in `--json`.
- The `# wait` comment names the version the consumer bumps to, read from the consumer PR's manifest diff, and `--json` carries it as `after[].version`. Checking the package feed is `pipetrain feed`.
- A read-only conflict report: PRs of the same repo that change the same files, with the kind of file (lockfile, sql, generated, other), in the text output, `--json` (`conflicts`) and as `# conflict:` lines in the queue. The reason of a PR skipped for failing checks names the failing checks.
- `pipetrain bundle`: dry run by default, `--apply` creates the deploy branch and retargets the bundled PRs, one write at a time, stops at the first failure. It never merges or opens the deploy PR.
- PR author in the output and a filter for your own PRs (--mine, --author, authors in the config): the plan is computed with everyone and the PRs of other authors are only hidden, so the order stays right.
- The spinner is colored and shows the elapsed time while it runs.
- `pipetrain bundle --apply` shows a live colored checklist on stderr while it writes, one row per action with its duration, and stops with the failed row in red. Off with `--json`, `--no-progress`, `CI=true` or a redirected stderr.

- `pipetrain feed <package> [--version <v>]`: a read-only check of whether a version is published in its NuGet or npm feed (GitHub Packages or a public registry), with `--json` and exit codes a runner can use.
- `pipetrain bump <package> [--to <v>]`: a dry run of the consumer bump, built on `feed`. It reads the manifests of the chosen repos (or the exact repos of the profile) and reports each as `change`, `up_to_date`, `ahead` or `range`, with `--json`. Without `--apply` it writes nothing.
- `pipetrain bump --apply`: opt-in, opens one draft PR per repo from an isolated branch with a commit that moves the manifests the dry run lists as `change`, only after the version is proven in the feed. It reuses the git, restore and push logic of `merge --bump`, never forces a push and stops at the first failure. NuGet needs one solution and lock files; npm skips repos with a lock file. See the README and `docs/publication-bump.md`.
- `plan --check-feeds`: an opt-in flag that appends `(published)`, `(not yet)` or `(feed check failed: ...)` to each `# wait` comment that names a version, using the `feed` lookup. Informational only, with `published` and `feed_error` on `after[]` in `--json`.
- A train label in addition to the branch name: `train_label` in the config (and in a profile) marks the PRs of the train by label, next to `train_branch`. A PR that matches either one is in the train.
- `bump --only major|minor|patch`, `--changes-only` and `--check`: additive options on the dry run. `--only` (repeatable) leaves the other levels as `other_level`, `--changes-only` lists just the manifests that would change, and `--check` exits 1 when something would. Without them the output and the JSON are unchanged.
- `pipetrain feed <package> --version <v> --wait [--interval <s>] [--timeout <s>]`: blocks until the version is published, with exit codes a runner can use (0 published, 1 timeout, 2 refused, 3 persistent error). Progress goes to stderr, the result to stdout once, and `--json` gains `waited`, `attempts`, `elapsed_seconds` and `timed_out` with schema 1 intact.

- Package detection for `Cargo.toml`, `pyproject.toml` and `go.mod`, next to NuGet and npm: a repo that publishes a package and another that references it get the `dependency` edge, and a readable version bump in the manifest diff gives the `package` edge and the `# wait` line. `path`, `workspace` and `git` dependencies, compound ranges and Go pseudo-versions never become a version. The 0.14.0 release limits feed checks and consumer bumps to NuGet and npm.
- `plan` and `bundle` accept `repo#12` without the org: the name is looked up in the orgs of the active profile (or `--org`), one `GET /repos` per org and distinct name, never cached. A name in two orgs is an error that lists them, and a name in none is an error with the next step. `org/repo#12` and `--json` and `--emit queue` are unchanged.

- Prebuilt binaries: a tag `v*` triggers a workflow that builds Windows x86_64, Linux x86_64 and aarch64 (static musl) and macOS arm64 and x86_64, plus `.deb` and `.rpm` for Linux x86_64 and aarch64, and publishes them with `SHA256SUMS` and a build provenance attestation to a GitHub Release. `install.sh` and `install.ps1` install into a user folder and verify the SHA-256. Publishing the crate on crates.io is a separate manual step, documented in `docs/releasing.md`.
- `pipetrain update --check` checks for a newer release. Since 0.6.0, plain `pipetrain update` downloads the release, verifies SHA-256 and replaces the executable.
- Since 0.14.0, `plan` and `merge` simulate the merge order of PRs with the same base in the same repository and identify conflicts introduced by an earlier PR.
- A GitHub Action (`action.yml`, composite, read-only): installs the release binary for the runner, verifies it against `SHA256SUMS`, runs `plan` with `refs`, `all`, `profile`, `config` and `emit` (`json`, `queue`, `text`), and publishes `queue`, `json`, `text` and `exit-code` as outputs and in the step summary. Exit 3 only fails the step with `fail-on-questions`. See `docs/github-action.md`.

- An opt-in local usage log (`log = true`, `PIPETRAIN_LOG=1`, off with `--no-log`): one JSON line per run with the command name, exit code, error type, duration, request count and cache hit, never tokens, names, arguments or paths, rotated at 1 MiB. `pipetrain log --summary` reads it. Nothing is sent anywhere.

- `pipetrain mcp`: a read-only MCP server over stdio with five tools (`plan`, `feed`, `bump` as a dry run, `doctor`, `order_suggest`) that return the same `--json` schema 1 as the commands. No port, no daemon, no write tool. See `docs/mcp.md`.

- Compact `merge` output by default: a dry run and a confirmation with one line per PR (step, `repo#n`, state and the single cause that blocks it) and a short footer, one final line per finished PR during `--apply`, and a short final report with a block per failure. Per-check detail and the full text move to `--verbose`. See `docs/merge.md`.

## Next

These three items are approved, in the order below. No release date is set. The last published version at the start of this work was 0.14.0.

1. **Registry checks and consumer bumps for Cargo, PyPI and Go modules.** For each ecosystem, stage a producer version in a test registry, detect its publisher and consumer from their manifests, and verify the version with both `plan --check-feeds` and `feed`. Preview the consumer bump, then exercise `bump --apply` against a local Git remote and verify the exact diff in the draft branch. Document supported requirements, registry selection, lock files and cases that need the maintainer's decision before a write.
2. **Dependency audit on pull requests.** Run `cargo audit` on the application's locked dependencies. The job must pass with a clean lockfile and return a failing exit code for a known advisory in a separate fixture. See the [reproducible audit check](docs/dependency-audit.md). `cargo deny` is optional.
3. **Compact human-readable plan.** The default view must show execution order, pauses and actionable blockers. The verbose view must give the full reasons and per-check detail. Run the same plan through both modes and verify identical queue output and compatible schema-1 JSON, including existing dependency and wait fields.

Validate the local implementation with the acceptance tests above, formatting, clippy and the locked test suite. Record a shipped version only after the PR checks pass on GitHub, the changes reach the default branch and a published release contains them.

| Item | Local acceptance evidence | Published version |
|---|---|---|
| Registry checks and bumps | [Producer, registry, plan and consumer draft](tests/bump_apply.rs), [registry protocols](tests/feed_cli.rs) and [manual-update cases](tests/bump_scan.rs) | Pending |
| Dependency audit | [CI job](.github/workflows/ci.yml) and [known-advisory failure fixture](docs/dependency-audit.md) | Pending |
| Compact plan | [CLI checks for compact text, verbose detail, JSON and queue](tests/preflight.rs) and [gate and feed rendering](tests/render.rs) | Pending |

All three items passed local acceptance on Windows on 2026-11-26. Formatting, Clippy and the locked test suite passed. The eight opt-in tests that write to GitHub sandboxes require a separate run. The application lockfile passed the audit, and the isolated known-advisory fixture returned exit code 1. The pull request records hosted checks for each revision. The published version is recorded in the table when a release contains the changes.

### Readable publication plans

Make the human-readable `plan` and `merge` preview easy to scan: show a compact numbered publication sequence, why a step waits, and the next action. Distinguish normal dependency waits from actual blockers, and explain what confirming will publish. Move repeated preflight rows, state metadata, API estimates, check URLs and technical identifiers into an expanded view. Keep the JSON and queue contracts unchanged.

### Opt-in confirmation skipping

Expose the existing `merge --yes` option clearly in help, confirmation prompts and generated publication commands. Let wrapper scripts pass this explicit choice through every stage, including recovery and resume, so a user does not have to repeat the standard merge approval. Explain that this option accepts the merge confirmation; required reviews, CI and DDL/infra gates keep their own controls.

## Later

Bigger or riskier, no order yet:

- User-configurable merge-state storage: local files remain the default, preserving `--state FILE` and existing resume behavior. Users can later opt into their own S3 bucket and prefix with their own AWS credentials. An optional S3 backend is deferred; this stage keeps the existing local storage without provisioning cloud resources.
- The future S3 backend needs object versioning, an exclusive renewable lock per queue, conditional writes, recovery of interrupted runs and a deliberate migration from local files. Remote persistence or lock failures must stop new side effects; never silently fall back to local storage.
- The future S3 backend uses the user's AWS credential provider or named profile and accesses S3 directly, without a central hosting account, authorization service or separate application login. Configuration selects the bucket, region, prefix and credential source; never embed AWS secrets in the executable, repository or state. Credential-provider support and retention policy remain to be decided before implementation.
- Discover orgs and repos from local clones, and use the token Git already stores as a last-resort credential.
- Conflict resolution in steps: mechanical rules first (lockfiles, version bumps, append-only files), then proposed diffs for the rest that a human approves, then rebase on a throwaway branch that is always reversible.
- Extend opt-in consumer updates after a package release. The existing `merge --apply` already executes and resumes merges with a report. `merge --bump` already prepares reviewed NuGet consumer drafts when it can prove publication. Broader automatic consumer release remains a candidate.
- Using `pipetrain mcp` from cloud sessions and Codex: a documented path that downloads the release with a SHA-256 check and registers the server, no hosted service and no token stored on a server.
- Package detection for Maven and Gradle.
- Other forges.
- Optional encryption for local storage.

## Not planned

- Replacing Git. pipetrain works with Git and GitHub, not instead of them.
- Writing to a repo without an explicit flag.

## How to influence this

Open an issue describing the workflow you need. "My setup is not supported" issues are the most useful ones: say how your repos relate and what the planner got wrong.
