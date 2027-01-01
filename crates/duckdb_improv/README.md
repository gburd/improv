# `improv` — the DuckDB extension

Improv's formula language and multidimensional models inside DuckDB. The
logic lives in `crates/duckdb_model` (`improv_duckdb_model`, tested in the
root workspace); this crate is the thin C-API shell, the same split as
`pg_model` / `pg_improv`.

```sql
LOAD improv;
SELECT improv_calc('ROUND(PMT(rate/12, n, -pv), 2)',
                   json_object('rate', 0.06, 'n', 360, 'pv', 200000));   -- 1199.1
SELECT * FROM improv('sales', '
  category Time = year
  category Product = product
  input Price = price max
  input Quantity = qty sum
  Revenue = Price * Quantity
  Share = Revenue / SUM(Revenue OVER Product)
  Growth = Revenue - PREV(Revenue, Time, 1, 0)');
```

The user guide is `docs/src/duckdb.md` (*Using Improv → DuckDB*).

The extension is stateless and single-user: it stores nothing and applies
no access policies (it reads what the DuckDB connection reads). A model
kept in a DuckDB file and edited live under Cedar policies is a different
thing: `crates/storage_duckdb`, served by `improv-server` on a
`duckdb:FILE?model=NAME` target (the guide's "DuckDB-hosted models").

## SQL API

| Function | Returns | |
|---|---|---|
| `improv_calc(formula VARCHAR [, inputs VARCHAR])` | `DOUBLE` | A scalar formula. Booleans are 1/0, dates their spreadsheet serial; text and error values are NULL. |
| `improv_calc_text(formula [, inputs])` | `VARCHAR` | The same, any type as text; errors as their code (`#DIV/0!`). |
| `improv_functions([query := VARCHAR])` | table | `name, category, signature, returns, description, aliases`; with `query`, the functions `functions::search` finds, best match first. |
| `improv(source VARCHAR, model VARCHAR)` | table | `measure`, one `VARCHAR` column per category (declaration order), `value DOUBLE`, `value_text VARCHAR`. One row per derived cell. |

- **inputs** is a JSON object (`json_object(...)` or a literal). A key is an
  input name; its JSON type is the input's type (number, boolean, string).
  JSON `null` is a missing input: a result that depends on it is NULL. A
  NULL `formula` or `inputs` gives NULL. A formula that does not parse or type-check,
  or bad JSON, fails the query.
- Compiled formulas are cached (1024 entries, shared by all threads), keyed
  by formula text and the inputs' names and types.
- **source** is a table or view name, or a query (`SELECT`, `WITH`, `FROM`,
  `VALUES`, or parenthesized). It is read at bind time through one of the
  extension's own connections (a pool per database, cloned from the loading
  connection in the entrypoint, `IMPROV_DUCKDB_POOL`, default one per core,
  2 to 8), in one transaction, with the caller's settings that change what
  a query returns (`SESSION_SETTINGS` in `src/lib.rs`: the schema, the time
  zone, ...). It therefore sees committed data, not the calling
  transaction's uncommitted changes, and not the caller's variables. Nor can
  it read the caller's `TEMP` tables and views (they belong to one
  connection), so a source that uses one is an error: `describe` in
  `src/lib.rs` puts a `TEMP` view that cannot be read under each such name on
  the extension's connection, and DuckDB's own binder then decides whether the
  source uses it. The C API looks a `TEMP` name up but cannot list them, so the
  names come from the source text and from a listing of all tables, views and
  macros, which needs every attached database to answer. Materialize into a regular
  table first. The pool keeps the database open until the process ends (the
  C API gives an extension a connection only at `LOAD`, and no word when the
  database is closed); with `IMPROV_DUCKDB_POOL=0` there is no pool, the
  database closes as usual, and `improv(...)` is an error.
