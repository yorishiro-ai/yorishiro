# Git workflow

`develop` is the mainline and GitHub default branch.

## Branching

- **Never push directly to develop.** All changes go through a PR.
- Branch naming: `feat/<name>`, `fix/<name>`, `docs/<name>`, `refactor/<name>`
- **Before creating a PR branch:**
  1. `git fetch origin develop`
  2. `git checkout develop && git pull origin develop`
  3. `git checkout -b <branch-name>`

Work in the main checkout and switch branches there.
Do not use `git worktree`: each worktree builds its own `target` directory from scratch, which costs tens of gigabytes and a full rebuild of this crate.

## Before pushing

Run `make check-all` for CE changes.
Run `make check-all-ee` when changing EE or shared APIs that EE consumes.
Confirm the relevant backend suites pass before pushing.

## Before merging

1. Verify that all CI checks pass on the latest commit.
2. If behind develop, rebase first: `git fetch origin develop && git rebase origin/develop`

## CI

Install `gh-wait` with `gh extension install k1LoW/gh-wait` and use it instead of `gh run watch`, `gh pr checks --watch`, or a polling loop.
After pushing, identify the workflow run whose `headSha` matches the pushed commit and register one completion rule:

```bash
gh wait workflow <run-id> --repo yorishiro-ai/yorishiro --completed
```

The command returns after it registers a background rule, without waiting for CI.
Do other independent work or yield until a completion event arrives, without repeated status checks, duplicate rules, or repeated waiting replies.
After completion, inspect `gh run view <run-id>` and check the logs for any failures.

Other rules use the same form: `gh wait pr <number> --ci-completed`, `--ci-failed --open`, `--approved --open`, `--merged --open`, or `--commented --open --until closed` for continuous notification.
Manage them with `gh wait list`, `gh wait delete <id>` and `gh wait delete --all`.
The default polling interval is `1min` for pull requests and workflows, and `--interval` overrides it.

## Merge strategy

Prefer a merge commit to keep measurements and CI evidence in `develop`'s history.
Squash a single mechanical change, such as a dependency bump or a CI action update.

## Versioning

- The root `Cargo.toml` package version is the source of truth.
- 0.x: minor bump = breaking change, patch bump = compatible addition/fix.
- Every release tag, prerelease or production, uses `YYYYMMDD-N` (e.g. `20260830-1`); the sequence is shared. Prerelease asset filenames carry the tag, production ones carry `X.Y.Z`.
- The `Release (prerelease)` workflow takes only a `dry_run` boolean.
- `Release (production)` takes the new `X.Y.Z`, which must be greater than the one in `Cargo.toml`, and pushes the verified version bump and the `YYYYMMDD-N` tag together.
- Prereleases leave `Cargo.toml` unchanged; `yorishiro version` reports both the SemVer version and the release tag.
- Do not hand-edit the version or create the tag locally.
