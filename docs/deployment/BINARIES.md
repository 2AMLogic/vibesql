# Prebuilt Linux binaries

Every VibeSQL release (from the first tag cut after this workflow landed) ships
prebuilt `vibesql` (CLI) and `vibesql-server` executables for 64-bit Linux on
GitHub Releases, built by
[`.github/workflows/release-binaries.yml`](../../.github/workflows/release-binaries.yml).
Earlier releases (v0.2.0 and before) have no binary assets.

## Release assets

| Asset | Contents |
|---|---|
| `vibesql-v<VERSION>-x86_64-unknown-linux-gnu.tar.gz` | `vibesql`, `vibesql-server`, `LICENSE-APACHE`, `LICENSE-MIT`, `README.md` for x86_64 |
| `vibesql-v<VERSION>-aarch64-unknown-linux-gnu.tar.gz` | the same for arm64 (aarch64) |
| `SHA256SUMS` | SHA-256 of both archives, in `sha256sum` format |

Each archive unpacks into a single `vibesql-v<VERSION>-<target>/` directory.
Archives are built reproducibly from the tagged commit (fixed file order,
owner and mtime), so names and contents are deterministic for a given version.

## Download, verify, install

```bash
VERSION=0.2.1                        # release to install, without the leading "v"
TARGET=x86_64-unknown-linux-gnu      # or aarch64-unknown-linux-gnu
BASE=https://github.com/2AMLogic/vibesql/releases/download/v$VERSION

curl -fsSLO "$BASE/vibesql-v$VERSION-$TARGET.tar.gz"
curl -fsSLO "$BASE/SHA256SUMS"
sha256sum --check --ignore-missing SHA256SUMS   # must print "...: OK"

tar -xzf "vibesql-v$VERSION-$TARGET.tar.gz"
sudo install -m 0755 "vibesql-v$VERSION-$TARGET/vibesql" \
                     "vibesql-v$VERSION-$TARGET/vibesql-server" /usr/local/bin/

vibesql --version
```

Or with the GitHub CLI: `gh release download v$VERSION --repo 2AMLogic/vibesql
--pattern "*$TARGET.tar.gz" --pattern SHA256SUMS`.

Pin a deployment by recording the archive's SHA-256 from `SHA256SUMS` and
checking it on every download. `vibesql-server` reads its configuration from
`./vibesql-server.toml`, `~/.config/vibesql/vibesql-server.toml` or
`/etc/vibesql/vibesql-server.toml`; see [server-config.md](../server-config.md).

## Platform requirements

These are GNU/Linux (glibc) builds, not universally portable Linux binaries:

- **glibc**: built natively on Ubuntu 22.04 (glibc 2.35) runners, so they need a
  distribution whose glibc is at least as new as the highest `GLIBC_*` symbol
  version they reference. The release workflow's build job prints that exact
  floor and the list of shared libraries for each binary in its run summary.
  As first measured (Rust 1.100.1, December 2026) both architectures require
  `GLIBC_2.35`: Ubuntu 22.04+, Debian 12+ and other distributions with glibc
  >= 2.35 are covered; older ones (e.g. RHEL/Rocky 8 or 9, Amazon Linux 2023
  with glibc 2.34) are not. On
  musl-based systems such as Alpine, build from source.
- **Shared libraries**: only the C runtime that ships with every glibc system
  (`libc.so.6`, `libm.so.6`, `libgcc_s.so.1`, and the dynamic loader). TLS,
  SQLite and compression libraries are statically linked.
- **CPU**: x86_64 builds target `x86-64-v2` (SSE4.2/POPCNT; Intel Nehalem /
  AMD Bulldozer, 2009+), per `.cargo/config.toml`. aarch64 builds target the
  generic ARMv8-A baseline.
- Smoke tests run every archive on the matching architecture on Ubuntu 24.04
  (CLI version + queries, file-backed database round trip, server start,
  HTTP query, PostgreSQL port check, and SIGTERM shutdown).

## Building from source: MSRV vs. release compiler

- **MSRV** — `rust-version = "1.95"` in the workspace `Cargo.toml`, inherited by
  every workspace crate. It is the oldest compiler that builds the workspace
  with the committed `Cargo.lock` (`cargo +1.95.0 check --workspace
  --all-targets --locked`); 1.94 fails because the locked `rustyline` uses
  `cfg_select!` (stable since 1.95) and the `sysinfo` dev-dependency declares
  `rust-version = "1.95"`. The release workflow re-checks it on every run (its
  `msrv` job), so a dependency bump that raises the floor fails the release
  instead of silently invalidating the claim; bump `rust-version` when that
  happens.
- **Release compiler** — the binaries on GitHub Releases are built with the
  exact toolchain pinned as `RELEASE_TOOLCHAIN` in `release-binaries.yml`,
  independent of the MSRV. Bump it deliberately.

## How the workflow fits the release

1. Pushing a `v*` tag runs `release-crates.yml`, `release-pypi.yml` and
   `release-binaries.yml` in parallel.
2. `release-binaries.yml` fails before building if the tag is not
   `v<workspace version>`. It builds both targets natively, smoke-tests the
   archives, re-checks the MSRV, and writes `SHA256SUMS`. Any failure stops it
   before the publish job, so no partial set of assets is ever attached.
3. Its `publish` job (the only job with `contents: write`) creates the tag's
   GitHub Release as a **draft** if none exists, and attaches the two archives
   and `SHA256SUMS`. It never edits an existing release's title, notes or draft
   state. On a rerun, an already-attached asset that is byte-identical is
   skipped. One that differs fails the job; delete it with
   `gh release delete-asset` first if replacing it is really intended.
4. `/repo:release` waits for all three workflows, then publishes the draft with
   the CHANGELOG notes (`.repo/release-policy.md`, seam `pre-github-release`).

To re-attach assets to an existing tag (e.g. after deleting a bad asset), run
the workflow on the tag with the dry run turned off:
`gh workflow run release-binaries.yml --ref v<VERSION> -f dry_run=false`.

### Dry run

`gh workflow run release-binaries.yml --ref <branch> -f dry_run=true` (the
default for manual runs) builds, smoke-tests, packages and checksums both
targets. Its output is the `release-binaries-v<VERSION>` workflow artifact
(both archives plus `SHA256SUMS`); no release, tag or registry is touched. A
non-dry manual run on a branch ref fails in the first job. Pull requests that
change `release-binaries.yml` or `scripts/release-binaries-smoke.sh` run the
same dry run automatically.
