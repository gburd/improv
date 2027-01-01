# Ways to Use Improv

Improv is one modeling engine with several front ends. They all work on the
same model: categories, items, measures, formulas, input cells and saved
views. A model built in one opens in every other. Pick the one that fits the
job, and switch when the job changes.

| You want to… | Use | Where the model lives |
| --- | --- | --- |
| explore a model, pivot it, edit numbers, add formulas with a mouse | [the desktop GUI](#the-desktop-gui-improv-gui) | a store file, or Postgres |
| the same in a browser, several people at once | [the web GUI](#the-web-gui) | behind `improv-server` |
| the same as a native COSMIC application (a preview) | [the COSMIC GUI](#the-cosmic-gui-improv-cosmic) | a store file, or Postgres |
| do the same over SSH or in a terminal | [the TUI](#the-terminal-ui-improv-tui) | a store file, or Postgres |
| script a model, build it in CI, diff it, load data in bulk | [the CLI](#the-cli-improv) | a store file, Postgres, or a DuckDB file |
| push a live feed through a model and get the changed results out | [streaming](#streaming-improv-stream) | a store file, or Postgres |
| model data that already lives in Postgres, and read results with SQL | [pg_improv](#in-postgres-pg_improv) | Postgres tables plus the `improv` catalog |
| write a SQL function as a formula | [`LANGUAGE improv`](#sql-functions-language-improv) | the function body |
| run a formula or a model over data in DuckDB, from SQL | [the DuckDB extension](#in-duckdb-the-improv-extension) | nowhere: computed per query |
| serve a model to other programs over HTTP | [the server](#the-http-server-improv-server) | a store file, Postgres, or a DuckDB file |
| keep a model in a DuckDB file, edited live by several people | [the server](#the-http-server-improv-server) over a [DuckDB-hosted model](./duckdb.md#duckdb-hosted-models) | a DuckDB file the server holds |

[What each front end can do](#what-each-front-end-can-do) compares them feature by feature.

## The model, wherever it lives

A model is a store file or lives in a Postgres database; [Concepts: where
data lives](./concepts.md#where-data-lives) says what each holds. Every
front end takes a store file's path. A **Postgres model** is named by a URL
instead:

```text
postgres://user@host/database?model=plan
```

Pass that URL to the CLI, TUI, GUI or server. With `pg_improv` installed,
the GUI's edits to a bound measure update your table's rows. See
[Improv in Postgres](./postgres.md).

A **DuckDB-hosted model** lives in a DuckDB file, named the same way:

```text
duckdb:/srv/plans.duckdb?model=plan
```

The CLI and the server take it. DuckDB lets one program write a file at a
time, so while `improv-server` serves the file it is the only writer, and
everyone edits through it (the web GUI, `/v1`). See
[DuckDB-hosted models](./duckdb.md#duckdb-hosted-models).

Two writers never silently overwrite each other. If someone else saved after
you loaded, your save is refused with a conflict; choose **File ▸ Revert to
Saved** (GUI) or press `R` (TUI) to pick up their changes, then redo yours.
Both notice another program's save without waiting for a conflict: the GUI
checks every two seconds and offers **Reload**, and the TUI says so on the
next key press. In a Postgres model whose measures are bound to your tables,
both also [follow what SQL changes there](./postgres.md#live-updates).

### The order of a category's items

Running totals, `PREV`, `NEXT`, `POSITION`, `FIRST` and `LAST` follow the order
of a category's items, and that order depends on where the items came from. For
a column that holds 10, 2, 9, 1, 11, in that order:

| Items made by | Order | Here |
| --- | --- | --- |
| you, in the GUI, the TUI or through the server | the order you add them in | |
| you, with `improv add-item` | by the item id you give, lowest first | |
| `import-csv`, into any kind of model | the order they first appear in the file | 10, 2, 9, 1, 11 |
| the DuckDB extension, from a column | the column's own: numbers by value, dates by date | 1, 2, 9, 10, 11 |
| pg_improv, from a bound column | as text, whatever the column's type; items that appear later go at the end | 1, 10, 11, 2, 9 |

So a running total over the same rows can differ from one to the next. Two
things give the same order everywhere: sort the file before you import it, and
in Postgres use keys whose text sorts as their values do, such as `2024-01-31`
or `007`.

## The desktop GUI (`improv-gui`)

![The GUI](./img/gui-demo.gif)

**Use it for:** building and exploring a model by hand. You see several
views at once, pivot by dragging, chart, and watch derived cells recompute
as you type.

```sh
improv-gui sample.db
improv-gui 'postgres://me@127.0.0.1/sales?sslmode=disable&model=plan'
```

- **Pivot:** drag a category tile between a worksheet's strips. Page tiles go
  top-left, column tiles top-right, row tiles in the bottom strip.
- **Edit:** double-click a cell. Derived cells are read-only; hover one to
  see its formula.
- **Add a formula:** type `Margin = Revenue - COGS` on the last line of the
  formula list.
- **More views:** **View ▸ New View** opens another worksheet on the
  same model; **Save View** keeps the arrangement.

Every change is saved as you make it. [The Desktop GUI](./gui-tour.md) walks
through each window.

## The web GUI

**Use it for:** the desktop GUI's worksheets in a browser, for people who
should not get the model file. `improv-server --static DIR` serves it; the
server computes, enforces the model's [access policies](./policies.md),
and streams each change to every open page.
[The Web GUI](./web-gui.md) has the setup and what it does not do yet.

## The COSMIC GUI (`improv-cosmic`)

**Use it for:** a native application on the COSMIC desktop that takes the
desktop's theme and portals. A preview: the grid, cell and formula
editing, pivoting, views, charts, copy and paste, and undo, but not yet
everything `improv-gui` has. See [The COSMIC Desktop GUI](./cosmic-gui.md).

## The terminal UI (`improv-tui`)

<video src="./img/tui-demo.mp4" controls muted loop playsinline width="100%"
  poster="./img/tui-demo.png">
  <img src="./img/tui-demo.gif" alt="improv-tui: moving, editing a Quantity cell as 1,500, Revenue recomputed, a number format, paging, pivoting, a range Sum and a saved view the TUI reopens on">
</video>

*improv-tui on the sample model: an input typed as `1,500`, Revenue
recomputed, `#` giving it two decimals and grouped thousands, paging,
pivoting, a range's Sum, and a saved view the next start opens on.*

**Use it for:** the same pivot-and-edit loop without a display, over SSH, or
in a tmux pane next to your logs.

```sh
improv-tui sample.db
improv-tui new.db     # a new file opens empty: build it with c, n and =
```

| Key | Does |
| --- | --- |
| arrows, click | move |
| `e` / Enter | edit the input cell (derived cells recompute live); `e` on a derived measure edits its formula, and a parse error is marked under the bad token, with a hint. Typing replaces the old value; an arrow first edits it in place; an empty edit clears the cell. A formula that is one value (`5`) takes a second Enter |
| a digit, `-`, `.` | start editing the cell with that key |
| Tab / `m` | next measure |
| `p` | pivot |
| `[` `]` | page |
| Shift+arrows | select a range; its sum shows in the status line |
| `f` / `F` | hide a row item / clear filters |
| `S` / `v` / `V` | save the layout as a view, named as you type (Enter takes `view N`) / cycle views / rename (`Old = New`) or delete (`-Name`) a view |
| `I` / `E` | import / export CSV |
| `c` | add a category and its items: `Time: 2025, 2026` |
| `n` | add an input measure over categories: `Quantity: Time, Product` |
| `r` / `D` | rename / delete a category, item or measure: `Time = Year`, `Product.WidgetA`; formulas follow a rename, and a delete names the formulas that still need the thing first |
| `=` | define: `Revenue = Price * Quantity` adds a derived measure, `Margin = LAMBDA(p, q, p - q)` a named LAMBDA |
| `#` | the shown measure's number format: `2`, `0 grouped`, `general` |
| `w` | save now (each change is already saved as it is made; `w` retries one that failed, marked "not saved") |
| `R` | revert to the saved model (the status line says when another program saved it); with edits or undo history to lose, press it twice |
| `u` / Ctrl+R | undo / redo |
| Tab (in a formula) | complete a function, measure or category name; again to cycle |
| `?` / F1 | the keys, and a search over the functions; Enter inserts `NAME(` into the edit |
| `q` | save and quit; if the save fails (a full disk, another program saved), the TUI stays open with the reason, and `q` again quits without saving |

## The CLI (`improv`)

**Use it for:** anything you want to repeat. Build a model from a script,
load a CSV or SQL query into a measure, evaluate a formula in CI, export
results, or check a model into git as the script that builds it.

```sh
improv init m.db
improv add-category m.db 1 Time;    improv add-item m.db 10 1 Q1
improv add-category m.db 2 Product; improv add-item m.db 20 2 Widget
improv add-measure m.db 100 Price    number input Product
improv add-measure m.db 101 Quantity number input Time Product
improv set m.db 100 10  --at Product=Widget
improv set m.db 101 100 --at Time=Q1,Product=Widget
improv define m.db 102 "Revenue = Price * Quantity"
improv eval m.db 102
```

It also imports and exports CSV and SQLite (`import-csv`, `import-sql`,
`refresh-sql`, `export-csv`, `export-sql`), runs Python functions in a
sandbox (`register-ext`, `CALL(...)`), and keeps external measures fresh on a
schedule (`serve-refresh`). [Getting Started](./getting-started.md) is a
tutorial; `man improv` lists every command.

## Streaming (`improv stream`)

**Use it for:** a live feed. Something produces new numbers, and you want
the derived results that change, as they change, without recomputing the
model.

```sh
tail -F prices.log | improv stream m.db Revenue Margin | your-consumer
```

Each input line is `<measure> <value> [Cat=Item,...]`. Improv applies it to
a live incremental engine and prints only the target cells it changed:

```text
$ printf 'Price 15 Product=Widget\nQuantity 8 Time=Q1,Product=Widget\n' \
    | improv stream m.db Revenue
Revenue Time=Q1, Product=Widget = 1500
Revenue Time=Q1, Product=Widget = 120
```

(Price 15 × the stored Quantity 100, then 15 × the new 8.)

A bad line is reported on stderr and skipped. The edits are saved about
once a second while the feed runs, and when it ends: at end of input, on
Ctrl-C (how the `tail -F` above ends), or when the consumer stops reading.
Another program may save the model meanwhile: its changes are kept, and
the feed's edits are made again over them. A value the store refuses, such
as one a bound table's constraint does not allow, is reported with its
line and costs only that line.

## In Postgres (`pg_improv`)

<video src="./img/pg-demo.mp4" controls muted loop playsinline width="100%"
  poster="./img/pg-demo.png">
  <img src="./img/pg-demo.gif" alt="pg_improv in psql: a model over a sales table, an UPDATE flowing to the result table, improv.status, a LANGUAGE improv function, then improv-tui editing the same model and the edit back in the table">
</video>

*pg_improv in psql: a model bound to a sales table, an `UPDATE` reaching
the result table through the sync worker, `improv.status`, a `LANGUAGE
improv` function, then the TUI editing the same model by URL, and the
edit as a row of the table.*

**Use it for:** data that already lives in Postgres. Bind your table's
columns to categories and measures, define formulas, and read results from
ordinary tables, with no export step and no second copy.

```sql
CREATE EXTENSION pg_improv;
SELECT improv.create_model('plan');
SELECT improv.bind_category('plan', 'Time',    'sales', 'quarter');
SELECT improv.bind_category('plan', 'Product', 'sales', 'product');
SELECT improv.bind_measure ('plan', 'Price',    'sales', 'price');
SELECT improv.bind_measure ('plan', 'Quantity', 'sales', 'qty');
SELECT improv.define('plan', 'Revenue = Price * Quantity');
SELECT * FROM improv_plan.revenue;     -- kept current as sales changes
```

How results follow your writes is the model's sync mode: [Concepts: the
sync modes](./concepts.md#keeping-postgres-results-current-the-sync-modes)
is the decision.

Open the same model in the GUI or TUI with its `postgres://…?model=plan`
URL: editing a cell there updates the row in `sales`.
[Improv in Postgres](./postgres.md) covers setup, value types, aggregated
bindings and durability, and [A Family's Finances](./postgres-finance.md)
is a complete worked example.

## In DuckDB (the `improv` extension)

**Use it for:** analytics over data DuckDB already reads (tables, Parquet,
CSV): a formula as a column, or a model over a table, inside one query.
Nothing is stored; each query reads its source and computes.

```sql
LOAD improv;
SELECT improv_calc('ROUND(PMT(rate/12, n, -pv), 2)',
                   json_object('rate', rate, 'n', n, 'pv', pv)) FROM loans;
SELECT * FROM improv('sales', '
  category Time = year
  category Product = product
  input Price = price max
  input Quantity = qty sum
  Revenue = Price * Quantity
  Share = Revenue / SUM(Revenue OVER Product)');
```

`improv(...)` returns one row per computed cell (`measure`, a column per
category, `value`, `value_text`), so the result joins and pivots like any
table. `improv_functions()` lists the built-in functions.
[Improv in DuckDB](./duckdb.md) has the details.

## SQL functions (`LANGUAGE improv`)

**Use it for:** a calculation you want in plain SQL, written as a formula.
No model is needed.

```sql
CREATE FUNCTION bonus(sales float8, target float8) RETURNS float8
  LANGUAGE improv IMMUTABLE AS $$
    Ratio = sales / target
    MAX2(Ratio - 1, 0) * 1000
  $$;
SELECT rep, bonus(sales, target) FROM quota;
```

Arguments are the inputs, by name; each `Name = expr` line is an
intermediate; the last line is the result. A call costs about 0.14–0.24 µs
(this two-line `bonus` is the 0.24), about what PL/pgSQL costs.

## The HTTP server (`improv-server`)

**Use it for:** letting another program read a model, ask what-if questions,
or write input cells over HTTP.

With the model `m.db` from [the CLI](#the-cli-improv) example, after the
[streaming](#streaming-improv-stream) example set Price to 15:

```sh
IMPROV_API_TOKEN=secret improv-server m.db 127.0.0.1:3000 &
curl -H 'Authorization: Bearer secret' -X POST localhost:3000/measures/102/eval \
  -H 'content-type: application/json' \
  -d '{"edits":[{"measure":101,"coord":[[1,10],[2,20]],"value":90}]}'
# [{"coord":[["Product","Widget"],["Time","Q1"]],"value":1350.0}]
```

An edit names its measure and coordinate by id (`[[category, item], …]`);
the answer comes back by name. `/eval` computes through the live engine and
writes nothing unless you ask it to (`"persist": true`). `--static DIR`
serves a web front end's files beside the API. [The HTTP Server](./server.md) lists the routes,
tokens and limits.

## What each front end can do

Checked against each tool on 2026-10-22 (0.11.0 development); the GUI,
server and policy rows again on 2026-11-05 (0.13 development). **yes**:
it does it; **—**: it does not; a note says how, or what is missing. The
server column is its `/v1` API, which [the web GUI](./web-gui.md) drives;
[the COSMIC GUI](./cosmic-gui.md#not-yet) lists its own gaps.

| | CLI | TUI | GUI | server | pg_improv | DuckDB |
| --- | --- | --- | --- | --- | --- | --- |
| **Open a model** (file or `postgres://`) | yes | from the command line | File ▸ Open…, or the command line | one per process | its own catalog | — (computed per query) |
| Open a DuckDB-hosted model (`duckdb:`) | yes, while no server holds the file | — | — | yes, as its one writer | — | — (the extension keeps no model) |
| **Create a model** | `init` | open a new file | File ▸ New | — | `create_model` | inline `improv(source, model)` |
| Add categories and items | `add-category`, `add-item` | `c` | Edit ▸ Add Category / Add Item, or type in a tile | `POST /v1/categories`, `/v1/categories/{id}/items` | `bind_category` (items from the column) | `category` lines |
| Add an input measure | `add-measure` | `n` | Edit ▸ Add Input Measure | `POST /v1/measures` | `bind_measure` | `input` lines |
| Rename, delete | — | `r`, `D` | Edit ▸ Rename, Delete… | `PUT`, `DELETE` on `/v1/categories`, `/v1/items`, `/v1/measures` | `drop_measure` | — |
| **Views** (saved layouts) | `save-view`, `list` | `S` save, `v` cycle, `V` rename or delete | open, save, several worksheets at once | `/v1/views` | — (a GUI's views are kept in the catalog) | — |
| **Pivot** | `save-view --rows --cols` | `p` | drag tiles | — | — (result tables are flat) | — (rows are flat) |
| Number formats (decimals, thousands separators) | `format`; `show`, `eval`, `stream` print in it | `#` | Format menu | — (values as numbers) | kept in `improv.measure.format`; results are numbers | — |
| Edit an input cell | `set` | yes | yes | `POST /v1/cells` | write your table, or `improv.set_cells` | — |
| **Formulas: edit** | `define`, `add-derived` | `e` edits the viewed one, `=` adds one | edit and add | `POST`, `PUT /v1/measures` | `define` | `Name = formula` lines |
| Autocomplete | shell completion of commands only | Tab | as you type | — | — | — |
| Located errors | `parse error at N` | marked under the token, with a hint | underlined, explained | `diagnostic` in the answer | `parse error at N` | `model line L: … at N` |
| Function help | `man improv-functions` | `?` / F1 | Help ▸ Functions… | — | — | `improv_functions()` |
| Import CSV | `import-csv` | `I` | wizard | — | `COPY` into a table | `read_csv` as the source |
| Import SQL | `import-sql` (SQLite), `refresh-sql` | — | — | refreshed by the scheduler | bind any table | any query as the source |
| `SQL("…")` source | `define` refuses it; use `import-sql` | — | — | — | refused | — |
| Export | `export` (JSON), `export-csv`, `export-sql` | `E` (CSV) | wizard (CSV); Print… to PDF or PostScript | `GET /v1/model` (JSON; refused under policies) | the result tables | it is a query |
| **Scenarios** | `scenario`, `eval --scenario` | — | — | — | — | — |
| **Undo** | — | `u`, Ctrl+R to redo | Edit ▸ Undo, Redo | `POST /v1/undo`, `/v1/redo`, per session | — | — |
| Named LAMBDAs | `define` | `=` | `Name = LAMBDA(…)` on the formula list's last line | computes them | `define` | — (refused; inline `LAMBDA` works) |
| FIXPOINT | yes | yes (the same parser and engine) | yes | yes | yes | in `improv(…)`; not in `improv_calc` |
| what-if (compute, don't save) | through a stored scenario | — | — | `POST /v1/measures/{id}/eval` | `what_if` | — |
| **Live sync** (see others' writes) | each command reloads | says so on the next key; `R` reloads | offers Reload within 2 s | each request checks the high-water and reloads; `GET /v1/changes` streams them | logical, trigger, commit sync | — |
| Controlled English | — | accepts it as a formula | shows and accepts it | `/nl/parse`, `/nl/describe` | — | — |
| Keyboard only, screen readers | yes | yes; works under `NO_COLOR` | yes; every control named for AccessKit; the web GUI too (an ARIA grid) | — | — | — |
| **Access policies** (Cedar) | `policy set`, `show`, `check`; a file has no protection of its own | not applied to a file | not applied to a file | enforced on every route, a DuckDB file's included | enforced for every role but the owner's side | — (single-user) |

Every front end that saves refuses to overwrite another writer: the save
fails with a conflict, and you reload and redo the change.

## Choosing quickly

- **One person, a model to think with:** GUI, or the TUI over SSH.
- **A model that is code:** a CLI script in git, then open it in the GUI.
- **A feed of numbers:** `improv stream`.
- **Data in Postgres, results for SQL users:** `pg_improv`, `logical` mode.
  Use `trigger` if a writer must read its own results in the same
  transaction.
- **A formula as a SQL function:** `LANGUAGE improv`.
- **Data in DuckDB, Parquet or CSV, answers in one query:** the DuckDB
  extension (`improv_calc`, `improv(source, model)`).
- **A model in a DuckDB file that several people edit:** `improv-server`
  on a `duckdb:` target, with the web GUI.
- **Another service needs answers:** `improv-server`.
