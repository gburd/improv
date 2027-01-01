# Storage & Persistence

`improv_storage_mentat` persists a `Model` to an embedded, SQLite-backed
[Mentat](https://codeberg.org/gregburd/mentat) store — a Datomic-style datom
database. Categories, items, measures, and input cells are stored as
first-class entities, so the model is **queryable**, not an opaque blob.

`ModelStore::open(path)` opens (or creates) a store; pass `""` for an in-memory
database. Opening transacts the schema (a no-op after the first time).
`save_model` writes the model; `load_model` rebuilds it by querying.

Front ends do not use `ModelStore` directly. They open
`improv_store::Store`, which can also open a model kept in Postgres (see
[The Postgres store](#the-postgres-store)).

## The datom schema

The schema is defined as an EDN transaction in
`improv_storage_mentat::schema::SCHEMA_EDN`. It declares these attributes.

### Category

| Attribute | Value type | Cardinality | Notes |
|-----------|------------|-------------|-------|
| `:category/id` | `long` | one | `unique/identity`, indexed |
| `:category/name` | `string` | one | |

### Item

| Attribute | Value type | Cardinality | Notes |
|-----------|------------|-------------|-------|
| `:item/id` | `long` | one | `unique/identity`, indexed |
| `:item/name` | `string` | one | |
| `:item/category` | `ref` | one | reference to a category entity |

### Measure

| Attribute | Value type | Cardinality | Notes |
|-----------|------------|-------------|-------|
| `:measure/id` | `long` | one | `unique/identity`, indexed |
| `:measure/name` | `string` | one | |
| `:measure/value-type` | `string` | one | the declared value type |
| `:measure/categories` | `ref` | **many** | the measure's tensor dimensions (a set) |
| `:measure/category-order` | `string` | one | JSON array of category ids: the order of the set above. Coordinates and SQL/CSV columns depend on it. Absent in older stores, which load sorted by id. |
| `:measure/kind` | `string` | one | `"input"` or `"derived"` |
| `:measure/description` | `string` | one | optional |
| `:measure/formula` | `string` | one | JSON-serialized `Formula`, on derived measures |
| `:measure/sql-source` | `string` | one | JSON `SqlSource` (query, dimension columns, value column, refresh policy), on SQL-backed measures |
| `:measure/format` | `string` | one | JSON `NumberFormat` (`{"decimals":2,"grouping":true}`): how its numbers are shown. Absent for the General form, and in older stores, which load as General. |

### Cell (an input value)

| Attribute | Value type | Cardinality | Notes |
|-----------|------------|-------------|-------|
| `:cell/key` | `string` | one | `unique/identity`, indexed — synthetic `measure::coord` key |
| `:cell/measure` | `ref` | one | reference to the owning measure |
| `:cell/coord` | `string` | one | JSON-serialized `Coordinate` |
| `:cell/value-number` | `double` | one | present for numeric cells |
| `:cell/value-boolean` | `boolean` | one | present for boolean cells |
| `:cell/value-text` | `string` | one | present for text cells |

### View (a saved pivot layout)

| Attribute | Value type | Cardinality | Notes |
|-----------|------------|-------------|-------|
| `:view/id` | `long` | one | `unique/identity`, indexed |
| `:view/json` | `string` | one | the whole view, as JSON |

### Meta (one entity per store)

Maps with no natural per-entity shape are stored as JSON on a singleton.

| Attribute | Value type | Cardinality | Notes |
|-----------|------------|-------------|-------|
| `:meta/singleton` | `long` | one | `unique/identity`, indexed; always the same value |
| `:meta/external-fns` | `string` | one | JSON: external function definitions |
| `:meta/external-calls` | `string` | one | JSON: `CALL(...)` measures and their arguments |
| `:meta/scenarios` | `string` | one | JSON: scenarios |

## How a model maps to datoms

- **Native attributes.** Ids, names, kinds, and value types map straight to
  native datom value types (`long`, `string`, `boolean`, `double`, `ref`).
- **Formulas and coordinates are JSON.** A `Formula` AST and a `Coordinate` are
  serialized with serde to JSON strings and stored in `:measure/formula` and
  `:cell/coord`. This is why a derived measure's formula survives a round trip
  even though the datom layer has no notion of an expression tree. Views, the
  SQL source of a measure, and the meta maps are JSON too.
- **Category order.** `:measure/categories` is a set, so the store loses its
  order. `:measure/category-order` keeps it, and the load follows it. A ref the
  list does not name is stale and is left out.
- **Typed cell values.** A cell writes exactly one of the three typed value
  attributes, chosen by the value's type:

  | Value | Attribute |
  |-------|-----------|
  | `Number`, `Enum` | `:cell/value-number` |
  | `Boolean` | `:cell/value-boolean` |
  | `Text`, `DateTime` (RFC 3339 text) | `:cell/value-text` |

  An `Error` value cannot be saved as an input; the save fails with
  `Integrity`.
- **Cell identity.** Each cell is keyed by a synthetic string
  `"<measure-id>::<coord-json>"` on `:cell/key`, which is `unique/identity`.
  Re-saving the same measure+coordinate updates the cell in place.

## Save

`save_model` is **one SQLite transaction**. It calls
`Store::begin_transaction` once, makes several `transact` calls inside it, and
calls `commit` once at the end. Later steps can use lookup-refs (for example
`:item/category`, `:measure/categories`, `:cell/measure`) to entities that
earlier steps wrote but have not committed yet. If any step fails, the
transaction is dropped without a commit and nothing is written.

`save_changes(model, cells, structure)` is the incremental save, with the
same transaction and conflict check. It writes only the named `cells`, each
read by an index seek on its `:cell/key` and then upserted, or retracted if
the model no longer holds it. With `structure` it also runs steps 1–3 and
5–6, and it retracts a dropped measure's cells by seeking on their
`:cell/measure`. It never runs the pass over every stored cell (step 4 below)
unless more than 4,096 cells are named, where one pass is cheaper. The caller
names everything it changed. `save_cells` is `save_changes` without
`structure`. On a 1M-cell store one cell saves in 4–8 ms, against about 8 s
for `save_model`.

`open` transacts the schema only when an attribute is missing. Re-transacting
an installed schema writes nothing, but Mentat still scans the log for
metadata changes: 0.2 s per open of a 1M-cell store.

The steps run in this order:

| Step | What is transacted |
|------|--------------------|
| 1 | categories |
| 2 | items |
| 3 | measures, then the attributes and category refs they lost |
| 4 | cell retractions |
| 5 | cells |
| 6 | views |
| 7 | meta (only if the model has external functions, external calls, or scenarios) |

Each step is split into `transact` calls of at most
`MAX_DATOMS_PER_TRANSACT` (2000) datoms. Mentat aborts the process (a hard
`assert!`, not an error) on a transact carrying 5461 or more datoms for one
attribute queue. The chunks share the one transaction, so the save is still
all-or-nothing.

A single entity cannot be split. A measure carries one `:measure/categories`
datom per category, so a measure with more than **5460** categories is refused
up front with `StoreError::Integrity`, before anything is written.

### Cells are diffed

Before writing cells, the save reads every stored cell and compares:

- a cell whose stored value is unchanged is skipped (no datoms);
- a cell whose value changed is re-asserted;
- a value left under another type's attribute (the cell held text and now
  holds a number, say) is retracted;
- a stored cell the model no longer has is retracted whole.

After a save, the store's cells are exactly `model.inputs`.

### What the model dropped is retracted

A save that writes the structure also removes what the model no longer has:

- a category, an item, a measure (with its cells) or a view that is gone is
  retracted whole;
- a measure that is still there loses the attributes its model lost: the
  number format, the description, the SQL source, and each
  `:measure/categories` ref it no longer ranges over.

Until 0.15.1 only the format was. A measure taken off a category came back
with both sets of categories, so its cells no longer matched it, and a
cleared description or SQL source came back too. Such a file loads with the
categories the measure was last saved with (`:measure/category-order` lists
them all), and its next structural save removes the stale refs. Two things
in it cannot be told from real ones. A measure that left every category
kept its old order, so it loads with its old categories: define it again. A
description or SQL source that came back has to be cleared once more.

### Optimistic concurrency

`load_model` records the store's high-water transaction, read live from
SQLite by `TX_HIGH_WATER_SQL`. It is the newest transaction in the log that
changed anything other than `:db/txInstant`, so the schema transact every
`open` performs does not count as a write.

`save_model` re-reads the high-water inside its transaction. If another writer
has committed since this handle loaded (or last saved), the save returns
`StoreError::Conflict` and writes nothing. A handle that never loaded saves
unconditionally. `loaded_tx` and `set_loaded_tx` carry the token between
handles, for callers that open the store fresh for each save.

To recover from a conflict, read the model again. `reload_model` does that;
it is the same as `load_model`. The GUI's **File ▸ Revert to Saved** and the
TUI's `R` key do the same thing: they open the store, load the model with a
fresh token, and rebuild the engine. The conflicting edit is lost; the other
writer's changes are picked up.

## Load

`load_model` runs Datalog queries, all in one read transaction (so it never
sees half of another program's save), and rebuilds the `Model`:

- categories, then items (each relinked to its category, which lists them by
  id: the order `PREV`, `LAST` and `NPV` walk);
- measures: one query for the required fields, then per measure one query each
  for the formula (derived measures only), description, categories, category
  order, number format, and SQL source. A format this release cannot read
  (one a later release wrote) loads as General;
- cells: **one query per typed value attribute** (three in all), each
  returning `(measure id, coord, value)` rows. The value is decoded by the
  owning measure's declared type. If an old store holds a cell under more than
  one attribute, the attribute matching the declared type wins;
- views and the meta singleton.

`load_partial(measure_ids)` loads the same structure, views and meta, but only
the cells of `measure_ids` and their dependency closure (every measure reached
through a derived formula or an external call's arguments). The filter is in
the query. The handle remembers that closure, and its next save retracts
only the closure's missing cells, so a partial model saves safely: cells of
measures it never loaded stay as they are. A full load lifts the limit again.

## Cells that hold no value of their type

No store keeps a `NaN` or an infinity. Every save goes through
`improv_store::Store`, which refuses one in a cell or a scenario it would
write, naming it, and writes nothing. Until 0.15.1 one could be stored as
null (JSON has no other way to write it), after which the model did not
load. What such a model holds is read as follows:

- a scenario override: left out;
- a cell (null in `improv.cell`, `nan` or `inf` in a DuckDB file, or `NaN`,
  `Infinity` or a `numeric` past the range of a double in a bound column of a
  Postgres table): the error value
  `#NUM!`, so that formulas over it show the error too. Saves of other cells
  leave it alone; give it a number or clear it to be rid of it.

In a Postgres model, an unbound cell whose value is of another type than its
measure (improv-server before 0.15.1 took a number for a true/false or a date
measure) loads in the same way, as `#VALUE!`. A bound column of another type
than its measure is still an `Integrity` error: there it is the binding that is
wrong, not one cell.

## Importing rows

The CSV and SQL imports (`import-csv`, `import-sql`, the CSV forms of the GUI,
the TUI and the Android app, and every `refresh-sql`) share one rule,
`improv_data_source::Importer`:

- Each row is one cell. A second row for the same items is an error that
  names the row and the items: total such rows first (`SELECT product,
  sum(amount) … GROUP BY product`). So is a value that is not a finite
  number, such as `nan`.
- A new measure needs an id and a name that nothing else has. A measure,
  category or LAMBDA under that name, or another measure under that id, is
  an error, and so is a category id given with another name than its own.
- Importing again under the same id **and** name replaces the measure: every
  old cell goes, including those of rows no longer in the source, and the
  measure ranges over the categories the new import names. Its number format
  stays, and so does its description, unless that is the `imported from …`
  line an import wrote.
- A measure computed by a formula is never replaced by an import.
- An import that fails changes nothing.

## Exporting rows

`export-csv` writes a measure's cells, computed ones included, once all of
them are known: an export that fails leaves an existing file as it was.
`export-sql` writes an input measure's numeric cells in one transaction. It
creates the table, or fills an existing empty one with the same columns; it
refuses a table that has rows, and a measure computed by a formula.

## The Postgres store

`improv_store::Store` is the one store type the GUI, TUI, CLI and server use.
`Store::open(target)` looks at the target:

| Target | Backend |
|--------|---------|
| starts with `postgres://` or `postgresql://` | `improv_storage_pg::PgModelStore` |
| starts with `duckdb:` (`duckdb:FILE?model=NAME`) | `improv_storage_duckdb::DuckModelStore` ([below](#the-duckdb-store); `improv_store`'s `duckdb` feature, which the CLI and improv-server turn on) |
| anything else (a path; `""` for in-memory) | `improv_storage_mentat::ModelStore` |

Every backend has the same methods: `load_model`, `load_partial`,
`save_model`, `save_changes`, `save_cells`, `reload_model`, `tx_high_water`,
`loaded_tx`, `set_loaded_tx`. A conflict from either backend becomes
`improv_store::StoreError::Conflict`.

SQL can change a bound table without moving `tx_high_water`, so a program that
keeps the model in memory also calls `listen`. It returns a `Listener`, a
second connection whose `wait` says when the model changed. pg_improv 0.15+
notifies it. On a plain catalog with a bound measure it looks for itself:
each look hashes the bound columns in the database, so it costs a scan of each
bound table. `looks_at` says when the next one is due, for a program that
wants to put it off while nobody asks. `listen` returns `None` for every other
model; `has_bindings` says after `tx_high_water` when to ask again.

`Store::save_changes(model, &ChangeSet)` is the incremental save every front
end uses for edits. A `ChangeSet` lists the cells (measure, coordinate) that
were set or cleared, and whether anything else changed (`structure`). The
front ends say what they edited. `ChangeSet::between(old, new)` computes the
set from two models in memory, for callers that hold the model as it was. A
handle with no save token (it has loaded or saved nothing) falls back to
`save_model`. `take_save_token` and `adopt_save_token` carry the token from
one handle to the next without copying the Postgres snapshot.

A Postgres target names one model: `postgres://me@db/sales?model=plan`.
`split_model_url` removes the `model` parameter and passes the rest to the
driver. `?model=` is required; without it `open` fails. The name is
percent-decoded (`?model=My%20Plan` is the model `My Plan`), but a model that
already has the name exactly as the URL spells it comes first: until 0.15.1
names were not decoded.

`Store::open` creates a model that does not exist yet. `Store::open_existing`
does not: it returns `None` for a missing file or an unknown `?model=` name,
and an error for a file that is not a model, and writes nothing in any of
these cases.

### The catalog

The model is stored normalized in the `improv` schema. The DDL is
`CATALOG_SQL` in `crates/storage_pg/src/lib.rs`:

| Table | Holds |
|-------|-------|
| `improv.model` | one row per model: `name` (unique), `sync_mode` (`logical`, `trigger`, `commit`, `manual`), `slot_name` |
| `improv.category` | categories, keyed by `(model_id, id)` |
| `improv.item` | items, with `category_id` |
| `improv.measure` | `name`, `value_type`, `kind`, `formula`, `description`, `categories bigint[]`, `format jsonb` (the number format; NULL is General) |
| `improv.binding` | a measure bound to a fact table: `rel`, `value_col`, `dim_cols` (category name → column), optional `agg` (`sum`, `avg`, `min`, `max`, `count`, `count_distinct`) |
| `improv.cell` | unbound input cells: `coord jsonb`, `value jsonb` |
| `improv.view` | saved views, `layout jsonb` |
| `improv.meta` | one `blob jsonb` per model: external functions, external calls, scenarios, SQL sources |
| `improv.model_version` | one `tx` counter per model: the conflict token |

`CATALOG_SQL` also creates the unique index `item_name_uniq` on
`(model_id, category_id, name)` and the function `improv.mint_items`, which
assigns ids to item names it has not seen. The pg_improv extension uses the
same function.

`open` creates the catalog, under an advisory lock, when
`improv.mint_items` does not exist. When the pg_improv extension is installed
the function exists, so the client runs no DDL and the extension owns the
tables. The extension's catalog is the same plus `improv.category_binding`,
which records the column that supplies a bound category.

`improv.measure.format` came with pg_improv 0.12.0. `open` adds it to a
plain catalog that lacks it (`CATALOG_SQL` runs again), but it leaves an
older extension's catalog alone: there every measure loads as General, and
a save of a model with a number format fails, naming the update to run
(`ALTER EXTENSION pg_improv UPDATE`).

Formulas are written as JSON of the `Formula` AST. On load, a formula that is
not JSON is parsed as formula text (`Target = expr`), which is what the
extension's `improv.define` writes. Cell values are JSON scalars; dates are
RFC 3339 strings.

### Bound and unbound cells

A measure with a `binding` row lives in its fact table. Load runs
`SELECT dims…, value FROM rel` (with `GROUP BY` when the binding has an
`agg`). Dimension values map to items by name; names with no item are minted
by `improv.mint_items`. A row with a NULL value is no cell; a row with a NULL
dimension is ignored. The connection runs with `TimeZone = UTC` and
`DateStyle = ISO`, as pg_improv's worker does, so a `date` is midnight UTC of
that day for every client. Two rows on one coordinate of an unaggregated binding
are an `Integrity` error. Cells of unbound measures come from `improv.cell`.

Load reads in one `REPEATABLE READ`, read-only transaction. Item minting runs
after it closes, read-committed, so it sees items other clients minted. The
handle keeps a snapshot of what it loaded.

### Save

`save_model` is one transaction. It locks the model's `model_version` row and
returns `Conflict` if `tx` moved since this handle loaded. Then it writes the
**diff against the snapshot**:

- rows the snapshot held but the model dropped are deleted first, so their
  names are free; rows another client added survive;
- categories, measures and views are upserted;
- items that changed are deleted and inserted again. An item under an id or a
  name that another client's load minted meanwhile is a `Conflict`: minting
  does not move `tx`, so only the row itself shows it;
- renaming an item whose name a bound table still holds is refused
  (`Integrity`): change the column, then reload. Otherwise the next load
  would mint the old name again and give it every cell;
- bound cells that were added, changed or removed are written to the fact
  table with a guarded `UPDATE … WHERE <dims> AND value IS NOT DISTINCT FROM
  <loaded value>`. The guard compares numbers as a load reads them, as
  doubles, because a `numeric` or a `bigint` can hold more digits than were
  loaded. A removed cell sets the value column to NULL and keeps the
  row. An added cell with no row is `INSERT`ed. If a guard matches no row, or
  several, SQL changed that cell since the load, and the save fails with
  `Conflict`. A value its column does not take (`2.5` in an `int`) fails the
  save with `Refused`, which names the cell. The save never runs DDL and never
  deletes a fact-table row;
- a deleted measure takes its `improv.binding` row with it; its fact table
  keeps every value (until 0.15.1 the row stayed and the model could not
  be opened again; a load now ignores such a row and the next structural
  save removes it);
- an aggregated measure is read-only: a save that changes one of its cells
  fails with `Integrity`;
- `save_changes(model, cells, structure)` writes only the named cells and,
  with `structure`, the catalog rows, and updates the snapshot in place. It
  never walks every cell or rebuilds the snapshot. On a 1M-cell model one
  cell saves in 2–11 ms and a structural change in 40 ms, against 1.6–1.9 s
  for `save_model`;
- unbound cells that changed are upserted into `improv.cell`, and removed
  ones are deleted;
- the meta blob is replaced, and `model_version.tx` is incremented.

A handle with no snapshot (it never loaded) writes the whole model unchecked
and deletes rows the model lacks. As with the Mentat store, a partial model
from `load_partial` saves safely through the handle that loaded it, since the
diff only touches what it loaded.

`Store::save_token` carries both the version and the snapshot to a later
handle, for callers that reopen the store per save.

### Transport

`improv_storage_pg::tls` is the transport of every Improv connection to
Postgres, the model store's and `improv_storage_sql`'s alike. To any host
that is not `localhost`, a loopback address or a Unix socket it uses TLS
(rustls), with the server's certificate verified against `sslrootcert=FILE`
or the operating system's CAs, unless the URL says `sslmode=disable`.
`prefer`, the default, does not fall back to cleartext there. `require`
behaves as `verify-full`; `verify-ca` needs `sslrootcert`. The table and the
details are in [Running Improv](./running.md#open-a-postgres-hosted-model).

A connect error that is not from the database is reported without the
connection string, so a password in the URL is not echoed. A TLS error
names the certificate problem (an unknown CA, the names it is valid for, an
expiry).

For the extension itself (binding tables, result tables, sync modes) see
[Improv in Postgres (pg_improv)](./postgres.md).

## The DuckDB store

`improv_storage_duckdb::DuckModelStore` keeps models in a DuckDB file, in
an `improv` schema shaped like the Postgres catalog. One file holds any
number of models: `duckdb:/srv/plans.duckdb?model=plan` names the model
`plan` in that file. `?model=` is required, and no other parameter is
accepted. `open` creates a missing file, its catalog and a model the file
lacks; `open_existing` creates none of them. The name is percent-decoded as
in a Postgres URL.

The catalog is `CATALOG_SQL` in `crates/storage_duckdb/src/lib.rs`:

| Table | Holds |
|-------|-------|
| `improv.catalog` | the catalog's version (1); a file at a newer one is refused, not misread |
| `improv.model` | one row per model: `id`, `name` (unique) |
| `improv.model_version` | one `tx` counter per model: the conflict token and the high-water mark |
| `improv.category`, `improv.item` | as in Postgres |
| `improv.measure` | `name`, `value_type`, `kind`, `formula` (JSON of the `Formula`), `description`, `categories BIGINT[]` (in the measure's order), `format` (JSON of the `NumberFormat`; NULL is General) |
| `improv.cell` | input cells: `coord` (`{"<category id>": <item id>}`) and exactly one of `value_number` (numbers and enums), `value_boolean`, `value_text` (text, and datetimes as RFC 3339) |
| `improv.view`, `improv.lambda` | JSON of each `View` and `NamedLambda` |
| `improv.meta` | one `blob` per model: external functions, external calls, scenarios, SQL sources |
| `improv.policy` | the access policies: `version`, `text` (NULL when cleared), `groups` |

There are no bindings: every cell is an `improv.cell` row. The cell table
has no primary key, since DuckDB's index made rewriting a million cells 30
times slower (24 s against 0.8 s); the store deletes a cell's row before it
writes one.

**Saves.** Every save is one transaction that first moves the model's
`tx` on. A handle whose loaded `tx` is no longer current gets `Conflict`,
and so does the second of two saves that race (DuckDB fails the second
write of the version row). `save_changes` deletes and appends only the
named cells, and with `structure` replaces the model's catalog rows and
deletes the cells of dropped measures. `save_model` rewrites every cell of
the measures the handle loaded: all of them after `load_model`, the
closure after `load_partial`. `save_policies` moves both the policies'
version and `tx` on, so the server's change feed tells clients to reload.
On a 1M-cell model (release build, x86_64 Linux): `improv import-csv` of
the million rows takes 2.2 s and makes a 12 MB file, a load 1.1 s, one
cell's `save_changes` 14 ms, a structural one 20 ms, and `save_model`
1.1 s.

**One writer.** DuckDB lets one process open a file for writing, and two
DuckDB instances on one file inside a process would corrupt it. So the
handles of a process share one instance per file (by its canonical path),
closed when the last handle goes. A second process is refused with the
holder's name: `plans.duckdb is open in another program (improv-server
(PID 4242) by user me). DuckDB lets one program at a time open a file for
writing: while improv-server serves this model, change it through the
server, or stop the server first`. The instance runs with DuckDB's
external access and extension autoloading off: the store runs no SQL from
the model.

The file is DuckDB 2.0's format (the bundled DuckDB the workspace links).
A DuckDB 1.x CLI cannot open it.
