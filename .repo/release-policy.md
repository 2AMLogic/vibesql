# Release policy — VibeSQL

Procedural release steps bound to `/repo:release` seams. This file is loaded and
validated by `/repo:release` **Phase 0** (see `.claude/commands/repo/release.md`,
"Extension points — per-project release policy"). Every section below **augments**
the corresponding phase's default action — nothing here replaces a built-in step.

Advisory release context (version-bearing files, semver categories,
`scripts/version.sh` notes) lives in `.loom/context/topics/release.md`, which is
injected as conversation context; this file is only for steps that must *run* at
a named phase boundary.

## seam: pre-flight

CI gating policy — not every workflow is release-blocking:

- **Blocking** when failing on main: `ci-main.yml`, `ci-extended.yml` → fix first.
- **NOT blocking** (note them, but ask the operator before letting them stop a
  release): `fuzz.yml`, `miri.yml`. Long runs and intermittent reds are normal.

## seam: pre-changelog-style

VibeSQL does NOT use Keep-a-Changelog's "Added/Changed/Fixed/Removed" grouping.
Draft the CHANGELOG entry in VibeSQL's themed-section convention instead:

- `## [X.Y.Z] - YYYY-MM-DD` header with today's date.
- **Theme paragraph** immediately after the header — 1-3 sentences naming the
  release theme and headline numbers ("N commits since X.Y.(Z-1)", pass-rate
  milestones, etc.).
- **Top-level sections by THEME**, not by Added/Changed/Fixed: `### Performance`,
  `### SQL Compatibility`, `### MVCC`, `### Storage`, `### Parser`,
  `### Optimizer`, `### Bug Fixes`, `### Infrastructure`, `### Documentation`.
- **Sub-sections** for major initiatives: `#### Phase N: <Name>`.
- Reference issues/PRs with `(#NNNN)` format. Feature name in bold, then short
  description.
- For a release with 100+ commits, expect a 100+-line entry. That's normal —
  read `head -200 CHANGELOG.md` to anchor on style (see `[0.1.4]`).

## seam: pre-push

Before pushing the tag, prompt the operator literally with the irreversibility
warning:

> Pushing tag `v<X.Y.Z>` will trigger automatic publishes to **crates.io**
> (workspace crates) and **PyPI** (`vibesql` Python package), and build the
> Linux binaries into a **draft** GitHub Release. The registry publishes are
> **irreversible** — crates.io and PyPI do not allow re-publishing the same
> version. Push? (y/N)

Do NOT proceed without an explicit "yes".

If branch protection on `main` blocks the direct push:

1. Push the bump commit to a feature branch: `git push origin HEAD:chore/release-v<X.Y.Z>`
2. Open a PR, get it merged.
3. After merge, check out the new `main` HEAD and re-tag if the commit SHA
   changed (`git tag -d v<X.Y.Z>` then `git tag -a v<X.Y.Z>`).
4. Push the tag from main: `git push origin v<X.Y.Z>`.

## seam: post-push

After pushing the tag, THREE release workflows fire from `push: tags: ['v*']`:

- `.github/workflows/release-crates.yml` → publishes workspace crates to crates.io
- `.github/workflows/release-pypi.yml` → builds wheels (Linux/macOS/Windows) and
  publishes `vibesql` to PyPI
- `.github/workflows/release-binaries.yml` → builds, smoke-tests and checksums
  the `vibesql` + `vibesql-server` Linux binaries (x86_64 and aarch64), checks
  the MSRV, then attaches the archives and `SHA256SUMS` to the tag's GitHub
  Release, creating it as a **draft** if it does not exist yet. It never
  publishes the release or edits its notes.

  **Approval gate (operator ruling, 2026-12-08):** unlike the registry
  publishes, which run in the protected `crates` / `pypi` environments
  (#6857), the binaries publish job deliberately has **no** protected
  environment. Its only effect is uploading to a *draft* release, which is
  not public. The operator approves the binaries by publishing that draft in
  the `pre-github-release` step below; that step is the gate. Do not publish
  the draft without the operator's go-ahead, and do not add an `environment:`
  to the job unless this ruling is revisited.

Poll ALL THREE workflows for completion before continuing to `pre-github-release`:

```bash
for wf in release-crates.yml release-pypi.yml release-binaries.yml; do
  gh run list --workflow "$wf" --branch "v$NEW_VERSION" --limit 1 \
    --json workflowName,status,conclusion
done
```

Optional: `gh run watch <run-id>` for live progress. Time out after 45 minutes
(the binary builds are the slowest) and ask the operator. If any workflow fails,
stop and triage — do NOT publish the GitHub Release on top of a partial publish.
A failed `release-binaries.yml` attaches nothing (its publish job only runs once
every build, smoke test and the MSRV check pass); fix and rerun it, or
dispatch it on the tag with `-f dry_run=false`.

## seam: pre-github-release

Do NOT publish the GitHub Release until all three workflows from `post-push`
report `success`. By then `release-binaries.yml` has created the release as a
**draft** with the binary assets attached, so this step EDITS and publishes that
draft rather than creating a new release (a second `gh release create` would
make a duplicate release for the same tag). Compose the release notes from the
just-promoted CHANGELOG block:

```bash
NEW_VERSION=<X.Y.Z>
notes=$(awk '/^## \['"$NEW_VERSION"'\]/{flag=1; next} /^## \[/{flag=0} flag' CHANGELOG.md)

# The draft must carry exactly these three assets before it is published.
gh release view "v$NEW_VERSION" --json isDraft,assets \
  --jq '"draft=\(.isDraft)", (.assets[].name)'
#   draft=true
#   SHA256SUMS
#   vibesql-v<X.Y.Z>-aarch64-unknown-linux-gnu.tar.gz
#   vibesql-v<X.Y.Z>-x86_64-unknown-linux-gnu.tar.gz

gh release edit "v$NEW_VERSION" \
  --title "v$NEW_VERSION" \
  --notes "$notes" \
  --draft=false
```

If no release exists at all (e.g. the operator agreed to ship without binaries
after a `release-binaries.yml` failure), fall back to
`gh release create "v$NEW_VERSION" --title "v$NEW_VERSION" --notes "$notes"`
and attach the binaries later by dispatching
`gh workflow run release-binaries.yml --ref "v$NEW_VERSION" -f dry_run=false`.

Neither registry workflow creates the GitHub Release (`release-crates.yml` only
verifies the tag matches `Cargo.toml`'s version and publishes). The GitHub
Release is the canonical human-facing announcement and is published here. Its
assets are the prebuilt Linux binaries for `x86_64-unknown-linux-gnu` and
`aarch64-unknown-linux-gnu` (one `vibesql-v<X.Y.Z>-<target>.tar.gz` per target,
each containing `vibesql` and `vibesql-server`) plus a `SHA256SUMS` manifest;
see `docs/deployment/BINARIES.md`. crates.io and PyPI remain the library
distribution.

## seam: post-summary

Append these VibeSQL-specific follow-ups to the operator hand-off:

- `make website` + commit the updated web-demo data so the live demo reflects
  the new release.
- `wrangler deploy` from main to push the website (Cloudflare).
- Open any tracking issue for follow-up cleanup found during CHANGELOG drafting.
