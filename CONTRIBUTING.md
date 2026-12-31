# Contributing to Improv

Thanks for your interest. This document is the short version; `AGENTS.md` and
`.agent/AGENT_STEERING.md` (+ `.agent/steering/`) carry the full engineering
conventions.

## Before you commit

Every commit keeps the tree green. Run the full gate locally:

```sh
# The workspace. gui_cosmic, pg_improv and duckdb_improv are workspaces of
# their own, with a script each under ci/.
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --workspace          # or: cargo nextest run --workspace
ci/deny.sh                      # cargo-deny over all five lockfiles
typos
RUSTDOCFLAGS=-Dwarnings cargo doc --workspace --no-deps
mdbook build docs               # the guide (mdbook, mdbook-mermaid, mdbook-linkcheck)
```

The Postgres extension, from `crates/pg_improv` (needs `cargo-pgrx` 0.19.4 and
Postgres 17):

```sh
cargo fmt --check && cargo clippy --features pg17 --all-targets -- -D warnings
cargo pgrx test pg17
cargo pgrx install --release && ./tests/logical.sh && ./tests/scale.sh
ROWS=2500000 BATCHES=1000 ./tests/scale.sh   # the full-size acceptance run
SOAK_HOURS=72 ./tests/soak.sh                # the J4 soak (a short check: SOAK_HOURS=0.25 CHECK_MIN=2 EVENT_MIN=1)
```

A warning is a failure (`RUSTFLAGS=-Dwarnings` in CI).

## Commits

- **Author:** `Greg Burd <greg@burd.me>` (repo default).
- **Signed:** all commits are signed (SSH signing). Do not disable it.
- **Conventional Commits:** `type(scope): summary`
  (`feat`, `fix`, `docs`, `test`, `refactor`, `chore`, `ci`, `build`, `perf`).
  Scope is the crate, e.g. `feat(engine): aggregate over multiple categories`.
- One logical change per commit. Formatting-only changes are their own commit.
- Push to `origin` (Codeberg; mirrors to GitHub). Don't rewrite pushed `main`.

## Tests

New non-trivial logic ships with a test. We use, as appropriate: unit tests
(`#[cfg(test)]`), integration tests (`tests/`), property tests (`proptest`),
deterministic oracles (the Time×Product revenue model), fuzz targets
(`cargo fuzz`, `/fuzz`), and `--ignored` stress tests.

For GUI changes, run `scripts/gui-shot.sh` from the dev shell. It captures the
GUI on a headless Xvfb with a fixed demo model and writes
`target/gui-shot/gui.png` and `compare.png` (beside the NeXT reference) for
visual review. Missing X tools come from `nix shell`. See `--help`.

### pg_improv's upgrade test

`crates/pg_improv/tests/upgrade.sh` updates a database from every released
version (the `v*` tags that ship pg_improv) to the tree's, on the major of
`PG_CONFIG`. `ci/pg_improv.sh` runs it on each major. It builds each old
release once into `PGI_OLD_CACHE` (default `~/.cache/pgi-old/<version>/<major>`:
the `.so`, `.control` and `.sql` files; CI keeps it in `actions/cache`), so a
cold cache costs about a minute per release and a warm run about 7 s each.
A release adds its update script to `sql/`; the test fails if a released
version has no chain of scripts to the new one.

### The scale gate

