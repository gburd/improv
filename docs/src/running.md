# Running Improv

This page is the operator's quick reference: build, run each front end, run
the tests, check coverage, and the security knobs. The [getting-started
guide](./getting-started.md) walks through modeling itself.

## Install a release

From 0.12, each GitHub Release also carries packages (x86_64 Linux,
except the Windows installers and the formula). Every Linux artifact (the tarball, the packages,
pg_improv and the DuckDB extension) is built on EL8 (manylinux_2_28) and
needs glibc 2.28 or newer, except pg_improv for PostgreSQL 19, which is
built on EL9 and needs 2.34; `improv` also needs GCC 8's libstdc++ or newer
(`libstdc++.so.6`). Each release installs and runs the packages on
Debian 12 and 13, Ubuntu 22.04 and 24.04, Rocky Linux 8 and 9, AlmaLinux
10 and Fedora, and pg_improv under PGDG's PostgreSQL on Debian 12, Ubuntu
22.04 and Rocky Linux 8 and 9. Each package declares its floor, so `apt`
and `dnf` refuse an older system rather than install a binary that will
not start. (0.12.0's own Linux artifacts need glibc 2.39, and pg_improv
2.35.)

| Package | Install |
| --- | --- |
| `improv_X.Y.Z-1_amd64.deb`, `improv-X.Y.Z-1.x86_64.rpm` | `sudo apt install ./improv_*.deb` or `sudo dnf install ./improv-*.rpm`: the four binaries in `/usr/bin`, man pages, bash/zsh/fish completions. They recommend the X11 and OpenGL libraries `improv-gui` needs; on a server, `apt install --no-install-recommends` or `dnf install --setopt=install_weak_deps=False` leaves those out |
| `postgresql-N-improv_X.Y.Z-1_amd64.deb` | pg_improv for PostgreSQL N (15–19) from apt.postgresql.org, in its paths |
| `postgresqlN-improv-X.Y.Z-1.x86_64.rpm` | the same for yum.postgresql.org's `postgresqlN-server` (`/usr/pgsql-N`) |
| `improv-X.Y.Z-x64.msi`, `improv-X.Y.Z-arm64.msi` | the Windows installer, for x64 and Arm PCs; see [Windows](#windows) |
| `improv.rb` | a Homebrew formula for macOS (arm64 and Intel). Homebrew installs only from a tap: `brew tap-new --no-git local/improv`, `cp improv.rb "$(brew --repository local/improv)/Formula/"`, `brew install local/improv/improv` |
| `ghcr.io/gburd/improv:X.Y.Z` | the server and CLI in a container (see [The HTTP server](./server.md#deployment)) |

pg_improv is also on [PGXN](https://pgxn.org/dist/pg_improv/), and the
DuckDB extension in the community repository (`INSTALL improv FROM
community`).

### Windows

Download `improv-X.Y.Z-x64.msi` for an Intel or AMD PC, or
`improv-X.Y.Z-arm64.msi` for an Arm PC (Snapdragon and other Windows on
Arm machines), and open it. The arm64 build is native, not emulated. Both
need Windows 10 or 11, 64-bit.

The installer is not signed yet, so Microsoft Defender SmartScreen may say
"Windows protected your PC". Before you go past it, check the download
(see [Verifying a release](#verifying-a-release); PowerShell has
`Get-FileHash` for the SHA-256), then click **More info**, then **Run
anyway**.

It installs for the current user only, so it asks for no administrator
password:

- the four programs in `%LOCALAPPDATA%\Programs\Improv\bin`, and the README,
  the two licences and the changelog one folder up;
- **Improv** in the Start menu, which opens the GUI (`improv-gui.exe`) in
  your Documents folder;
- that `bin` folder on your PATH, so a terminal opened after the install
  runs `improv`, `improv-tui` and `improv-server` by name.

It shows no licence to accept: Improv is MIT or Apache-2.0, which ask
nothing of a user, and both are installed as files. It claims no file
types.

A newer installer upgrades the installed version in place; an older one
refuses to install over a newer one. To uninstall, use Settings, Apps,
Installed apps, Improv, or `msiexec /x improv-X.Y.Z-x64.msi`. Uninstalling
removes the programs, the shortcut and the PATH entry, and leaves your
models alone. For a script, `msiexec /i improv-X.Y.Z-x64.msi /qn` installs
without a window, and `/l*v install.log` writes a log.

The `.zip` beside the installer holds the same programs, plus the man
pages and shell completions, for running without installing.

## Build

```sh
# Nix (recommended): toolchain + GUI runtime libs + dev tools
nix develop
cargo build --workspace --release

# Or plain Debian/Ubuntu (what the EC2 dev box used):
sudo apt-get install -y build-essential pkg-config libssl-dev libsqlite3-dev \
  libxkbcommon-x11-0 libgl1 libegl1 libgl1-mesa-dri libxcursor1 libxi6 python3 bubblewrap
curl -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain 1.97.0   # MSRV; any newer stable works
cargo build --workspace --release
```

The binaries land in `target/release/`: `improv` (CLI), `improv-tui`,
`improv-gui` and `improv-server`.

## Verifying a release

Each GitHub Release carries, besides the archives:

| File | What |
| --- | --- |
| `SHA256SUMS` | The SHA-256 of every other file in the release. |
| `SHA256SUMS.sigstore.json` | A [cosign](https://docs.sigstore.dev/) keyless signature of `SHA256SUMS`: the certificate names the release workflow and the tag, and the signing is logged in Rekor, the public transparency log. |
| `<binary>-vX.Y.Z-<target>.cdx.json` | A CycloneDX SBOM per binary (`improv`, `improv-tui`, `improv-server`, `improv-gui`) and target, from `cargo cyclonedx`. |
| `pg_improv-X.Y.Z-pgN-x86_64-linux.cdx.json`, `improv-X.Y.Z-duckdb-linux_amd64.cdx.json` | The extensions' SBOMs. |
| `*.deb`, `*.rpm`, `*.msi`, `improv.rb` | The packages above: the `.deb`/`.rpm` repackage the Linux tarball and each `.msi` a Windows zip (same binaries, same SBOMs), and they are in `SHA256SUMS`; the formula is made from `SHA256SUMS` and pins the macOS tarballs by their hash. |

Check the signature on the sums, then the files against the sums (cosign
2.4.2 or later):

```sh
tag=v1.0.0
cosign verify-blob SHA256SUMS --bundle SHA256SUMS.sigstore.json \
  --certificate-identity "https://github.com/gburd/improv/.github/workflows/release.yml@refs/tags/$tag" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
sha256sum --ignore-missing -c SHA256SUMS    # macOS: shasum -a 256 --ignore-missing -c SHA256SUMS
```

`Verified OK` means GitHub Actions signed these sums while running
`release.yml` for that tag in `gburd/improv`; `--ignore-missing` checks only
the files you downloaded. Without cosign, `sha256sum -c` still catches a
corrupt download, but not a substituted one.

On Windows, cosign has a Windows build (`cosign-windows-amd64.exe` or
`cosign-windows-arm64.exe` from its releases) that takes the same
arguments, in PowerShell with a backtick for each line break. Then compare
the installer's SHA-256 with its line in `SHA256SUMS`:

```powershell
$msi = "improv-1.0.0-x64.msi"
$want = (Select-String -SimpleMatch "  $msi" SHA256SUMS).Line.Split(" ")[0]
(Get-FileHash -Algorithm SHA256 $msi).Hash -eq $want    # True
```

## A model to play with

```sh
IMPROV=target/release/improv bash docs/demo/sample-model.sh sample.db   # Time × Product × Region
target/release/improv list sample.db
```

Or build one by hand:

```sh
I=target/release/improv
$I init m.db
$I add-category m.db 1 Time;    $I add-item m.db 10 1 Q1; $I add-item m.db 11 1 Q2
$I add-category m.db 2 Product; $I add-item m.db 20 2 Widget
$I add-measure m.db 100 Price number input Time Product
$I add-measure m.db 101 Quantity number input Time Product
$I add-derived m.db 102 Revenue "Price * Quantity"
$I set m.db 100 10 --at Time=Q1 Product=Widget   # or --at Time=Q1,Product=Widget
$I set m.db 101 5  --at Time=Q1 --at Product=Widget
$I eval m.db 102
$I save-view m.db 1 "Revenue by quarter" 102 --rows Time --cols Product
```

## Run each front end

| Front end | Command | Notes |
| --- | --- | --- |
| CLI | `improv --help` | Scriptable; `improv help <command>` for one command, and see the [man pages](#man-pages-and-shell-completions). |
| TUI | `improv-tui m.db` | Arrows move, `e`/Enter edit a cell (typing replaces the old value; `e` on a derived measure edits its formula), a digit starts an edit, Shift+arrows select a range (Sum in the status line), `p` pivot, `[ ]` page, `S` save a view (named), `v` cycle views, `V` rename or delete one, `f`/`F` filter, `Tab` measure, `c` add a category and items, `n` an input measure, `r`/`D` rename/delete one, `=` define a measure or LAMBDA, `#` set the number format, `w` save (each change already autosaves), `R` revert to saved, `u`/Ctrl+R undo/redo, `?`/F1 keys and function help, Tab completes names in a formula, `q` quit. |
| GUI | `improv-gui m.db` | NeXTSTEP-style workspace: application menu top-left, worksheet windows, model browser. Double-click or Enter edits a cell; right-click a tile to move or filter it; type `Name = formula` on the formula list's last line. Run inside `nix develop` on NixOS so the GL/X11 libraries are found. |
| Streaming | `producer \| improv stream m.db Revenue` | Edits in on stdin, changed cells out on stdout; saved about once a second, and when it ends (end of input or Ctrl-C). |
| Server | `IMPROV_API_TOKEN=secret improv-server m.db` | JSON API on `127.0.0.1:3000`; see [The HTTP Server](./server.md). |
| A server's model | `IMPROV_API_TOKEN=secret improv-gui https://host`, or `improv-tui https://host` | The GUI and the TUI as clients of `improv-server`, as the token's user: what its policies hide is absent, the server computes. `?sslrootcert=FILE` for a private CA; `http://` only to this machine. See [the desktop GUI](./gui-tour.md#a-model-on-a-server). |
| Web GUI | `crates/gui_web/build.sh --release web`, then `improv-server m.db --static web` | The GUI in a browser at `http://127.0.0.1:3000/`; needs the wasm32 target and wasm-bindgen-cli. See [The Web GUI](./web-gui.md). |
| COSMIC GUI | `cd crates/gui_cosmic && cargo run --locked --release -- m.db` | A preview, built from its own workspace (not in the release archives). See [The COSMIC Desktop GUI](./cosmic-gui.md). |
| Postgres | `CREATE EXTENSION pg_improv` | Models over your tables; see [Improv in Postgres](./postgres.md). |

[Ways to Use Improv](./ways.md) explains when to pick which.

Example server calls:

```sh
curl -s -H 'Authorization: Bearer secret' localhost:3000/measures
curl -s -H 'Authorization: Bearer secret' -X POST localhost:3000/measures/102/eval \
  -H 'content-type: application/json' -d '{"edits":[]}'
```

## Man pages and shell completions

Every command has a man page in `docs/man/`. The release archive lays them
out as `man/man1`, `man/man5` and `man/man7`, so with its `man/` on
`MANPATH`, `man -k improv` lists them all:

| Page | What |
| --- | --- |
| `improv(1)` | the CLI: every command, formulas in brief, examples, environment |
| `improv-<command>(1)` | one page per command, git-style: `improv-init`, `improv-add-category`, `improv-add-item`, `improv-add-measure`, `improv-add-derived`, `improv-define`, `improv-register-ext`, `improv-refresh-ext`, `improv-set`, `improv-list`, `improv-save-view`, `improv-format`, `improv-show`, `improv-eval`, `improv-scenario`, `improv-export`, `improv-import-sql`, `improv-refresh-sql`, `improv-refresh-all`, `improv-serve-refresh`, `improv-export-sql`, `improv-import-csv`, `improv-export-csv`, `improv-stream`, `improv-policy` |
| `improv-gui(1)`, `improv-tui(1)`, `improv-server(1)` | the desktop, terminal and HTTP front ends |
| `improv-cosmic(1)` | the COSMIC desktop front end (only in `docs/man/`: the archives do not carry the program) |
| `improv-files(5)` | the model file, the CSV import format, the DuckDB model text |
| `improv-formulas(7)` | the formula language, in brief |
| `improv-functions(7)` | every built-in function |
| `pg_improv(7)` | the Postgres extension's SQL API and settings |

```sh
man -l docs/man/improv-import-csv.1               # from a checkout
MANPATH=improv-v1.0.0-x86_64-unknown-linux-gnu/man: man improv-import-csv
```

The `(1)` pages and `improv-functions(7)` are generated from the argument
parsers and the function registry; the hand-written parts of the `(1)` pages
are in `crates/cli/man/`. `UPDATE_DOCS=1 cargo test -p improv_cli`
regenerates them, and the test fails when they are stale or `groff -man -ww`
complains. The other pages are written by hand.

Shell completions for all four binaries are in `docs/completions/` (and the
archive's `completions/`), generated the same way:

```sh
source docs/completions/improv.bash                                  # bash
fpath=(docs/completions $fpath); autoload -Uz compinit; compinit     # zsh
cp docs/completions/*.fish ~/.config/fish/completions/              # fish
```

## Open a Postgres-hosted model

Every front end also accepts a Postgres URL naming a model instead of a file:

```sh
improv list      'postgres://me:pw@127.0.0.1/sales?model=plan'
improv-tui       'postgres://me:pw@127.0.0.1/sales?model=plan'
improv-gui       'postgres://me:pw@127.0.0.1/sales?model=plan'
improv-server    'postgres://me:pw@127.0.0.1/sales?model=plan'
```

`?model=` is required; the other parameters go to libpq as usual. The model
lives in the `improv.*` catalog (created on first open when the `pg_improv`
extension isn't installed). Input measures bound to a table
(`improv.binding`) are read from it, and their edited cells are written back
to that table with `UPDATE`/`INSERT` (values only, no DDL). Unbound cells go
to `improv.cell`. As with a file store, a save fails with "reload and retry"
when another writer changed the model after you loaded it.

To a host off this machine, Improv uses TLS and verifies the server's
certificate. `sslmode` and `sslrootcert` go in the URL's query (or the
keyword/value string, for a data source):

```sh
improv list 'postgres://me@db.example.com/sales?model=plan'                    # TLS, the system's CAs
improv list 'postgres://me@db.example.com/sales?model=plan&sslrootcert=/etc/improv/ca.pem'
```

| `sslmode` | Unix socket | loopback | another host |
| --- | --- | --- | --- |
| `disable` | cleartext | cleartext | cleartext |
| `prefer` (the default) | cleartext | cleartext | TLS, certificate and name checked |
| `require`, `verify-full` | cleartext | TLS, certificate and name checked | TLS, certificate and name checked |
| `verify-ca` (needs `sslrootcert`) | cleartext | TLS, certificate checked, not the name | TLS, certificate checked, not the name |

- **`require` checks the certificate.** libpq's `require` encrypts and
  checks nothing; Improv's behaves as `verify-full`. Use `verify-ca` with
  `sslrootcert` for a certificate that does not name the host.
- **`prefer` never falls back to cleartext off the host.** A server without
  TLS is refused before the user name, database or password is sent. Only
  an explicit `sslmode=disable` sends them in cleartext.
- **`sslrootcert=FILE`** trusts only the CAs in that PEM file. Without it
  (or with `sslrootcert=system`), the operating system's CAs.
- With a password, SCRAM binds the login to the TLS channel when the
  server offers it (`channel_binding=prefer`; `channel_binding=require`
  refuses a server that does not).
- `allow` is not accepted, nor client certificates (`sslcert`, `sslkey`)
  yet.

## Security defaults (and how to relax them)

Everything stored in a model is treated as untrusted: a shared model can
carry code or SQL.

| Behavior | Default | Override |
| --- | --- | --- |
| External functions run sandboxed (bubblewrap: read-only `/usr`, no `$HOME`, no network, cleared env, rlimits; only `/tmp` and `/dev/shm` writable, 64 MiB each with bubblewrap 0.7 or later) | always, regardless of the model's `pure` flag | `IMPROV_EXTFN_TRUSTED=1` (host decides, never the model) |
| No bubblewrap installed | **refuse** to run external functions | `IMPROV_EXTFN_ALLOW_UNSANDBOXED=1` (rlimits only; not on macOS, which refuses one of the ceilings, so there use `IMPROV_EXTFN_TRUSTED=1`) |
| Server's refresh scheduler | **off** | `IMPROV_SCHEDULER=1` plus `IMPROV_EXTFN_ALLOW=<file>` listing `sha256(name\0body)` digests |
| Server with no token on a non-loopback address | **refuses to start** | `IMPROV_ALLOW_OPEN=1` |
| Server with no token, addressed by a name other than `localhost` | **403** ([DNS rebinding](./server.md#without-tokens)) | a token, or `--tls-cert` |
| Server with tokens on a non-loopback address, without `--tls-cert` | **refuses to start** (tokens would cross the network in cleartext) | `IMPROV_ALLOW_PLAIN=1` |
| Read-only API tokens | none | `IMPROV_API_TOKENS_RO=a,b` |
| Server limits | 1 MiB body, 30 s request, 64 in flight, 10 s header read, 10k edits per `/eval` | `IMPROV_HEADER_TIMEOUT_MS` |
| SQL refresh queries | single `SELECT`/`WITH` only, run read-only; DuckDB external access off | none |
| Postgres transport | TLS, certificate verified, to any host off this machine | `sslmode=disable` in the connection string to accept cleartext to a remote host |
| CSV export of text starting `= + - @ \t \r` | prefixed with `'` (formula-injection safe) | `ExportSpec { neutralize_formulas: false }` (API) |
| Two processes saving one store | the second save is refused with "reload and retry" (no clobbering) | none |

## Environment

| Variable | Effect |
| --- | --- |
| `IMPROV_ENGINE_WORKERS=n` | Threads (timely workers, 1–64) one batch evaluation uses: `improv eval`, the server's reads of a derived measure, DuckDB's `improv()`, pg_improv's trigger and commit modes. Default: one per 10,000 input cells, at most 8 and the cores (in Postgres also at most `max_parallel_workers_per_gather` + 1). Results are the same on any count. Interactive editing (GUI, TUI, `improv stream`, the sync worker) always uses one, except that a FIXPOINT's step over at least 20,000 rows (a PageRank's edges) reduces on this many threads (default as above, by rows). |

## Tests

```sh
cargo test --workspace                          # over 1,600 tests
cargo test --workspace --release -- --ignored   # stress: 5M cells verified; the 10M case needs ~7 GB
```

Live Postgres tests run when `IMPROV_TEST_PG` is set, e.g.

```sh
IMPROV_TEST_PG="host=127.0.0.1 user=improv password=improv dbname=improv_test" \
  cargo test -p improv_storage_sql -p improv_storage_pg -p improv_store
```

The sandbox tests need `python3` and `bubblewrap`; without them they skip
(and say so) rather than fail.

## Coverage (≥ 90% functions and branches per crate)

```sh
rustup toolchain install nightly -c llvm-tools-preview
cargo install cargo-llvm-cov
scripts/coverage.sh            # prints a per-crate table; exits 1 below 90%
scripts/coverage.sh --html     # also writes target/coverage-html/html/index.html
```

Inline `#[cfg(test)]` modules are excluded from the denominator (via the
`coverage_nightly` cfg cargo-llvm-cov sets), so the percentages measure
library code. CI runs the same gate (`coverage` job).

## Full quality gate

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --workspace
ci/deny.sh                      # cargo-deny over all five lockfiles
typos
RUSTDOCFLAGS=-Dwarnings cargo doc --workspace --no-deps
scripts/gui-shot-check.sh       # GUI screenshot vs golden (needs Xvfb, ImageMagick, xdotool)
scripts/coverage.sh             # coverage gate (nightly)
(cd crates/pg_improv && cargo fmt --check \
  && cargo clippy --features pg17 --all-targets -- -D warnings \
  && cargo pgrx test pg17 && ./tests/logical.sh)   # the extension
ci/pg_improv.sh 17                 # all of pg_improv's CI job (as root, in a Debian container)
ci/duckdb_improv.sh ~/duckdb-cli   # the DuckDB extension, under both DuckDB CLIs
```
