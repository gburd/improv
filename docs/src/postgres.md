# Improv in Postgres (`pg_improv`)

`pg_improv` brings Improv's models to data that already lives in Postgres.
Your tables stay the source of truth for the data; the **structure** — the
categories, measures and formulas — is an Improv model stored in the `improv`
schema; the **results** of every derived measure land in ordinary tables
(`improv_<model>.<measure>`) that any SQL client can read, index, `GRANT` or
replicate. The same model opens in the desktop GUI.

## Five-minute tour

```ini
# postgresql.conf (then restart)
shared_preload_libraries = 'pg_improv'
wal_level = logical
improv.database = 'sales'
```

```sql
CREATE EXTENSION pg_improv;
CREATE TABLE sales (quarter text, product text, price float8, qty float8,
                    PRIMARY KEY (quarter, product));
INSERT INTO sales VALUES ('Q1','Widget',10,100), ('Q1','Gadget',20,30),
                         ('Q2','Widget',10,200), ('Q2','Gadget',20,60);

SELECT improv.create_model('plan');
SELECT improv.bind_category('plan', 'Time',    'sales', 'quarter');
SELECT improv.bind_category('plan', 'Product', 'sales', 'product');
SELECT improv.bind_measure ('plan', 'Price',    'sales', 'price');
SELECT improv.bind_measure ('plan', 'Quantity', 'sales', 'qty');
SELECT improv.define('plan', 'Revenue = Price * Quantity');
SELECT improv.define('plan', 'Total = SUM(Revenue OVER Time)');

SELECT * FROM improv_plan.revenue;     -- kept current from here on
```

```sh
improv-gui "postgres://me@localhost/sales?model=plan"
```