- **Do not close the pool late.** Two ways to let go of it were tried for
  0.15.2 and dropped. Closing it once only the pool's own connections are left
  happens after the user's close, and a client that opens the file again
  without waiting then has two instances of it. With the close delayed in a
  test, ADBC in a Python process left a corrupt file on both DuckDB versions;
  a C program that closed an older instance late crashed on v1.5.6 and left a
  corrupt file on v2.0.0. Python's `connect()` waits, but the extension cannot
  know that nothing else in the process opens the file. A `CHECKPOINT` from a
  C exit handler crashed the DuckDB CLI on every exit, on both versions: parts
  of DuckDB are gone by then.
- **model**: one item per line; blank lines and `#` / `--` comments skipped.

  ```text
  category <Name> = <column>
  input    <Name> = <column> [sum|avg|min|max|count|count_distinct]
  <Name> = <formula>
  ```

  Every input ranges over every category. A category's items are its
  column's distinct non-NULL values, in the column's own order (numbers
  numerically, dates chronologically), which `PREV`/`NEXT` follow. Without
  an aggregation, two rows on one coordinate are an error. A row with a
  NULL category value is skipped; a NULL input value is no cell. Inputs may
  be numeric (any integer, decimal or float type), `BOOLEAN` or `VARCHAR`;
  `count` and `count_distinct` read any type. A column name with spaces is `"double quoted"`.
  Errors name the line: `improv: model line 3: definition: parse error …`.

## Building

```sh
git submodule update --init crates/duckdb_improv/extension-ci-tools
cd crates/duckdb_improv
make configure        # venv with duckdb==1.5.6 + the SQLLogicTest runner
make release          # build/release/improv.duckdb_extension
make test_release     # test/sql/improv.test
DUCKDB=/path/to/duckdb bash test/smoke.sh                  # standalone CLI
python3 test/concurrency.py build/release/improv.duckdb_extension
DUCKDB=... IMPROV=target/debug/improv bash test/compare_cli.sh  # vs `improv eval`
```

`make release` at the repo root does the same and copies the binary to
`build/release/extension/improv/`, where the registry CI looks. The crate is
its own Cargo workspace (listed in the root's `exclude`): the root's
`storage_sql` links duckdb with `bundled`, and cargo would unify that with
this crate's `loadable-extension` duckdb.

Load an unsigned local build with `duckdb -unsigned` (or
`SET allow_unsigned_extensions = true`), then `LOAD '/path/improv.duckdb_extension'`.

## Pins (and why they differ from mentat's)

| Pin | Value | Where |
|---|---|---|
| duckdb-rs | `~1.10506.1` (DuckDB v1.5.6) | `Cargo.toml` |
| C API | **stable** (`USE_UNSTABLE_C_API` unset), floor `TARGET_DUCKDB_VERSION=v1.5.6` | `Makefile` |
| extension-ci-tools | `v2.0-cyanoptera` (8f59772) | submodule; `.github/workflows/duckdb.yml` |
| Tested DuckDB | v1.5.6 and v2.0.0 (d54cbbe3), each as the release CLI and the Python package | CI `test-duckdb`, `duckdb.yml` |

mentat's DuckDB extension uses the **unstable** C API: its footer says
`C_STRUCT_UNSTABLE` + `v1.5.6`, and DuckDB loads such a binary only into
exactly v1.5.6. That was right while the registry built against v1.5.6. It
no longer does:

- **The registry builds against v2.0 now.** Since duckdb/community-extensions
  PR #3079 (merged 2026-10-15), `.github/workflows/build.yml` builds and
  deploys every merged descriptor against DuckDB 2.0 with
  `ci_tools_version: v2.0-cyanoptera`: first v2.0.0-alpha46057 (b15358c3),
  and since 2026-10-20 the v2.0.0 release (`duckdb_version: v2.0.0`,
  `duckdb_commit: d54cbbe3…`). `repo.variegata` / `repo.andium` refs build
  for v1.5.6 / v1.4.5 only on their own workflows.
- **Evidence it deploys to the 2.0 path:** extensions such as finetype and
  duck_hunt have artifacts under
  `community-extensions.duckdb.org/v2.0.0/linux_amd64/` dated after
  2026-10-20 (and under `v2.0.0-alpha46057/` from 2026-10-16), while their
  `v1.5.6/` artifacts are from September.
- **Its test step tested with DuckDB 1.5.6 until 2.0.0 shipped.** The
  registry's test venv runs `pip install duckdb`, the latest stable on PyPI:
  1.5.6 until 2026-10-21, so an unstable-API v1.5.6 binary passed the
  registry's CI (mentat #3072 did) and was then published where DuckDB 2.0
  users install from. We checked: DuckDB 2.0 refuses mentat's v1.5.6
  binary ("built specifically for DuckDB version 'v1.5.6'"). Since then
  the latest is 2.0.0, so the registry's tests no longer cover v1.5.6:
  ours do.
- **The stable C API is forward compatible.** A `C_STRUCT` binary records a
  C API *floor*. DuckDB loads it when the floor is ≤ its own and hands it
  the v1 function-pointer struct. finetype's stable-API binary (floor
  v1.2.0) loads into both v1.5.6 and 2.0. In v2.0.0's (and
  v2.0.0-alpha46057's) `duckdb_extension.h` the `duckdb_ext_api_v1`
  struct is v1.5.6's 546
  entries with identical signatures in the same order, plus 2 appended
  (`duckdb_create_timestamp_tz_ns`, `duckdb_get_timestamp_tz_ns`), 548 in
  all. duckdb-rs 1.10506's struct has the same 546. A v1.5.6-floor binary
  is therefore valid against 2.0's struct.
