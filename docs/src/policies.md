# Access Policies

A model can carry **access policies**: rules, written in
[Cedar](https://www.cedarpolicy.com), that say who may see and who may
change which parts of it. A model with no policies is unrestricted, as
before. Once a model has policies, everything they do not permit is
denied, and a `forbid` always wins over a `permit`.

The policies are stored with the model and enforced where the model is
served: by pg_improv, in the database, for every Postgres client (see
[Improv in Postgres](./postgres.md#access-policies)); by `improv-server`,
on every route (see [The HTTP Server](./server.md#access-policies)), and
so for [the web GUI](./web-gui.md#access); and by `improv policy check`
for testing. A local model file has no protection of its own: whoever
can read the file can read all of it, whatever its policies say, and
`improv-gui`, `improv-cosmic` and `improv-tui` do not apply them to a
file they open. To work as a restricted user from the desktop or the
terminal, open the model through the server: `improv-gui https://…` and
`improv-tui https://…` show what the server lets the token's user see,
and grey out (or refuse) what it may not change (see [the desktop
GUI](./gui-tour.md#a-model-on-a-server)). The design
is in [the design note](https://codeberg.org/gregburd/improv/src/branch/main/docs/reviews/2026-11-02-cedar-policies.md).

<video src="./img/policies-demo.mp4" controls muted loop playsinline width="100%"
  poster="./img/policies-demo.png">
  <img src="./img/policies-demo.gif" alt="The policies enforced by pg_improv: the owner sets Cedar policies and grants a role; as that role, filtered rows and cells, a hidden item answering as missing, explain_access, a refused and an allowed edit; the owner reads the decision and the audit log">
</video>

*The policies enforced by pg_improv: the owner sets policies and grants `ann`;
as `ann`, the result table and `improv.cells` lack Falcon, a hidden item
answers as a missing one, a Price edit is refused and a Quantity edit
written; the owner sees why a cell is hidden, and the audit log.*

## A first policy

The examples use this small model:

```sh
improv init sales.db
improv add-category sales.db 1 Time;    improv add-item sales.db 10 1 2025
improv add-category sales.db 2 Product; improv add-item sales.db 20 2 Widget
improv add-item sales.db 21 2 Falcon
improv add-measure sales.db 100 Price number input Time Product
improv add-measure sales.db 101 Quantity number input Time Product
```

Start from a template. `improv policy template` prints policy text that you
can store as it is or edit first:

```sh
improv policy template sales.db viewer --group staff > policies.cedar
improv policy template sales.db analyst --user ann --item Product=Falcon >> policies.cedar
improv policy template sales.db editor --user ed --measure Price >> policies.cedar
echo '{"staff": {"users": ["vic", "ann"]}}' > groups.json
improv policy validate sales.db policies.cedar --groups groups.json
improv policy set sales.db policies.cedar --groups groups.json
```

`validate` checks the text against Improv's schema and the model, and
stores nothing. `set` does the same and stores the policies, replacing any
stored before. Each `set` and each `clear` moves the policies' version on.

```sh
improv policy show sales.db            # the stored text, with its version
improv policy show sales.db --groups   # the stored groups
improv policy clear sales.db           # unrestricted again
```

## Asking a question

`improv policy check` asks whether a user may do an action and names the
policies that decided. It exits 0 on allow and 1 on deny, so scripts can
test a policy set:

```text
$ improv policy check sales.db --user ann ReadCell --measure Quantity --at Time=2025 Product=Falcon
deny: ann ReadCell cell measure Quantity (101)[Time=2025, Product=Falcon]
  allow ViewModel the model by viewer:group:staff, viewer:user:ann
  allow ReadMeasure measure Quantity (101) by viewer:group:staff, viewer:user:ann
  allow ReadItem item 2025 (10) by viewer:group:staff, viewer:user:ann
  deny  ReadItem item Falcon (21) by analyst:user:ann
```

The resource is the model (no flag), `--measure`, `--item Cat=Item`,
`--category`, `--view`, or a cell (`--measure` with `--at`). `--role`
gives the user a role, and `--policies FILE` checks a file instead of the
stored policies.

## What the actions allow

| Action | On | Allows |
|---|---|---|
| `ViewModel` | the model | Opening it: its category names and view names. Every other action needs it too. |
| `ReadMeasure` | a measure | Its name, type and dimensions. Its formula too, when every measure the formula reads is readable. |
| `ReadItem` | an item | Its name as a row or column, and its place in its category. |
| `ReadCell` | a cell | Its value. |
| `EditCell` | a cell | Setting or clearing an input cell. |
| `DefineMeasure` | the model, or a measure | Adding, redefining, formatting or dropping measures. A definition can read only measures of which its author may read at least one cell (see [Formulas and hidden cells](#formulas-and-hidden-cells)), and redefining a LAMBDA needs the right to redefine every measure that calls it. |
| `EditStructure` | the model, a category or an item | Adding, renaming, reordering and removing categories and items. |
| `ManageViews` | the model, or a view | Saving, changing and dropping views. |
| `Admin` | the model | Setting its policies and groups. |

`Read` groups the four read actions, `Write` holds `EditCell`, and `Build`
groups the three structure actions, so a policy can say `action in
Improv::Action::"Read"`.

The rules apply together. A cell is visible only when its measure, every
item of its coordinate and the cell itself are readable. A cell is
editable only when it is visible, its measure is an input, and `EditCell`
allows it. A derived measure's cells are never edited.

## Writing policies

Policies name the model's objects **by id**, the numbers `improv list`
prints: `Improv::Measure::"101"`, `Improv::Item::"21"`,
`Improv::Category::"2"`, `Improv::View::"1"`. The model is always
`Improv::Model::"model"`. Ids do not change when a measure is renamed, so
a forbid stays on what it named. `validate` and `set` warn when a policy
names an id the model lacks, which usually means a name was written where
an id belongs.

improv-server never gives a new measure, item, category or view an id
that a policy names, so what replaces a deleted Salary does not get the
permits written for it. Create an object first, then write the policy
that names it. The desktop programs and the CLI number new objects
without looking at the policies: after one of them adds something to a
model with policies, compare the ids `improv list` prints with those in
`improv policy show`.

```cedar
// Everyone in "finance", and every user with the role "auditor", reads it all.
permit (principal in Improv::Group::"finance", action in Improv::Action::"Read", resource);
permit (principal in Improv::Role::"auditor", action in Improv::Action::"Read", resource);

// Nobody but the treasurer sees Salary (measure 105) or its cells.
forbid (principal, action in Improv::Action::"Read", resource in Improv::Measure::"105")
unless { principal == Improv::User::"treasurer" };

// Input measures only, and only through the server.
permit (principal, action == Improv::Action::"ReadMeasure", resource)
when { resource.kind == "input" && context.channel == "server" };
```

A cell is `in` its measure and in each of its items, so `resource in
Improv::Measure::"105"` covers the measure and all its cells. A list
(`resource in [...]`) holds entities of one type: forbid an item and a
measure in two policies. A measure
has a `kind`, `"input"` or `"derived"`. `context.channel` is `"local"`,
`"server"` or `"postgres"`. A policy may not name a cell directly, or use
template slots (`?principal`).

**Users, roles and groups.** A user is the name the user signs in with.
Roles come from the identity source: Postgres role memberships, or later
a sign-in token's claims. Groups are stored with the policies, in a JSON
file that `set --groups` takes. A group lists its users and the groups
inside it:

```json
{"finance": {"users": ["fay"], "groups": ["treasury"]},
 "treasury": {"users": ["tom"]}}
```

An evaluation error, such as an integer overflow in a `when` clause,
denies the request even when the failing policy is a `forbid`.

## Templates

| Template | Takes | Gives |
|---|---|---|
| `viewer` | | Every read action on everything. |
| `editor` | `--measure M`… | `viewer`, plus editing the cells of those input measures. |
| `analyst` | `--item Cat=Item`… | `viewer`, except those items: their rows and cells are absent. Totals over them stay. |
| `hide-measures` | `--measure M`… | A forbid on reading those measures and their cells. Add it to another template. |
| `admin` | | Every action. |

Each takes `--user U` or `--group G`, and each policy's `@id` names the
template and the principal (`analyst:user:ann`), which is what `check`
prints.

## Totals and what they reveal

A total is computed over all of its items, hidden ones included, and is
shown with that value or not at all. It is never recomputed over the
items a user can see.

- Under `analyst`, totals over the hidden items stay visible, with their
  full values. The hidden items' rows and cells are absent.
- Under `hide-measures`, a derived measure that reads a hidden measure
  stays visible, without its formula.
- To hide a total too, forbid its measure or its cells.

So a user who sees a total and all but one of its parts can work out the
last part. `improv policy lint` lists, for one user, each readable measure
that reads something hidden from them:

```text
$ improv policy lint sales.db --user ann
measure Total (103) totals over category Product (2), including Falcon, hidden from ann: the total less the visible items is their sum
```

## Formulas and hidden cells

A formula is computed from every cell of the measures it reads, whoever
wrote it. So **a user who may define measures can read, through a formula,
the cells that a policy hides one by one**. With `ReadCell` forbidden on
Price's cells for Falcon, `Copy = Price` shows Falcon's price, since Copy is
another measure. Hiding Falcon in every measure does not help: Copy then
shows nothing for it, but `SUM(Price OVER Product)` or `PREV(Price,
Product)` still gives its value away.

To keep cells from a user who may define measures, do one of these:

- Forbid `ReadMeasure` on the measure, which hides all of it.
- Do not permit `DefineMeasure`, on the model or on any derived measure. Of
  the templates, only `admin` permits it.

A definition cannot name a measure of which its author may read no cell at
all, for example one with `ReadCell` forbidden on the whole measure. It is
refused as an unknown measure, as if `ReadMeasure` were forbidden, though
lists still show the name. Nor may that author redefine a LAMBDA that a
formula over such a measure calls. Measures that others defined over it stay
visible, and lint lists them.

For a user who may define measures, `improv policy lint` also lists each
measure with hidden cells. With `permit (principal == Improv::User::"ben",
action, resource);` and a forbid of `ReadItem` on Falcon:

```text
$ improv policy lint sales.db --user ben
measure Price (100) has cells hidden from ben, who may define measures: a formula that reads it can show them
measure Quantity (101) has cells hidden from ben, who may define measures: a formula that reads it can show them
```

## In Postgres

A Postgres model's policies live in pg_improv's `improv.policy` table.
`improv policy set postgres://…?model=plan` stores them through
`improv.set_policies`, which checks them again and audits the change; in
SQL:

```sql
SELECT improv.set_policies('plan', $$ permit (principal in Improv::Role::"staff",
  action in Improv::Action::"Read", resource); $$, '{"staff": {"users": ["ann"]}}');
SELECT version, set_by, set_at FROM improv.policies('plan');
SELECT * FROM improv.explain_access('plan', 'ReadCell',
  '{"measure": "Revenue", "at": {"Time": "Q1", "Product": "Falcon"}}', 'ann');
SELECT improv.set_policies('plan', NULL);   -- clear
```

The Cedar user is the Postgres role (`current_user`), and its roles are
every role whose privileges it has. The model's owner, roles that may act
as the owner, and superusers are never restricted, so a policy cannot lock
the owner out. A policy may allow `Admin` to others, who may then set the
policies too.

Everyone else reads the model through what the policies allow:

- `SELECT` on a result table returns only the rows it may read (row-level
  security, on every sync mode);
- `improv.categories`, `improv.items`, `improv.measures` and
  `improv.cells` list only what it may read, and a hidden measure or item
  answers exactly as one that does not exist;
- the catalog tables (`improv.measure` and the rest) show it nothing.

It changes the model where `EditCell` and `DefineMeasure` allow:
`improv.set_cells` edits input cells, and `improv.define` and
`improv.drop_measure` define, redefine and drop measures, all run as the
owner. A definition cannot read a measure of which the role may read no
cell. When a table refuses the change (a constraint, a trigger, a dependent
view), the role learns the kind of failure and its SQLSTATE, and nothing of
the row: the server log has the details. What the owner's triggers and
functions raise meanwhile (`RAISE NOTICE`, `WARNING`, `INFO`) can quote a row
too, so it goes to the server log alone, as far as `log_min_messages` lets
it; the default leaves NOTICE and INFO out. The owner still sees all of it.
Each change adds a row to `improv.policy_audit`; a refusal is logged by the
server as one `pg_improv audit:` line. A change to the policies, the groups
or a role's memberships applies from another session's next statement.

A restricted role needs `improv_reader`, a role the extension makes
(`GRANT improv_reader TO ann`, as a superuser or an `improv_admin`): it
may call the filtered functions and read model names, and nothing else
in schema `improv`. To query a result table it needs the owner's grant
too (`GRANT USAGE ON SCHEMA improv_plan TO ann; GRANT SELECT ON
improv_plan.revenue TO ann`); that grant alone is enough for `SELECT`,
which the policies still filter.

Not covered: the source tables (a role that may read `sales` reads it,
whatever the model's policies say), and the timing of changes
(`improv.model_version` and NOTIFY are global).

## On the wire

Policies protect data from users, not from the network. Improv's
connections to Postgres use TLS and verify the server's certificate
whenever the server is not local (`sslmode` `prefer`, the default, never
falls back to cleartext there; see
[Running Improv](./running.md#open-a-postgres-hosted-model)).

## Performance

Measured in release builds (rustc 1.98, x86_64 Linux), 100 policies:

| What | Measured |
|---|---|
| One raw `authorize` (uncached, the canonical model) | 142 µs |
| One question of a new, uncached session | 21 µs |
| One cell check from a session's cache | 334 ns |
| A filtered read of a 1M-cell measure through a session | 326 ms |
| `SELECT` of a 1M-row result table in Postgres, as a restricted role allowed everything / checked row by row, as with any hidden item (the owner: 64 ms) | 88 / 160 ms |

A session caches its decisions per class (a measure, an item a policy
names, the rest of a category's items), so a read costs per cell, not
per policy. In Postgres the row-level security qual decides once per
statement whether every row, no row, or each row on its own is shown (each
row on its own whenever an item is hidden from the role); a row checked on its own costs
about 100 ns. Before that per-statement decision, the same row-by-row
read took about 1 s (1007 ms against the owner's 61 ms; the measurements
and `docs/reviews/bench/rls_1m.sh` are in [the design
note](https://codeberg.org/gregburd/improv/src/branch/main/docs/reviews/2026-11-02-cedar-policies.md)). The fast answers need the result rows to name only the
model's items: after an item is renamed or deleted, rows are checked one
by one until the next `recalc`.

## Compatibility

The policies live in the model file beside the model, not in it. A model
save does not touch them. Releases before 0.13 open a file with policies,
ignore them, and keep them when they save. pg_improv before 0.13 keeps
none; `improv policy set` on such a database says to update the
extension.