A migration can re-run `improv.define('plan', 'Revenue = …', replace =>
true)`: the same formula changes nothing (no version bump, no row
written), and a new one recomputes the measure and its dependents in the
same transaction, writing only the rows whose value changed. It is an
ERROR, naming the dependent, when the new formula would change the type a
dependent reads. `improv.drop_measure('plan', 'Total')` drops a measure
and its result table (an input's binding), and refuses while another
measure references it.

A named LAMBDA is defined the same way and called by any formula of the
model:

```sql
SELECT improv.define('merit', 'LOGNORM = LAMBDA(x, c, LN1P(x) / LN1P(MAX(x OVER c)))');
SELECT improv.define('merit', 'An = LOGNORM(Authored, Person)');
```

`c` is a category parameter: the call passes a category. The lambda lives
in `improv.lambda`. Redefining it with `replace => true` recomputes every
measure that calls it, as redefining a measure does;
`improv.drop_measure('merit', 'LOGNORM')` drops it once nothing calls it.
The GUI shares the table, so a lambda defined in either place is called
from the other.

The GUI shows the model as worksheet windows. Editing a formula there
redefines it in Postgres; editing an input cell updates the bound row of
`sales`; everyone's SQL view of `improv_plan.revenue` follows.

## Ways to keep results current

**Transactions.** In `trigger` and `commit` modes, and with
`improv.recalc()`, the results change inside the writer's transaction: other
sessions see them only once it commits, and `ROLLBACK`, an error or
`ROLLBACK TO SAVEPOINT` undo them with the change. `trigger` recomputes
after every write statement, so the writer reads its own new results.
`commit` recomputes once, just before `COMMIT`, so a read earlier in the
transaction sees the old results (call `improv.recalc('plan')` there to
read your writes). In `logical` mode the
results follow the commit in the worker's own transaction, and an aborted
write never reaches them at all, because logical decoding carries committed
transactions only. A batch's results and the model's recorded position
commit together, so a crash neither loses nor doubles a change. The worker
reads one replication slot per database (`improv_db`), however many models
there are, and routes each change to the models bound to its table.

| | `logical` (default) | `trigger` | `commit` | `improv.recalc()` |
| --- | --- | --- | --- | --- |
| Results update | after the commit, by a background worker | inside the writer's statement | inside the writer's transaction, just before `COMMIT` | when you call it |
| Consistency | eventual (lags the commit by one poll plus the change's own work) | transactional, read-your-writes | transactional; reads before `COMMIT` see the old results | transactional, in your snapshot |
| Writer pays | nothing (the worker applies only the changed cells) | the recompute, on every write statement | one recompute per transaction, of the written tables' dependents | the recompute, when you choose |
| On your tables | membership of the publication `improv_db` (and `REPLICA IDENTITY FULL` if no PK) | four statement triggers each | nothing (four statement triggers each with `improv.commit_capture = 'rows'`) | nothing |
| Needs | `wal_level = logical`, preload, a PK or `REPLICA IDENTITY FULL` (set for you) | nothing | preload | nothing |

Switch with `SELECT improv.set_sync_mode('plan', 'commit')` (or `'logical'`,
`'trigger'`, `'manual'`). Entering `trigger` or `commit` mode recomputes
once. `commit` mode needs `pg_improv` in `shared_preload_libraries` (or
`session_preload_libraries`), because the hooks that notice a write must be
in every backend; `set_sync_mode` refuses it otherwise. A recompute that
fails at `COMMIT` rolls the transaction back with an error naming the
model. `improv.recalc('plan')` works in every mode, and
`improv.recalc('plan', ARRAY['Price'])` recomputes only what depends on Price.
`improv.what_if('plan', '[{"measure":"Price","coord":{"Time":"Q1","Product":"Widget"},"value":12}]')`
returns the derived cells that would change, writing nothing. Its `value`
column is `jsonb`: a number, `true`/`false`, a string, or a date as an RFC
3339 string, and an edit's `"value"` takes the same forms.
`improv.status('plan')` shows the mode and, in logical mode, the slot's lag
and how the worker applied its batches: `incremental_applies` counts the
batches it fed to the live engine, `rebuilds` its full reloads. On an
append-only fact table `rebuilds` stays put while `incremental_applies`
grows.

## Live updates

A client can follow a model without polling. When a transaction
commits, pg_improv sends `NOTIFY improv_<model id>, '<tx>.<data>'` for
each model it changed:

- **The channel** is `improv_` and the model's id (`improv.model.id`),
  not its name: a name is any text, a channel an identifier.
- **`<tx>`** is the model's version, `improv.model_version.tx`. It moves
  with a structural change (a `define`, a binding, a mode switch), with a
  change of the access policies, and
  with every save from a `postgres://` model in a GUI or the CLI.
- **`<data>`** is the model's data generation, `improv.stale.data_gen`.
  It moves when the transaction applied the model's inputs or wrote its
  results: the sync worker's apply, a `trigger` or `commit` mode
  recompute, an `improv.recalc` that changed a row.
- **The payload is the two numbers and nothing else.** Any role may
  `LISTEN` on any channel, so a notification never carries data, names
  or cells, only that something changed (see the access policies'
  [threat model](https://codeberg.org/gregburd/improv/src/branch/main/docs/reviews/2026-11-02-cedar-policies.md#versions-and-change-timing)).
- A rolled-back transaction or savepoint sends nothing, and so does a
  prepared transaction (Postgres refuses to `PREPARE` one that has
  notified).

```sql
SELECT id FROM improv.model WHERE name = 'plan';   -- 1
LISTEN improv_1;
-- Asynchronous notification "improv_1" with payload "12.40" received ...
```

On a notification, re-read what you show through your normal path: the
result tables and `improv.cells` apply the model's [access
policies](#access-policies), so each listener sees only what it may.
`improv-gui` and `improv-tui` on a `postgres://` model listen this way, on
a second connection. When `<tx>` moves (another program changed the
structure or saved), they offer to reload. When `<data>` moves (an `UPDATE`
of a bound table, applied by the worker), they re-read the input cells,
at most once a second, and take in the ones that differ, recomputed,
when nothing in the window is unsaved; with an edit unsaved they wait,
and never overwrite it. A re-read of a 100,000-cell bound model takes
about 220 ms, off the window's thread.

On a database without pg_improv (or with one before 0.15) nothing is sent.
The GUI, the TUI and [`improv-server`](./server.md#bound-postgres-tables)
then look at the bound tables themselves, at most once a second, and do the
same with what they find. An open window looks as long as it is open, used or
not: that takes about 6% of one Postgres core for a table of 100,000 rows, and
20% for 1,000,000 or more, where it rests longer between looks.

With pg_improv or without, each change makes a window read the whole model
again. When a row changes every second, the TUI then uses about a quarter of a
core at 100,000 rows, and one and a half at 1,000,000.

## Several rows per coordinate

A fact table often has many rows per coordinate (one per order, say). Bind
the measure with an aggregate and each coordinate's rows are folded into
one input cell: `improv.bind_measure('plan', 'Amount', 'orders', 'amount',
agg => 'sum')` (also `avg`, `min`, `max`, `count`, and `count_distinct`, SQL's
`count(DISTINCT value_col)`; over a `bool` column, `min` and `max` are
SQL's `bool_and` and `bool_or`). Without `agg`, two rows on
one coordinate are an error. An aggregated measure is read-only from the
GUI: a save that edits one of its cells fails, so change the rows in SQL.

In `logical` mode the sync worker folds each change into the cell, and
the result is the aggregate a fresh `improv.recalc` computes, with these
cases:

- **Text `min` and `max`** order by the column's collation: `C` and
  `POSIX` by bytes, any other deterministic collation (libc, ICU,
  builtin) by Postgres's own compare.
- **Nondeterministic collations** (`CREATE COLLATION … deterministic =
  false`) can find texts with different bytes equal. Only Postgres can
  tell, so a text `min`, `max` or `count_distinct` over such a column
  reloads the model on every change (`rebuilds` grows, the log says
  `nondeterministic collation`). The result is still exact.
- **Sums of `float4` and `float8` columns** are the values' exact sum
  rounded once (to a `real` for a `real` column, as SQL's `sum` is).
  Postgres adds the floats in scan order, so a fresh
  `sum` can differ in the last bits, as two scans of the same table can
  in Postgres itself. The fold's total does not depend on the order of
  the changes: inserting and deleting the same rows gives the same bits.
- **`numeric` values with more than 9 decimals**, or written with an
  exponent, are read as `float8` and summed exactly as floats. Integer
  columns, and `numeric` values with up to 9 decimals, sum exactly, as
  Postgres does.

## Value types

A measure's type comes from its column: numbers (`int*`, `float*`,
`numeric`), `bool`, text (`text`, `varchar`, `char`) and dates (`date`,
`timestamp`, `timestamptz`, kept to the millisecond in UTC). A derived
measure has the type of its formula, so `improv.define('plan', 'Pricey =
Price > 15')` makes `improv_plan.pricey` a `boolean` column. Result tables'
`value` columns are `double precision`, `boolean`, `text` or `timestamptz`.
Other column types are refused by `bind_measure`.

Improv computes with `double precision` numbers. A `numeric` value with more
digits than one holds (about 16), or a `bigint` beyond 2^53, is read rounded.
Improv writes only the cells you edit, so every other row keeps all its
digits. An edited cell gets the number you gave it, and undoing the edit puts
back the number Improv had read, not the digits it could not hold. An edit is
refused as a conflict when the row now reads as another number than it did
when the model was loaded; a change in SQL to digits that read as the same
number is not noticed.

A `numeric` beyond the range of a `double precision` (`1e400`) shows as
`#NUM!` in the GUIs, the CLI and improv-server, as `NaN` does. A value the
column cannot hold (`2.5` or `1e10` in an `int` column) is not saved, and the
message names the cell.

An item is named by the text of its column's value, always with ISO dates,
in UTC, and with every digit of a float, whatever the `DateStyle`,
`TimeZone` and `extra_float_digits` of the session that writes the row or
calls `improv.recalc`. A `timestamptz` dimension is therefore labelled in
UTC (`2026-07-01 12:00:00+00`), and a `date` measure is midnight UTC of its
day.

A derived measure with
no dimensions (`MaxVol = MAX(Vol OVER Person)` over a measure of Person
alone) gets a one-row result table with just the `value` column; it has no
row while the formula has no cell.
Logical and trigger sync follow a table's row changes, so in those modes
only tables bind; a view binds in `manual` mode (refresh with
`improv.recalc()`).

**Choosing:** use `logical` for busy tables (writers stay fast; measured
at 100k cells: 8 ms per UPDATE and its results visible ~50 ms later, vs
~1.1 s with a trigger). Use `trigger` when a
writer must read derived results in its own transaction. Use `commit` when
results must commit with the write but a transaction makes many writes (100
one-row updates in one transaction at 10k cells: 82 ms, against 6.6 s in
trigger mode), or when you can't put triggers on the tables. Use `recalc`
after bulk loads or inside migrations.

**Commit mode's cost.** By default commit mode knows which tables a
transaction wrote, not which rows, so each `COMMIT` reloads and
recomputes everything those tables feed: about 2.1 s at 2.5M rows,
whatever the transaction wrote. With `SET improv.commit_capture =
'rows'` before `improv.set_sync_mode('plan', 'commit')`, entering the
mode also puts four statement triggers on each bound table. They note
the coordinates each statement touched, and `COMMIT` recomputes only
those, once per table: a 1,000-row INSERT then commits in 145 ms, and
ten one-row INSERT statements in one transaction in 112 ms (PG 18, 2.5M
rows, no index; an index on the dimension columns helps as in trigger
mode). The triggers cost the writer about 30% on a 1M-row INSERT (2.24 s
→ 2.97 s, the transition tables), and under 3 ms on a 1,000-row one.
`COMMIT` falls back to the full recompute when it cannot trust the
capture: a statement that wrote a bound table without firing it (`ALTER
TABLE … DISABLE TRIGGER`, `session_replication_role = replica`, a table
bound after the mode was entered), a `TRUNCATE`, a partitioned bound
table, a formula that is not element-wise over the
written measures (an aggregation `OVER` a category), or more than
100,000 touched coordinates. Re-run `set_sync_mode` after binding a new
table.

**Trigger mode's cost** is one read of the touched coordinates' rows in
each bound table, per statement, plus the engine's recompute of those
coordinates. Without an index the read is a sequential scan, so it grows
with the table: at 2.5M rows a one-row INSERT takes about 105 ms and a
1,000-row INSERT about 160 ms (PG 18, two aggregated bindings). An index
on the bound dimension columns, in the model's category order (`CREATE
INDEX ON contribution_rows (person, year, release, scope)`), makes the
read an index lookup: 15 ms for a one-row INSERT, 50 ms for ten in one
transaction, 79 ms for 1,000 rows. Integer, text, `bool`, `numeric` and
`uuid` columns compare as themselves, so such an index serves them;
float, date and timestamp columns compare as their text, and no plain
index helps.

**The database's encoding should be `UTF8`.** Models read text as UTF-8.
In a `LATIN1` or `SQL_ASCII` database a model works while its bound text
columns hold ASCII only; one accented letter in a bound column fails that
model's recompute (`datums converted to &str should be valid UTF-8`).
Columns no measure or category binds may hold anything.
`improv.create_model` warns in such a database.

## Changes a mode does not see

A model follows ordinary writes. These reach only some modes, and none of
them raises an error:

| Change to a bound table | `logical` | `trigger` | `commit` |
| --- | --- | --- | --- |
| Rows that arrive by logical replication (the table is a subscriber's) | yes | no | no |
| A write under `session_replication_role = replica`, or with triggers disabled | yes | no | yes |
| `ALTER TABLE … ALTER COLUMN … TYPE … USING` that changes values | no | no | at the next write to the table |

On a subscriber use `logical` mode. After any other "no", run
`improv.recalc('plan')`.

A model's name is fixed: its result schema and its triggers carry it. Do not
change `improv.model.name` by hand (in `trigger` mode every write to the
tables would then fail); create a model under the new name and drop the old
one.

## Partitioned tables and inheritance

A bound table may be partitioned. Bind the root, not a partition. What each
mode sees of a change that does not go through the root:

| Change | `logical` | `trigger` | `commit` |
| --- | --- | --- | --- |
| `INSERT`, `UPDATE`, `DELETE`, `MERGE` or `COPY` that names a partition | yes | yes, on partitions that existed when the mode was entered | yes |
| `TRUNCATE` of one partition | yes | no | yes |
| `ATTACH PARTITION` with rows, `DETACH PARTITION`, `DROP` of a partition | yes, a rebuild on the next poll | no | no |

After a "no", run `improv.recalc('plan')`. In `trigger` mode, re-run
`improv.set_sync_mode('plan', 'trigger')` after adding a partition that
statements will name: it recomputes too, and puts the triggers on the new
partition. Writes through the root reach a new partition without it.

A table with plain inheritance children (`CREATE TABLE … INHERITS`) binds in
`manual` mode only. A read of the parent includes the children's rows, but
no other mode sees every change to them, so `improv.bind_measure` and
`improv.set_sync_mode` refuse it. When a child is added under a table that
is already bound, `improv.status` says so in `last_error`.

## Functions written in Improv's language

`LANGUAGE improv` lets any role write a SQL function as an Improv formula:

```sql
CREATE FUNCTION bonus(sales float8, target float8) RETURNS float8
  LANGUAGE improv IMMUTABLE AS $$
    Ratio = sales / target
    MAX2(Ratio - 1, 0) * 1000
  $$;
SELECT rep, bonus(sales, target) FROM quota;
```

The SQL arguments are the inputs, by name; `Name = expr` lines define
intermediate measures; the last line is the result. Lines may be the DSL or
controlled English (`price times qty`). The semantics are the engine's: a
NULL argument gives NULL wherever the result depends on it, and an error
value (`#DIV/0!` from a division by zero, …) is NULL, or an ERROR with
`improv.raise_errors = on`. Aggregations need categories, so `SUM(x OVER Time)` is
rejected; put it in a model. A call costs about 0.14 µs for a one-line
body and 0.24 µs for `bonus` above. See
`crates/pg_improv/README.md` for the types and rules.

## Upgrades and backups

pg_improv supports Postgres 15–19. To upgrade, install the new release,
restart Postgres, then run `ALTER EXTENSION pg_improv UPDATE`. `pg_dump`
keeps the models and their results, and `pg_restore` brings them back, with
any number of jobs from 0.15.2 on. A restored database's worker makes a
new replication slot and catches up with one recompute. Updating to 0.11.0
moves logical-mode models from one slot each (`improv_<model>`) to the
shared `improv_db`: the update drops the old publications, the worker
drops the old slots and catches each model up with one recompute.

## Privileges

A model reads its bound tables and writes its results as its **owner**,
the role that called `create_model` (`improv.model.owner`), in every sync
mode and in `recalc`, whoever writes the tables. Row-level security and
privileges therefore apply to a model as they do to its owner: its results
aggregate only the rows the owner may read, and are as visible as their
tables' grants. If the owner loses SELECT on a bound table, the next logical
apply fails with a `last_error` naming the columns; nothing is read as a
superuser. Only a role that may act as a model's owner (a superuser, or a
member of the owner with `SET`) may change the model, or its owner:
row-level security on the `improv.*` tables enforces it, by the API and
by direct DML alike, so no one can make a model read, as a role that sees
more than they do, what they cannot. Its names and formulas stay readable;
its items (the bound tables' keys) and input cells are readable by the same
roles only. `what_if` is theirs too: it computes as the owner, so its
results reveal what the owner can read. Give it to an analyst with a
`SECURITY DEFINER` wrapper the owner creates for one model, which grants
`what_if` on that model and nothing else, or by `GRANT alice TO analyst
WITH INHERIT FALSE, SET TRUE`, which also lets the analyst change alice's
models.

A non-superuser builds models as a member of **`improv_user`**, which the
extension creates: `GRANT improv_user TO alice`, plus `SELECT` (and, for
trigger and commit mode, `TRIGGER`) on the tables alice binds. No `CREATE`
on the database is needed. A role a model's access policies restrict
needs **`improv_reader`** (the filtered functions and the model names)
and the owner's grants on the result tables it queries. **`improv_admin`**
grants and revokes `improv_user` and `improv_reader` and acts on no one
else's model. Acting on a model means
acting as its owner, so only a superuser acts on every model.
`improv.models` lists every model with its owner, sync mode, result
schema, and `may_change` for the caller. See the
[pg_improv README](https://codeberg.org/gregburd/improv/src/branch/main/crates/pg_improv/README.md#privileges)
for the mechanism, the wrapper's text, and the full privilege matrix
(superuser, `improv_admin`, owner, `SET` member, `improv_user`,
`improv_reader`, writer, `PUBLIC`), which `tests/privileges.sh` checks cell by cell.

## Connecting

Every Improv front end connects to Postgres with TLS, the server's
certificate verified, unless the server is on the same machine (a Unix
socket or loopback). Add `sslrootcert=/path/ca.pem` when the server's
certificate is not signed by a CA the operating system trusts, and
`sslmode=disable` only for cleartext on a network you trust. The modes are
in [Running Improv](./running.md#open-a-postgres-hosted-model); `require`
checks the certificate, which libpq's does not. psql and other libpq
clients follow libpq's rules, so give them `sslmode=verify-full` too.

## Access policies

<video src="./img/policies-demo.mp4" controls muted loop playsinline width="100%"
  poster="./img/policies-demo.png">
  <img src="./img/policies-demo.gif" alt="Access policies in pg_improv: the owner sets Cedar policies and grants a role; as that role, filtered rows and cells, a hidden item answering as missing, explain_access, a refused and an allowed edit; the owner reads the decision and the audit log">
</video>

*Access policies in pg_improv: the owner sets policies and grants `ann`;
as `ann`, the result table and `improv.cells` lack Falcon, a hidden item
answers as a missing one, a Price edit is refused and a Quantity edit
written; the owner sees why a cell is hidden, and the audit log.*

A model's Cedar access policies ([Access Policies](./policies.md)) are
stored and enforced by pg_improv, for every client. The owner, a role that
may act as it and superusers are never restricted. Everyone else sees,
through every read path, only what the policies allow: a result table's
rows are filtered by row-level security, and `improv.categories`, `items`,
`measures` and `cells` list only what the role may read. A hidden measure
or item answers as one that does not exist. `improv.set_cells`, `define`
and `drop_measure` let a role edit cells and define measures where the
policies allow it, as the owner; every change is audited.

```sql
SELECT improv.set_policies('plan', $$
  permit (principal in Improv::Role::"staff", action in Improv::Action::"Read", resource);
$$);
SELECT * FROM improv.explain_access('plan', 'ReadCell',
  '{"measure": "Revenue", "at": {"Time": "Q1", "Product": "Widget"}}', 'ann');
```

The Cedar user is the current role; its roles are the roles whose
privileges it has. A change to the policies, the groups or a role's
memberships applies from another session's next statement. See the
[pg_improv README](https://codeberg.org/gregburd/improv/src/branch/main/crates/pg_improv/README.md#access-policies)
for every path, the audit log and what is not covered, which
`tests/policies.sh` checks.

## Durability

In logical mode the worker writes a model's share of a batch and records
that model's position in **one** transaction, and confirms the shared slot
once every model has applied the batch, so after a crash or
`pg_terminate_backend` it re-reads and re-applies only what was not
recorded; nothing is lost or counted twice, and rolled-back writes never
appear. A model that fails records `last_error` and rebuilds from its
tables on its next poll, so it never holds the other models' slot back. A
slot retains WAL until confirmed, so set `max_slot_wal_keep_size` and watch
`improv.status(model).lag_bytes`.

See `crates/pg_improv/README.md` for the full SQL API, limits
(`improv.max_cells`), and the benchmark table.
s.sh` checks.

## Durability

In logical mode the worker writes a model's share of a batch and records
that model's position in **one** transaction, and confirms the shared slot
once every model has applied the batch, so after a crash or
`pg_terminate_backend` it re-reads and re-applies only what was not
recorded; nothing is lost or counted twice, and rolled-back writes never
appear. A model that fails records `last_error` and rebuilds from its
tables on its next poll, so it never holds the other models' slot back. A
slot retains WAL until confirmed, so set `max_slot_wal_keep_size` and watch
`improv.status(model).lag_bytes`.

See `crates/pg_improv/README.md` for the full SQL API, limits
(`improv.max_cells`), and the benchmark table.