- **Nothing we use is unstable-only.** `vscalar` and `vtab` (scalar and table
  functions, bind/init parameters, named parameters, data chunks) are all
  in the stable struct; the extension builds and runs with the stable ABI.
- **Proof, kept tested:** one `make release` artifact passes `test/smoke.sh`
  and `test/sql/improv.test` under the DuckDB v1.5.6 CLI and Python package
  *and* the v2.0.0 CLI and Python package. CI's
  `test-duckdb` job and `.github/workflows/duckdb.yml` run both.

**Why not duckdb-rs 1.20000 (DuckDB 2.0) yet.** It builds unchanged, and
its binary passes every test under v1.5.6 and 2.0. But its
`duckdb_ext_api_v1` struct has 548 entries: DuckDB 2.0 appended
`duckdb_create_timestamp_tz_ns` and `duckdb_get_timestamp_tz_ns` to the
v1 struct inside the v1.5.6 band (`DUCKDB_API_VERSION_AT_LEAST(1, 5, 6)`)
without raising the v1 API version, which is still v1.5.6. duckdb-rs's
`duckdb_rs_extension_api_init` reads all 548 pointers from the struct the
host hands it, and v1.5.6 hands over its 546-entry struct, so loading
into v1.5.6 reads 16 bytes past the end of the host's struct. That is
undefined behaviour even though neither function is ever called, and
it breaks the floor rule below. Revisit when the floor moves past
v1.5.6, or when duckdb-rs gates those two entries by the version the
host reports.

Consequences: a DuckDB patch release does **not** need an improv release.
What can still break it is DuckDB dropping or renumbering the v1 C API
(there is a `duckdb_extension_v2.h`). If 2.0 final does that, the smoke test
against 2.0 fails first; then bump duckdb-rs to its 2.0 line. To raise the
floor, bump duckdb-rs and `TARGET_DUCKDB_VERSION` together: the floor must
never be lower than the struct duckdb-rs was generated from. Do not set
`USE_UNSTABLE_C_API=1` here without reading this section again.

## Registry

`community-extensions/description.yml` is the descriptor. The first
registration is a manual PR adding it as `extensions/improv/description.yml`
to duckdb/community-extensions with `repo.ref` set to a commit that
`.github/workflows/duckdb.yml` qualified on every platform. After that, each
release tag's `duckdb-registry-pr` job (`release.yml`) opens the version
bump PR from the fork `gburd/community-extensions`; a DuckDB maintainer
merges it. `excluded_platforms` drops musl, mingw and wasm (untried).