`.github/workflows/scale-gate.yml` runs weekly, or by hand (`gh workflow run
scale-gate.yml -R gburd/improv`), and fails when a scale probe is more than
25% slower than `docs/reviews/bench/baseline.json`. Times are taken relative
to a reference probe from the same run, so runner speed cancels out (the
workflow's comment explains how). A failure on `main` opens an issue, or
adds a comment to the open one; the weekly cargo-deny run (`deny.yml`)
does the same. After a change that is meant to move a
probe, refresh the baseline on one machine:

```sh
cargo build --release -p improv_cli
cargo test --release -p improv_engine --test probe --test stress --no-run
for i in 1 2 3 4 5; do
  PG_BIN=<bindir with pg_improv> docs/reviews/bench/scale-gate.py run --out r$i.json
done
docs/reviews/bench/scale-gate.py baseline r*.json
```

## Coverage

Every crate must keep **>= 90% of functions and >= 90% of branches**
covered, measured on library code: inline `#[cfg(test)]` modules carry
`#[cfg_attr(coverage_nightly, coverage(off))]`, so the percentages are not
inflated (or deflated) by test code. Thin real-terminal/`main` shells are
excluded the same way, each with a comment saying why. Run the gate locally:

```sh
rustup toolchain install nightly -c llvm-tools-preview && cargo install cargo-llvm-cov
scripts/coverage.sh          # per-crate table; exits 1 below 90%
scripts/coverage.sh --html   # + target/coverage-html/html/index.html
```

Set `IMPROV_TEST_PG` to include the live Postgres tests, and install
`python3` + `bubblewrap` for the sandboxed external-function tests (they
skip, not fail, without them). CI runs the same gate.

The live TLS tests (storage_pg) also need `IMPROV_TEST_PG_TLS`: a
keyword/value DSN to a Postgres with `ssl=on`, whose certificate names its
`host` and `pg.improv.test`, with `sslrootcert=` naming the CA, e.g.
`host=localhost user=improv password=improv dbname=improv_test
sslrootcert=/tmp/pg-tls/ca.pem`. The coverage job's "Postgres with ssl=on"
step makes the CA and certificate with `openssl` and turns `ssl` on in its
service; run the same commands for a local server.

## GUI screenshot golden

CI's `gui-shot` job runs `scripts/gui-shot-check.sh`: it renders the demo
model headless (Xvfb, Mesa llvmpipe) at 1400×900 and fails when more than
200 pixels differ from `docs/reviews/golden/gui-1400x900.png` by over 2%
(`magick compare -metric AE -fuzz 2%`). The capture and a highlighted
`diff.png` are uploaded as the `gui-shot` artifact.

A deliberate visual change refreshes the golden in the same commit. Render
it on Debian 13 (trixie), the distro of CI's `rust:1.97-trixie` container,
so Mesa and ImageMagick match:

```sh
scripts/gui-shot-check.sh --update   # writes the golden
scripts/gui-shot-check.sh            # 0 pixels differ
```

Look at the new golden before committing it.

The COSMIC GUI has its own: CI's `cosmic-shot` job runs
`scripts/cosmic-shot-check.sh`, which renders the same demo model in
`improv-cosmic` under Xvfb (the window captures itself, with an empty
`XDG_CONFIG_HOME` so libcosmic's default dark theme is used) and fails
above 200 pixels off `docs/reviews/golden/cosmic-1200x800.png`. A change
to its look refreshes the golden with `scripts/cosmic-shot-check.sh
--update`, made in the `rust:1.97-trixie` container as for `gui-shot`.

## The web GUI in a browser

`scripts/web-e2e.sh` builds the web GUI (`crates/gui_web`), `improv` and
`improv-server`, and drives two browser sessions in headless Chromium:
an edit in one must reach the other within a second, a server restart
must be caught up, and a pivot, a located formula error, undo and a page
item are checked. It then compares the first frame with
`docs/reviews/golden/web-1280x713.png`, the same way (`--update` writes
it). It needs the `wasm32-unknown-unknown` target, `wasm-bindgen-cli`
at `Cargo.lock`'s version, Chromium (`CHROMIUM=…`) and python3 with
`websocket-client`. The golden was taken with nixpkgs' Chromium 156;
CI's `web-e2e` job uses Debian's, which draws it identically, compares
the golden too, and uploads the screenshots.

## Docs

If you change a public API, the CLI surface, the formula/CNL grammar, the
Mentat schema or the `pg_improv` SQL API, update the rustdoc, the guide page
under `docs/src/`, the man pages under `docs/man/` (the `(1)` pages are
generated: edit `crates/cli/src/args.rs` or `crates/cli/man/`, then
`UPDATE_DOCS=1 cargo test -p improv_cli`), and `CHANGELOG.md` in the
same change. Stale docs are treated as defects.

The README's movies are reproducible: `docs/demo/tui-demo.sh` and
`docs/demo/pg-demo.sh` record the terminal ones (asciinema-style casts
rendered with `agg`), and `docs/demo/gui-movie.sh` records the GUI on a
headless X server. Re-record them when the UI they show changes.

The guide and API docs publish from `main`: GitHub Pages through
`.github/workflows/docs.yml`, and Codeberg Pages through
`.forgejo/workflows/pages.yml`, which publishes it with the
`actions/git-pages` action and the job's own token (no secret).

## Releasing

1. Bump the version (`Cargo.toml`'s workspace version,
   `crates/pg_improv/Cargo.toml` and `crates/duckdb_improv/Cargo.toml`),
   run `cargo update -w` in each of the four workspaces (the root,
   `crates/pg_improv`, `crates/duckdb_improv` and `fuzz`; CI builds each
   with `--locked`), add the update script
   `crates/pg_improv/sql/pg_improv--<old>--<new>.sql`, and move the
   CHANGELOG's `[Unreleased]` section under the new version. Bump
   `crates/gui_cosmic` too, and its lockfile.
2. Re-record the COSMIC GUI movie that the README and the COSMIC chapter
   play, from the release candidate: `docs/demo/cosmic-movie.sh`, with
   release builds of `improv_cli` and `crates/gui_cosmic` (`IMPROV_BIN=`,
   `IMPROV_COSMIC=`; see `docs/demo/README.md`). Run it with
   `COSMIC_MOVIE_SHOTS=1`, check each beat's still, then commit
   `docs/src/img/cosmic-demo.{mp4,gif,png}` with the release. When the web
   GUI changed, re-record its movie the same way (`docs/demo/web-movie.sh`,
   `web-demo.*`).
3. Push to `main`, wait for CI, then push a signed annotated tag `vX.Y.Z`.
   Before tagging, dry-run the release on the GitHub mirror:
   `gh workflow run release.yml -R gburd/improv --ref main` builds and
   install-tests everything a tag would and publishes nothing.  A tag
   publishes nothing either until `ci.yml` has passed on its commit
   (`ci/wait-for-ci.sh`, which waits up to 3 hours).  Do not push to `main`
   meanwhile: that cancels the CI run the release waits for.
4. On the GitHub mirror, `release.yml` builds and qualifies the binaries
   and pg_improv packages, builds the Windows installers and install-tests
   them (below), makes the GitHub Release, publishes to
   [PGXN](https://pgxn.org/dist/pg_improv/) (`pgxn.yml`), and drafts the
   postgresql.org news for an X.Y.0 release (`ci/announce.sh`).
5. Check the run succeeded and that https://api.pgxn.org/dist/pg_improv.json
   lists the version (`pgxn.yml` waits for it and fails if it does not).
6. Verify the release as a user would ([Verifying a
   release](docs/src/running.md#verifying-a-release)): download it with
   `gh release download vX.Y.Z -R gburd/improv`, then run `cosign
   verify-blob` on `SHA256SUMS` and `sha256sum -c SHA256SUMS`.

Every Linux artifact is built in the manylinux_2_28 container (AlmaLinux
8), so it needs at most glibc 2.28 and GLIBCXX_3.4.25: RHEL 8 and every
later distribution. The exception is pg_improv for PG 19, which PGDG ships
for EL9 and later only: it is built in manylinux_2_34 and needs glibc 2.34.
The same steps run locally with podman:

```sh
ci/manylinux.sh cargo build --locked --release --target x86_64-unknown-linux-gnu \
  -p improv_cli -p improv_tui -p improv_server -p improv_gui
ci/manylinux.sh ci/pg_improv-dist.sh 17 dist      # pg_improv for PG 17
ci/manylinux.sh make configure release test_release   # the DuckDB extension
ci/glibc-floor.sh 2.28 3.4.25 target/manylinux/x86_64-unknown-linux-gnu/release/improv
ci/packages.sh bin X.Y.Z <staging-dir> pkg        # and `pg` per major; needs nfpm
ci/install-test.sh X.Y.Z pkg                      # every distribution, or name some
```

Windows builds on GitHub's x64 (`windows-latest`) and native Arm
(`windows-11-arm`) runners, each testing the workspace on its own
architecture. After the zip, each builds its installer,
`improv-X.Y.Z-<x64|arm64>.msi`, from the zip's programs and documents with
`ci/windows-msi.ps1` (the WiX Toolset 7.0.1, downloaded pinned by SHA-256;
the source is `packaging/windows/improv.wxs`). The `msi-test` job then
installs it on a clean runner of the same architecture
(`ci/windows-msi-test.ps1`: quietly and per user; the files, the Start
menu shortcut, the PATH from a new shell, `improv --version`, an upgrade
to a build one patch version newer, a refused downgrade, and a clean
uninstall), on dry runs as on tags, and the release waits for it. The
installers are not signed yet (SmartScreen warns). WiX 7 requires
accepting its Open Source Maintenance Fee EULA; the maintainer accepted it
for Improv, which is exempt from the fee, and the script passes
`-acceptEula wix7`. To build and test one on a Windows machine with the
.NET 8 runtime or later, from the unpacked zip:

```powershell
ci/windows-msi.ps1 -Version X.Y.Z -Arch arm64 -Stage improv-vX.Y.Z-aarch64-pc-windows-msvc -Out dist
ci/windows-msi.ps1 -Version X.Y.Z+1 -Arch arm64 -Stage improv-vX.Y.Z-aarch64-pc-windows-msvc -Out newer
ci/windows-msi-test.ps1 -Msi dist/improv-X.Y.Z-arm64.msi -Newer newer/improv-X.Y.Z+1-arm64.msi
```

(`X.Y.Z+1` meaning the patch version plus one.) The test installs for the
user running it, so run it as a user without Improv installed.

The `sboms` job runs `ci/release-sboms.sh` on the built artifacts, which
writes a CycloneDX SBOM per binary and extension (`cargo cyclonedx`). It
refuses an artifact it has no SBOM rule for, so a new release file fails
the release until the script learns about it. The `release` job then runs
`ci/release-attest.sh`, which writes `SHA256SUMS` over everything and
`SHA256SUMS.sigstore.json`, a cosign keyless signature through the job's
GitHub OIDC token (`id-token: write`). The two jobs are apart because
anything that runs in a job with that token can sign as Improv, and
`cargo cyclonedx` is compiled on the spot. Keyless means there is no
signing key or secret to keep, rotate or leak: the certificate names the
workflow and the tag, and Rekor logs the signing publicly. A minisign key
would need a secret in the repository, and users would have to find the
public key somewhere they trust. To try both on locally built archives,
without signing:

```sh
ci/release-sboms.sh vX.Y.Z dist     # needs cargo-cyclonedx 0.5.9
ci/release-attest.sh dist
```

PGXN needs the `PGXN_USERNAME`/`PGXN_PASSWORD` secrets on `gburd/improv`
(PGXN Manager account `gregburd`; PGXN has no API tokens). A tag released
before they were set is published by hand:
`gh workflow run pgxn.yml -R gburd/improv -f tag=vX.Y.Z`.

## License

By contributing you agree your work is dual-licensed under Apache-2.0 OR MIT
(the recipient's choice), matching the project license.

### Licences of dependencies

Improv may link LGPL code unmodified. Any change we make to LGPL code is
published upstream, under that licence, as a PR against that project. GPL
and AGPL code is not allowed; any other copyleft licence needs the
maintainer's decision first. `ci/deny.sh` (cargo-deny over all five
lockfiles) checks the crates' declared licences.
`crates/gui_cosmic/release/license-scan.py` checks the files' own
`SPDX-License-Identifier` headers in the vendored crates, for the root
(CI's `deny` job: `python3 crates/gui_cosmic/release/license-scan.py vendor
. DIR`) and for `crates/gui_cosmic` (`ci/gui_cosmic.sh`). The LGPL files
we link are listed, with their exact licence, in
`crates/gui_cosmic/release/license-allow.txt`. A listed file that differs
from its upstream crate fails the scan unless its line ends
`patched-upstream: <PR URL>`. One file is an exception: libcosmic's
GPL-3.0-only `src/localize.rs` is replaced in release builds, not linked
([pop-os/libcosmic#1500](https://github.com/pop-os/libcosmic/issues/1500);
`crates/gui_cosmic/README.md`, "Release builds").
