# Changelog

All notable changes to Improv are documented here.
Format: [Keep a Changelog](https://keepachangelog.com/en/1.1.0/);
this project follows [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.15.2] - 2027-01-01

Fixes for what 0.15.1 had left as documented limits: restoring a database
with several jobs, bound tables on a Postgres without pg_improv, numbers with
more digits than Improv reads, and `TEMP` tables in DuckDB.

**After upgrading:**

- pg_improv: run `ALTER EXTENSION pg_improv UPDATE` and restart Postgres.
- If you ever restored a database with models with `pg_restore -j`, compare
  the row counts of your own tables with the source. An earlier version could
  lose the rows of a table that a `commit` model binds (see the [backup
  runbook](docs/src/runbook-backup.md)).

Not fixed: a DuckDB database that has loaded `improv` still stays open until
the process ends. The ways to close it that we tried could damage the file, so
the [guide](docs/src/duckdb.md#a-database-stays-open-after-load-improv) has
the ways around it.

### Fixed

- **pg_improv: `pg_restore` with several jobs keeps every model.** With `-j 2`
  or more, models lost their items, measures and bindings, and nothing synced
  afterwards: the extension's foreign keys exist before its rows load, and
  refused the rows that came before their model. Such a restore could also
  lose all rows of a table of your own that a commit-mode model binds, so
  check your tables if you restored that way. Now any number of jobs restores
  every model in every sync mode, also from a dump that an older pg_improv
  made, as long as 0.15.2 is installed where you restore it. The sync worker
  waits until the restore has ended. Before, it could make the publication
  `improv_db` first, and then even a restore with one job ended in an error. A
  restore that stops halfway can leave rows without their model;
  `create_model` then refuses an id that has such rows. The backup runbook
  says what to do, and keeps the repair for a database restored with several
  jobs by an earlier version.
- **pg_improv: `pg_restore --schema-only`, then `--data-only`, keeps your
  tables.** The triggers of a trigger-mode model are there before the model in
  that order. They failed the load of the table they are on, which stayed
  empty, even with one job.
- **pg_improv: a logical model follows writes after the runbook's repair.**
  The repair loads the model's position in the old server's WAL. When that was
  ahead of the new server's, the worker skipped every change, and
  `improv.status` showed no error. A restored position is no longer used. If
  you ran the repair on 0.15.1, the backup runbook has one statement that gets
  such a model going again.
- **DuckDB: `improv()` no longer reads another table than your query would.**
  It cannot read a `TEMP` table, and when a regular table had the same name it
  read that one and said nothing: numbers from the wrong table. The same
  happened with a view or a table macro over the name. A source that uses a
  `TEMP` table or view now fails with an error that names it and says what to
  do. The check lists the tables of every attached database, so if one does
  not answer (a Postgres server that is down), `improv()` fails until you
  `DETACH` it.
- **Postgres: cells with more digits than Improv reads can be edited.** An
  edit of a cell bound to a `numeric` of more than about 16 digits (a third,
  say) was refused as "changed in the database since it was loaded", though
  nobody had touched it, and reloading did not help. An edit to or from a
  `bigint` beyond 2^53 failed with "invalid input syntax for type bigint".
  Both are saved now, and the rows you do not edit keep every digit.
- **The server, the GUI and the TUI see what SQL does to a bound table without
  pg_improv.** On a Postgres database without the extension they showed the
  old values until some program saved the model, or you reloaded it. They
  follow within about two seconds now, and later when the table is large. Each
  looks at the bound tables at most once a second, on a connection of its own.
  In improv-server only the first request after a quiet time waits for a look,
  and it looks only while clients ask or a change stream is open. The guide
  says [what that
  costs](https://gburd.github.io/improv/server.html#bound-postgres-tables).
- **GUI and TUI with pg_improv: a new item comes in with its cells.** When SQL
  added a row for an item the model did not have (a new product), the cells
  came in without the item, so they could not be seen until a reload. The next
  change to the model's structure (a saved view, say) deleted the item in the
  database, until pg_improv read the table again and made it anew. The row in
  your table kept its value.
- **TUI with pg_improv: a value that SQL changed while an edit here was
  unsaved comes in after the save.** It was dropped.
- **Postgres: a bound `numeric` too large for a double precision number
  (`1e400`) no longer keeps the whole model from opening.** It shows as
  `#NUM!`, as `NaN` does.
- **Postgres: when a bound column cannot hold a value (`2.5` in an `int`
  column), the message names the cell.** improv-server then answers 400 with
  that message instead of 500 "internal error".
- **pg_improv: `improv.set_cells` takes a whole number written with a decimal
  point (`5.0`) for an integer column.**

## [0.15.1] - 2027-01-01

A release of fixes, from a review of the whole project: wrong numbers, lost
data, and access rules that could be got around. Everyone should upgrade, and
soon anyone who runs improv-server or pg_improv with access policies, or
improv-server on a network.

**After upgrading:**

- Compare the totals you rely on if a model has `IF`, `REDUCE`, `SCAN` or a
  `PREV` balance over measures with missing cells ("Changed", below), or a
  model file with more than a few dozen items in a category and a formula that
  depends on their order. The new numbers are the right ones.
- Look for formulas that were typed with a decimal without its zero (`.5`) in
  a GUI, the TUI or through the server: they were saved as another number.
- A measure that shows blank since its formula was edited shows again once the
  formula is entered again.
- A category, description or SQL source that came back after you removed it
  has to be removed once more.
- If you used Undo in `improv-gui` on a model bound to Postgres tables that
  other programs write, check those tables for values that went back.
- If a model has access policies and someone they restrict may define
  measures, run `improv policy lint MODEL --user U` for that user: a measure
  already defined over a hidden one stays readable until you delete it.
- pg_improv: after `ALTER EXTENSION pg_improv UPDATE` and a restart, run
  `improv.recalc` once on each `trigger` or `commit` model whose tables are
  written by sessions with different `DateStyle` or `TimeZone` settings, and
  `improv.set_sync_mode('<model>', 'trigger')` once on each `trigger` model
  over a partitioned table.
- improv-server without tokens now answers only as `localhost` or an IP
  address. If clients reach it by a name, give it a token or a certificate.

### Changed
- **Some formulas over missing cells give other numbers.** Models that hold
  such a formula show new values without an edit, so compare the totals you
  rely on. A model with a cell at every item is not affected.
  - `IF(test, a, b)`, where the test has fewer categories than both `a` and
    `b`: the result had only the cells of `a`. It now has `b`'s cells too
    wherever the test selects `b`. `IF(Closed, Actual, Budget)`, with Closed
    per month and the other two per month and product, dropped every budget
    without an actual at the same place. The same holds for `IFS`, `SWITCH`,
    `CHOOSE`, `IFERROR`, `IFNA`, `CLEARERROR` and `CLEARZERO`.
  - `REDUCE` and `SCAN` over a measure with missing cells: the fold started
    again from its initial value after each gap, so `REDUCE(0, x OVER T,
    LAMBDA(acc, v, acc + v))` gave only the total since the last one. It now
    skips the item and carries the accumulator on, so that fold equals
    `SUM(x OVER T)`.
  - A formula that reads its own measure through `PREV` and holds an `IF` (or
    one of the functions above) or a `COALESCE`: every measure it named had to
    have a cell, also one in a branch that was not selected, or the item had no
    cell and the balance started again. `PREV(Bal, T, 1, 0) + IF(Paid, In -
    Out, In)` now needs `Out` only where `Paid` is true, and `COALESCE(Count,
    PREV(Last, T))` carries the last count on to the last item.
  - The same formulas with a default that has missing cells, `PREV(Bal, T, 1,
    Open)`: `Open` is now needed only where there is no earlier value.

  A `PREV` recurrence whose own formula has no cell at an item still starts
  again from its default at the next one.
- **CSV and SQL imports refuse what they used to get wrong quietly.** One rule
  now covers `import-csv`, `import-sql`, `refresh-sql`, `refresh-all`,
  `serve-refresh` and the import forms of the GUI, the TUI and Android:
  - Two rows for one cell are an error that names the row and the items.
    The last row used to win, and all of them were reported as imported, so
    a file of raw transactions gave wrong totals. Total them first.
  - An import under a measure id that another measure has, under a name that
    a measure, category or LAMBDA has, or onto a formula, is an error. It
    used to replace the measure or the formula, or leave two measures of one
    name for formulas to pick from at random. A category id given with a
    name other than its own is an error too.
  - Importing again under the same id and name replaces the measure's cells.
    Rows that had gone from the file used to stay, and importing over other
    columns mixed cells of two shapes.
  - A value of `nan` or `inf` is an error, not a cell.
- **`export-sql` writes every row or none, into a table of its own.** Running
  it twice doubled the table, and a row the table refused left the rows
  before it behind. A table that already has rows is now an error: drop it,
  or name another. So is a measure computed by a formula, which used to
  export 0 cells and report success; `export-csv` computes it. A category
  called `Order` or `Group` no longer fails.

### Added
- **DuckDB: grand totals.** A model for `improv()` can have a measure over no
  category, such as `Total = SUM(Sales OVER Month)` in a model with only
  `Month`.  It is one row whose category columns are NULL.  It used to be
  refused.

### Fixed

#### Formulas and results
- **Running totals and other order-dependent formulas are right in larger
  model files.** A model file with more than a few dozen items in a category
  loaded them in no particular order, so `PREV`, `LAST`, `NPV`, `IRR` and
  `SCAN` gave wrong numbers with no error; so did any model just after a CSV
  or SQL import, and a Postgres model on the first open after a bound table
  gained new names. Items now always load in the order of their ids, and an
  import lists new items in the order of the file. Existing files were
  stored correctly: opening one is enough.
- **A `FIXPOINT` gives the same answer after an edit as a fresh build.** The
  live engine (the GUI, the TUI, improv-server, pg_improv's logical mode)
  started each re-solve from the previous result. For a step with several
  fixed points that could stop at another one than a fresh evaluation does:
  `FIXPOINT(X, LAMBDA(r, ROUND(r, 0)))` kept its old value when X changed.
  A step that reads a measure through `PREV` could also miss a change to that
  measure. Every solve now starts from the initial value.
- **`Price * .5` is refused, not read as `Price * 5`.** The formula language
  has no leading `.`, so the formula editors, improv-server and `LANGUAGE
  improv` tried such a line as controlled English, which dropped every `.` and
  `,` that was not inside a number: `.5` became 5 and `1,500` was split. A `.`
  now only ends an English sentence and a `,` only separates words; anywhere
  else they are an error. **Check formulas entered with a leading `.`**: they
  were saved with the wrong number.
- **The English description of a formula keeps its parentheses.** `(Price -
  Cost) * Quantity` was described as "Price minus Cost times Quantity", which
  is another formula, and `NOT x` as "negative x".
- **Functions in a Python external function work.** A function defined in the
  body could not call itself or use the body's imports, its other names or
  `args` (`NameError: name 'f' is not defined`).
- **An external function's result of the wrong type is always an error, never
  a crash**: the message cut the value inside a character, which stopped the
  CLI, and in improv-server lost every refresh due at that tick.
- **A formula switched off in the GUI is off everywhere.** Only the GUI and
  the web GUI left it blank and computed the rest without it. `improv eval`,
  `export-csv` (from the GUI too), the TUI, the COSMIC and Android apps and
  pg_improv went on computing it, so one file showed two sets of numbers. The
  engine now applies the rule itself.
- **A stored value of the wrong type is no cell anywhere.** Text in a number
  measure (or a number in a text one) counted in `improv eval`, `export-csv`
  and DuckDB, where a total over it became `#VALUE!`, but not in the GUI, the
  TUI or the server's live results. All of them now leave it out.
- **`CALL` works with arguments over different categories and with
  formulas.** `H = CALL(hypot, Price, Quantity)`, the help text's own example,
  got no cells when Price ranged over fewer categories than Quantity, and so
  did a call with a derived argument. One whose argument had been an input
  before used its old stored cells. `refresh-ext` and the scheduler now join
  the arguments as a formula does and compute the derived ones. Arguments that
  share no category are refused instead of giving an empty measure.
- **`nan`, `inf` and `1e999` are refused where a number is typed into a
  cell** (the GUI, the TUI, the web GUI and COSMIC). They were accepted, and
  then every later save of the model failed. An external function that returns
  one is an error too. `LARGE` and `SMALL` no longer crash on a NaN already in
  a model, and `R.PTUKEY` no longer hangs on an infinite number of means.
- **`MOD` is exact for large numbers.** Once the quotient passed 2^53 the
  remainder was wrong: `MOD(1e17, 3)` gave 0, not 1.
- **A year needs four digits.** `#24-01-05#`, `DATEVALUE("24-01-05")` and a
  date cell typed that way were read as the year 24. They are refused now. A
  formula saved with such a date still loads, with the date it had.
- **The guide says which error wins in an aggregation**: the first in item
  order. It said the one with the smallest `ERROR.TYPE` code, which no release
  did.
- **`RANK(Q[P] OVER T)` is refused when Q has a third category.** The list
  leaves it out and a per-item function cannot collapse it, so each cell had
  several values: the one shown depended on the edits before it, and a total
  over the measure counted them all. The same holds for `SCAN` and `REDUCE`,
  which ignored the list. A saved formula of this kind still loads, and now
  always shows the greatest of its values.
- **Two folds in one formula work.** `REDUCE(…) + REDUCE(…)` failed with
  "unknown measure referenced in formula: MeasureId(4294963197)", and so did a
  fold inside a `FIXPOINT`.
- **In German, a LAMBDA cannot take a German function's name.** `Rest =
  LAMBDA(a; b; a - b)` was accepted, but `Rest(Price; 2)` still called the
  built-in `REST` (`MOD`). It is refused now, as an English name already was.
- **An English formula no longer picks a measure at random.** English ignores
  case, so in a model with both `Price` and `price`, `Price times 2` read one
  or the other, and another one the next time. It is refused now; `Price * 2`
  always meant the exact name.

#### Model files, Postgres models, and imports
- **What you clear on a measure stays cleared in a model file.** Taking a
  category off a measure, clearing its description or dropping its SQL
  source was undone by the next open. A measure that got its old category
  back showed blank, because its cells no longer matched it, and the next
  structural change made through improv-server deleted those cells. The save
  now removes what the measure lost. A file an earlier release left in that
  state opens with the categories that the measure's cells have, and the
  cells show again. A description or SQL source that already came back has
  to be cleared once more.
- **Deleting a measure bound to a Postgres table no longer locks everyone
  out of the model.** The save removed the measure and left its binding, so
  every later open failed with `cell for unknown measure`. The binding now
  goes with the measure, and a model already in that state opens again.
- **Dates in Postgres tables are the right day in every time zone.** A bound
  `date` column was read in the session's time zone: in Berlin, 2 January
  loaded as 1 January, 23:00 UTC, and editing that cell was refused as a
  conflict. Improv's connections now use UTC and ISO dates, as pg_improv's
  worker does. A category fed by a `date` column names its items
  `2026-01-02` for everyone; a role with another `DateStyle` may see items
  under the old spelling left over, without cells.
- **Renaming an item that comes from a Postgres table is refused.** The save
  changed the name in the model only, so the next load showed the renamed
  item empty beside a new one, under the old name, with all its cells. The
  message now names the column to change. Items no bound table names can
  still be renamed.
- **A new item in a Postgres model cannot replace someone else's.** Loading a
  model adds items for new values in its bound tables without counting as a
  change to the model, so two people could end up using one item id, and the
  second save renamed the first one's item, together with its cells, views
  and policies. That save is now a conflict: reload and add the item again.
- **One save to a Postgres model can delete an item and give its name to a
  new one, or swap two items' names.** It failed on `item_name_uniq`.
- **A `nan` or an infinity can no longer make a model impossible to open.**
  In a scenario (`improv scenario m.db high 100 nan --at …`) or in a cell of
  a Postgres model it was stored as null, and every later command failed.
  A save now refuses it and names the cell or the scenario. A model that
  already holds one opens again: a scenario drops that override, and a cell
  shows `#NUM!` until it is given a number or cleared. A `NaN` in a float
  column bound to a measure shows as `#NUM!` too, where it used to stop the
  whole model from loading.
- **A Postgres model with a value of the wrong type in a cell opens again.**
  improv-server 0.15.0 could store a number in a measure of true/false
  values or dates, and every program then failed with `5 is not a boolean
  value`. Only that cell is lost now: it shows `#VALUE!`, and so do the
  formulas that use it, until it is set to a value of the right type or
  cleared.
- **Decimals load back exactly.** A number with 16 or 17 digits could change
  in its last digit when it was read from JSON: about one in ten on a
  Postgres model's save and load, in `improv.set_cells` and `improv.what_if`,
  and in DuckDB's `improv_calc`. On a bound table this also refused some
  edits as conflicts that were not. `serde_json` now reads doubles exactly
  (`float_roundtrip`).
- **An import or a SQL refresh keeps the measure's number format and
  description.** Each `refresh-sql` and each `serve-refresh` tick reset the
  format to General and the description to `imported from SQL: …`.
- **A SQL import with a long query in a non-English script no longer
  crashes.** The query is shortened for the measure's description, and the
  cut could fall inside a character.
- **Opening a model file never mixes two versions of it.** While another
  program was saving, a load could take some cells from before the save and
  some from after, and `eval`, `show` and the exports printed the mixture.
- **A full disk is reported as one for a DuckDB model.** A save that could
  not be written said that another writer had changed the model and to
  reload, which would have thrown the work away.
- **A CSV export that fails leaves the old file alone.** The file was emptied
  before the formula was evaluated.
- **A mistyped model name is an error, and writes nothing.** `improv list
  'postgres://…?model=typo'` printed an empty listing and left a new, empty
  model behind, and so did a `duckdb:` target. Pointed at some other
  SQLite database, a command added Improv's tables to it. Now only
  `improv init` and the imports create a model; every other command says
  that there is none, or that the file is not an Improv model.
- **A model name in a URL is percent-decoded.** `?model=My%20Plan` made a
  model with that literal name in Postgres and DuckDB; it now names
  `My Plan`. A model already made under the literal name still opens by it.
- **A path that is not an Improv model is refused, and left alone.**
  `import-csv` and `import-sql` into another program's SQLite file wrote the
  model's tables into it, which is easy to do with `import-sql`'s two paths
  swapped. `improv show` prints a cell that holds an error as its code
  (`#NUM!`), as `eval` does.
- **Two programs can open a new Postgres model at the same moment.** One of
  them could fail with "query returned an unexpected number of rows", and
  worked when it was started again.
- **A measure with cells can be removed from a Postgres model.** The save
  refused the cells it was about to delete ("a cell of measure 103, which is
  not saved"). improv-server answered 500; in `improv-gui` and the TUI,
  undoing a CSV import failed that way, and so did every save after it, so
  later edits were not stored.

#### The desktop and web GUIs
- **Clicking away from a cell stores what you typed in it.** In
  `improv-gui`, in its server view and in the web GUI, a click on another
  cell moved the cursor while the typing went on into the old cell, so
  typing 42, clicking another cell and typing 7 stored 427 in the first
  one. A click anywhere outside the editor (another cell, a tile, a menu,
  the close box) now stores the text where it was typed, as Enter does, and
  the cell clicked takes what is typed next. In a local model's window, a
  text the cell refuses stays in the editor, as before. An editor opened and
  left unchanged stores nothing, so a value with more than 15 digits keeps
  them all.
- **A formula edited to range over other categories no longer shows blank.**
  In `improv-gui` and `improv-cosmic`, changing `Revenue = Price * Quantity`
  to `SUM(Quantity OVER Time)`, or to a formula that computes true and
  false, kept the measure's old categories and type, so its cells were
  computed but every one of them showed empty, and the model was saved that
  way. The same happened one step on, to the formulas that read the edited
  one, in every program: the GUIs, the TUI, the CLI's `define` and
  `add-derived`, the server and the Android app. The measure and its readers
  now take the shapes their formulas have, and a change that would break a
  reader is refused with its name and the reason. A measure saved blank by an
  earlier version shows again once its formula is entered again (press Enter
  on it).
- **Double-clicking a formatted cell no longer changes its value.** In
  `improv-gui` a double-click opened the editor on the text the cell shows,
  so Enter stored 3.14 for 3.14159 at two decimals, and in a German locale
  1.234 for 1234 with thousands separators. It now opens the value itself,
  as Enter and F2 do.
- **The close box asks before it discards a model that was never saved.**
  `improv-gui` with no file works in memory; Quit warned about unsaved work
  there, but the window's close box dropped it without a word. Both now warn
  once, and again after any further change.
- **A second CSV import in `improv-gui` no longer replaces the first.** The
  wizard filled in a free measure id when it opened and kept it, so a second
  file imported under another name took over the first file's measure and
  mixed the two files' cells. The id is now blank unless you type one, and
  blank means a new measure.
- **Copy and Cut in `improv-gui` take the whole number.** They wrote the
  text the cell shows, so a value cut and pasted back came back rounded to
  the measure's decimals, and in a German locale 1234 with thousands
  separators came back as 1.234. They now write every digit, with the
  locale's decimal separator and no thousands separators.
- **A large paste in `improv-gui` recalculates once.** It recalculated the
  model and asked for a save after every pasted cell, so pasting thousands
  of cells into a model with formulas froze the window. A paste, a cut and
  their undo are now one recalculation and one save.
- **Undo in `improv-gui` keeps other people's cells.** On a Postgres model the
  window takes in the cells other programs change, but undoing a CSV import, a
  delete or a change of a measure's categories put back every cell of the
  model as it was before, theirs included, and wrote the old values to a bound
  table without a word. Undoing an edit of a cell they had changed since did
  the same to that cell. Undo and Redo now touch only what this window
  changed, and a cell someone else has changed since keeps their value. Such a
  step is also no longer a copy of the whole model. **If you used Undo in
  `improv-gui` on a model with bound tables, check those tables for values
  that went back.**
- **The status bar's Sum in `improv-gui` covers the whole selection.** It
  stopped after 10,000 cells without saying so, so Select All on a 200 by
  100 worksheet showed half the total. Copy and Cut still take at most
  10,000 rows, and the status line now says when they left some out.
- **Formulas that name a category called All, Where, Into or Except stay
  editable in `improv-gui`.** They showed as an English sentence instead of
  the formula as typed. Such names now show in quotes (`SUM(Quantity OVER
  'All')`), as in the other programs.
- **Large worksheets work in the web GUI and in `improv-gui` on a server's
  model.** A page with more than 200,000 cells showed only "…" while the
  window asked the server for it again on every frame. The window now asks
  for the cells on screen, and for more as you scroll. It also draws only
  the rows on screen, so a worksheet of thousands of rows no longer slows
  every frame, and a request that fails is repeated every five seconds, not
  on every frame.
- **`improv-gui` on a server's model reads numbers in your locale.** It was
  always English, so in a German locale `1,500` stored 1500 there and 1.5 in
  a local model's window. Both now follow `IMPROV_LOCALE`, or the system's
  locale.
- **The web GUI reads and shows numbers in the browser's language.** It took
  `1,500` as 1500 for everyone; in a German browser it is now 1.5, as in the
  desktop GUI on a German system.
- **Live updates in the web GUI keep accented letters.** A character that the
  network split in two ("Zürich") showed as replacement characters until the
  cell was read again.
- **`improv-cosmic` no longer writes a cell's text into another measure.**
  With a cell being edited, picking another measure, page or view, pivoting
  or pressing Swap left the editor open over the new grid, and Enter then
  wrote the text into whatever cell was under it. The text is now stored in
  the cell it was typed in before the grid changes. A text the cell refuses
  keeps the editor and the grid as they are.
- **Opening a second model in an `improv-cosmic` window works.** The window
  went on listening to the first model's thread, so the second one stayed at
  "Loading…".
- **`improv-cosmic` no longer loses the last change when it closes.** The
  window closed while the last edit was still being computed and saved, and
  never asked about a model that was in memory only or a change that could
  not be saved. Dropping a file on the window, or Open…, discarded them the
  same way. It now waits for the save, and asks before anything is lost.
- **Save As in `improv-cosmic` no longer erases a model.** Choosing a file
  that already holds a model replaced everything in it, even while another
  Improv program had it open. It is now refused, as in `improv-gui`; choose
  another file.

#### The TUI and the CLI
- **Undo in the TUI keeps other people's cells.** On a Postgres model the
  TUI takes in the cells other programs change, but `u` then put back the
  whole model as it was before your edit, their cells included, and saved
  that over them. `u` and Ctrl+R now touch only what this session changed;
  a cell someone else has changed since keeps their value. An undo step is
  also no longer a copy of the model: 50 edits of a model of a million
  cells took 11 GiB.
- **Pasting cells into the TUI fills cells.** A paste arrived as typed keys
  with the tabs dropped, so `10<Tab>20` and `30<Tab>40` pasted over a cell
  set it to 3040. Rows of tab-separated cells, as a spreadsheet copies
  them, now go into the grid from the cursor, as one undo step, on a local
  and on a server model; if one is not a value of the measure's type,
  nothing changes. In a terminal that cannot mark a paste, such as every
  one on Windows, a line with a tab in it is refused instead of merged.
- **The TUI no longer shows a German number 1,000 times too small.** In a
  locale with a decimal comma, a grouped number too wide for its column was
  cut at its thousands separator: `123.456` showed as `123.5`. It now shows
  `#####`, as in English.
- **The TUI's `=` refuses a category's name** for a new measure or LAMBDA,
  and a LAMBDA's name for a measure, as `improv define` and the server do.
  A formula could then not name both.
- **`improv-tui https://...` scrolls.** The grid always showed the first
  rows and columns, so past the first screen the cursor, and every edit, was
  on a cell that was not on screen. The grid now follows the cursor, and the
  status box names the cell and its value. An edit also stays on the cell it
  was started on: when another program added or removed an item meanwhile,
  Enter wrote it to a neighbouring cell.
- **`improv-tui https://…` does not ask over and over for a page it cannot
  have.** On a page of more than 200,000 cells it sent the same refused request
  several times a second. It asks again after five seconds, or when the model
  changes.
- **A broken formula no longer locks a model in the TUI, and an import may
  not break one.** An import can give a measure another type or other
  categories, and a formula that reads it may then not build; `improv-tui`
  refused to open such a model at all. It now opens it with the derived
  cells blank, names the formula and the reason in the status box, and
  computes again once it is mended. `improv import-csv`, `import-sql` and
  the TUI's `I` refuse an import that would break a formula, naming it.
- **`improv stream` no longer loses a feed.** It saved once, at end of
  input, so Ctrl-C (the only way to end `tail -F log | improv stream`), a
  consumer that stopped reading, another program's save, or one `nan` line
  lost every edit it had already printed results for. It now saves about
  once a second and whenever it ends. When another program has saved, it
  loads that model, makes its edits again, and prints what changed. A line
  that is not UTF-8, or that the store refuses, costs only itself. When
  interrupted it saves first; a second Ctrl-C ends it at once.
- **`improv set`, `scenario` and `stream` refuse `nan`, `inf` and numbers
  too large for a double** (`1e999`), with a message that says so.
- **`improv stream` and `improv scenario` refuse a computed measure's
  cell**, as `improv set` does. They took the value, reported success, and
  stored it where the formula hides it.
- **Item names with a comma or a space can be named** in the CLI's `--at`
  (`--at 'Customer=Smith, J'`) and in an `improv stream` line (`Price 15
  Region=North America`). Both were refused.
- **A failed `improv` command leaves nothing behind.** `import-sql` and
  `refresh-sql` made an empty file for a source that did not exist, a failed
  `import-csv` or `import-sql` left a new empty model, and `define` printed
  "defined derived measure" for a formula it then refused.
- **One broken source no longer stops the other refreshes.** `improv
  refresh-all` saved only after the last measure, so one failing query threw
  away every refresh it had reported as done, and `serve-refresh` ended for
  good at the first bad row. Both now save each measure as it is refreshed
  and report one that fails, which keeps its cells. `refresh-all` goes on
  with the rest and exits 1; `serve-refresh` tries it again on the next tick.
- **`improv add-derived` and `define` refuse another measure's id.** They
  replaced that measure without a word: its name was gone, its cells were
  orphaned, and formulas that read it read the new one. Giving a measure a
  new formula, by its own id and name, works as before.
- **The first example in `man improv` works.** Its two measures named no
  categories, so its `save-view` line failed.
- **`improv define` and `add-derived` refuse an input measure.** `define 100
  "Price = 1"` dropped the cells typed or imported there, and for a measure
  bound to a Postgres table the next structural change set the table's column
  to NULL. The TUI, improv-server and pg_improv refuse it too. Give the
  formula an id and a name of its own.

#### improv-server
- **A formula typed over an input measure is refused by the server** (`Price =
  1` in the web GUI's `Name = formula` line, or a PUT with a formula). It used
  to turn the input into a derived measure and delete its cells; for a measure
  bound to a Postgres table it set the table's column to NULL. The answer is
  now 400, "'Price' is an input measure", as in the terminal UI.
- **Undo in the web GUI and on improv-server no longer erases what other
  people built or typed.** Undoing a structural change (an added item, a
  deleted measure) restored the whole structure from before it, so one Ctrl+Z
  also removed the measures, items and cells others had added since. It is now
  refused (409, "the model's structure changed since") when another session or
  program changed the structure after it, and when it would remove a cell set
  since, such as one a colleague typed in the measure you added. Undoing an
  edit of a cell that someone else had changed since put back the value from
  before both; that cell now keeps their value, and the message says so
  ("undone, but for 1 cell changed since"). Redo follows the same rules.
- **Formulas with `REDUCE`, `SCAN` or `FIXPOINT` are shown, and can be
  redefined, in the web GUI and on improv-server.** The server took the values
  such a formula names for measures the caller may not see, on every model: it
  left the formula out and answered a change with 403. In pg_improv a role
  that access policies restrict had the same, and `improv policy lint`
  reported a hidden measure that does not exist.
- **Enum cells can be edited in the web GUI and on improv-server.** Every
  value was refused with "this measure holds enum indexes"; a whole number is
  now the index it names.
- **improv-server's older write routes check a value's type.** `POST
  /v1/measures/{id}/cells` and `/eval` with `"persist": true` accepted a
  number for a Boolean or date measure; on a Postgres model every later
  request then failed ("5 is not a boolean value") and the model could not be
  opened. They now refuse it (400), and refuse to write a measure that SQL or
  a function fills, as `/v1/cells` does.
- **improv-server no longer undoes what SQL writes to a bound table.** On a
  model whose measure is bound to a Postgres table, one write through `POST
  /v1/measures/{id}/cells` or `/eval` with `"persist": true` wrote every bound
  cell back as the server had last read it, reverting all newer rows of the
  table. Such a write now saves its own cells only. An edit in the web GUI (or
  its undo) of a cell whose row SQL had changed overwrote it after one hidden
  retry; it is now refused (409), and the server reads the model again. **If
  you run improv-server on a model with bound tables, check those tables for
  values that went back.**
- **improv-server shows rows SQL changed in a bound table.** Windows, totals
  and change streams kept the old values until some program saved the model.
  With pg_improv 0.15 or later the server now follows its notifications, as
  the desktop GUI does, on two more database connections. On a plain catalog
  nothing announces such a change: see [Bound Postgres
  tables](https://gburd.github.io/improv/server.html#bound-postgres-tables).
- **Undo restores a cell that one batch set twice.** When a batch sent to
  `POST /v1/cells` named the same cell more than once, its undo left the
  batch's second to last value there. It now restores what the cell held
  before the batch.
- **Changing a shared view no longer drops the parts you cannot see.** Under
  access policies, a user of improv-server who saved a view someone else had
  made removed the matrices, page items and filter items hidden from them, for
  everyone, and could not rename such a view at all (404). Those parts now
  stay.
- **improv-server's memory no longer grows with every page load.** Undo
  history was kept for each session until the server stopped, and a session is
  one page load, so a busy or hostile client could fill the memory (about 4 MB
  for each 10,000-cell batch). The server now keeps, for each caller, the 100
  sessions used last and at most 500,000 cells of undo steps; the oldest steps
  go first.
- **Edits that recalculate many cells no longer fill improv-server's memory.**
  The server keeps recent changes so that a client can resume its stream, and
  counted changes, not cells: one-cell edits that each recalculated 90,000
  cells took about 6 MB apiece, up to 1,024 of them. It now keeps at most
  200,000 changed cells; a client that is further behind, or a single larger
  change, gets a reload.
- **Opening a large model with access policies no longer exhausts
  improv-server's memory.** `GET /v1/capabilities`, which the GUIs ask for on
  every connect, listed every cell of each input measure's grid, filled or
  not: 600 MB for a grid of 4 million cells, while every other request waited.
  It now looks at one cell of each kind the policies can tell apart.
- **A batch of edits reads the access policies once on improv-server**, not
  once for each edit: on a Postgres model a 10,000-cell batch made 20,000
  round trips for it.
- **improv-server stops cleanly when it serves a Postgres model.** On SIGTERM
  or Ctrl-C it aborted with "Cannot start a runtime from within a runtime"
  (exit status 134, sometimes a core file), so every `docker stop` and
  `systemctl stop` was reported as a crash; no data was lost.  With any
  store, a request that was stuck (behind another program's database lock,
  say) also kept the server from stopping at all.  It now exits with status
  0, within three seconds.
- **A 408 from improv-server means that nothing was written.** A write that
  ran out of time was answered 408 and could still land later, so a client
  that tried again applied it twice.  A write now either begins before the
  30 seconds are over and is answered with what it did, or does not happen.
  A request answered 408 also counts among the 64 in flight until its work
  has ended; before, slow requests could pile up to 512 blocked threads.
  `/health` and `/openapi.json` no longer wait for a slot.
- **A scheduled function that fails is reported, and no longer holds up
  edits, on improv-server.** `last_error` in `/v1/scheduler/status` stayed
  null, the function ran again on every tick, and every write waited while it
  ran, up to 5 seconds for each cell.  The status now names each failing
  measure and why until it succeeds, a failed refresh is tried again after a
  minute, and edits go through while functions run.
- **A change made while a client connects to `/v1/changes` is announced.** It
  could be missed until the next change.

#### pg_improv
- **pg_improv: results no longer depend on the writer's date and time
  settings.** In `trigger` and `commit` modes, and in `improv.recalc`, a
  model read its tables under the settings of whoever wrote. A session with
  another `DateStyle`, `TimeZone` or `extra_float_digits` then named the same
  `date`, `timestamptz` or `float8` dimension value differently: its write
  added a second item and left the old result row, so totals counted the row
  twice, and a `date` measure could move by a day. Every read now uses ISO
  dates, UTC and full precision, as the sync worker always did. If writers
  with other settings have used a `trigger` or `commit` model, run
  `improv.recalc('<model>')` once after the update to remove the rows under
  the old names.
- **pg_improv: `TRUNCATE ... CASCADE` reaches a `commit`-mode model.** The
  recompute at COMMIT was skipped after a `TRUNCATE` with `CASCADE`, whether
  it named a bound table or reached one through a foreign key, so the
  results kept every deleted row until the next write.
- **pg_improv on PostgreSQL 19: large new models no longer stall.** After a
  full recompute the extension checks that each result row names an item the
  model has. PostgreSQL 19 planned that check, for a measure with one
  dimension, as a loop over every pair of row and item: 26 s for 40,000 new
  items, four times as long for twice as many. It ran in `improv.recalc`,
  `improv.set_sync_mode` and the sync worker, which served no other model
  meanwhile. The check now takes time in proportion to the items on every
  supported version.
- **pg_improv: dropping a bound table no longer blocks every other model.**
  After `DROP TABLE` on a table that a `logical` model binds, no one in the
  database could bind a measure, change a sync mode, or drop a model:
  each failed with `syntax error at or near "16663"`. Only the model that
  lost its table is affected now. `improv.status` and `improv.recalc` say
  that the table was dropped and what to do, and the model can still change
  mode, lose the measure, and be dropped.
- **pg_improv: an accented letter no longer stops sync in a `LATIN1` or
  `SQL_ASCII` database.** One value that was not UTF-8, in any column of any
  published table, made the shared slot unreadable, so every `logical` model
  in the database stopped until the slot was dropped by hand. Now only a
  model that binds the column with that value fails, and says so.
  `improv.create_model` warns when the database is not `UTF8`.
- **pg_improv: writes to a partition by name reach `trigger` mode.** A
  statement that named a partition of a bound table (`INSERT INTO
  sales_2026`, or a `COPY` into it) fired no sync trigger, so the results
  missed it. Entering `trigger` mode now puts the triggers on the partitions
  too; for a model already in `trigger` mode, run
  `improv.set_sync_mode('<model>', 'trigger')` once. The guide's new section
  on partitioned tables says what each mode sees of `ATTACH`, `DETACH` and
  `TRUNCATE` of a partition.
- **pg_improv: a table with inheritance children is refused outside `manual`
  mode.** Changes to the rows of an `INHERITS` child were missed without an
  error: in `logical` mode all of them, in `trigger` and `commit` modes
  those that named the child. Binding such a table, or switching its model's
  mode, now fails with the reason. A model already in that state keeps
  running as before, and `improv.status` reports it in `last_error`.
- **pg_improv: a `real` column has the same value in every mode.** The sync
  worker read `0.1` in a `real` column as 0.1, while a load of the table
  reads the `real`'s own value, 0.10000000149011612. A cell therefore
  changed when the model was rebuilt (a restart, a `define`, `recalc`), and
  `Price = 0.1` could change from true to false. The worker now reads what a
  load reads, in `sum`, `avg`, `min` and `max` too.
- **pg_improv: `improv.cells` and `improv.what_if` work on a standby.** Both
  failed there with `cannot assign TransactionIds during recovery`, although
  they write nothing. On a primary they no longer use up a transaction id.
- **pg_improv: one open transaction no longer stops every model's sync.**
  The sync worker waited without limit for a lock on one model, so a
  transaction left open after `improv.recalc`, by any model's owner, froze
  every `logical` model in the database, and `improv.status` showed no error.
  The worker now waits 1 s, reports `canceling statement due to lock timeout`
  for that model, retries it, and keeps the others current.
- **pg_improv: a long transaction no longer trips `improv.max_slot_lag`.**
  Any transaction left open while 4 GB of WAL was written (a nightly job, in
  any database of the server) made the worker drop its slot although it was
  not behind. It then could not make a new one until that transaction ended,
  so every `logical` model stopped without an error. The setting now measures
  how far the worker is behind; `max_slot_wal_keep_size` still caps the WAL
  itself. When a new slot has to wait for open transactions,
  `improv.status` says so.
- **pg_improv: sync recovers from a dropped publication.** When
  `improv_db` was dropped and a bound table written before the sync worker
  made it again, that write could not be decoded. On Postgres 15 to 17 no
  `logical` model then followed its tables again until the replication slot
  was dropped by hand; `improv.sync_publication()`, the runbook's cure, did
  not help. On 18 and later the write was skipped without an error, and the
  results stayed wrong. The worker now makes a new slot when the publication
  was replaced, or when it cannot read the slot ten times in a row, and
  rebuilds every model.
- **pg_improv: changing a model in use no longer deadlocks with its
  writers.** `improv.set_sync_mode` and `improv.drop_model` on a model in
  `trigger` mode locked the model before its tables, the reverse of what a
  writer does, so on a busy table most calls and many writes failed with
  `deadlock detected`. The tables are locked first now, and the call waits
  for the writes in progress. In `commit` mode, a write whose COMMIT waited
  while the model was dropped is no longer rolled back.
- **pg_improv: one damaged cell no longer stops a model.** 0.15.0 could
  store a cell of `improv.cell` that its measure cannot have: a number that
  is not finite, as null, or a number in a true/false or a date measure.
  `improv.recalc` and every sync mode then refused the whole model with
  `null is not a number value`. Such a cell is now an error in itself,
  `#NUM!` or `#VALUE!`, as in the GUI and the CLI. The results that read it
  have no row, since a result column holds no errors, and all others are
  computed. Set or clear the cell to repair it.
- **pg_improv: how to restore with several jobs.** `pg_restore -j 2` or more
  in one step loses the models' items, measures and bindings, because the
  extension's foreign keys exist before its rows load. The README said that
  `pg_restore` brings models back without naming this exception. The backup
  runbook now has a parallel procedure that keeps them, and the repair for a
  database already restored that way; `tests/txn.sh` runs both.

#### DuckDB
- **DuckDB: `improv()` reads the database it is called in.** With two
  databases open in one process (two files in a notebook, `.open` in the
  DuckDB CLI, two `:memory:` databases), `improv()` in the second one read
  the first one's tables: another table's numbers, or "table does not
  exist".  Each database now has its own connections.
- **DuckDB: `improv()` reads one version of its source.** It reads the
  columns, each category's items and each input with separate queries, and
  while another session was writing, those could see different versions of
  the table: revenue from the old price and the new quantity, or a query
  that failed with "index out of bounds" for an item just inserted.  They
  now run in one transaction.
- **DuckDB: `improv()` reads its source as your session would.** It ignored
  `USE`, so after `USE s2` the source `sales` was still `main.sales`, and it
  ignored `SET TimeZone`, so a `TIMESTAMPTZ` could be counted on another day
  than in the same SQL.  It now takes over the session's schema, time zone
  and calendar, `file_search_path`, `integer_division` and
  `ieee_floating_point_ops`.  **Results change** for a session that had set
  one of these.  `TEMP` tables and variables (`getvariable`) still do not
  reach the source; the guide says what happens then.
- **DuckDB: `improv_calc` works on text and boolean columns with NULLs.** One
  NULL in such a column failed the whole query ("UPPER argument 1 must be
  Text, got Number"), because a missing input counted as a number.  It now
  has no type: the row's result is NULL where it depends on the input, and
  `COALESCE(name, "none")` is "none".
- **DuckDB: `improv_calc` accepts NaN and infinity.** One of them in a column
  failed the whole query ("inputs are not valid JSON"), because DuckDB's
  `json_object` writes `NaN` and `Infinity`, which JSON does not have.  They
  are now numbers, as in `improv()`: `x` gives the value back, and arithmetic
  on it is `#NUM!` (NULL from `improv_calc`).
- **DuckDB: `improv_calc` with NULL `inputs` is NULL.** `improv_calc('1+1', i)`
  was 2 where the column `i` was NULL, though `improv_calc('1+1', NULL)` was
  NULL, and DuckDB 2.0 dropped rows from a join that 1.5.6 kept.  Both
  functions now return NULL when either argument is NULL.  **Results change**
  for a formula that needs no inputs and is given NULL: leave `inputs` out.
- **DuckDB: `improv()` tells the planner how many rows it returns.** DuckDB
  assumed about one, so a join with a small table was built around the
  model's rows instead of the small table's.
- **DuckDB: an error in the data names its line of the model.** A value that
  could not be read (text where the source casts to a number) gave DuckDB's
  message alone, with "Error code 1: Unknown error code" after it.  It now
  begins with the model line and the name of the input or category.
- **DuckDB: a way to let the file go.** After `LOAD improv` a database stays
  open until the process ends: a notebook that closes its file and connects
  to it again waits forever, and a copy of the database file alone misses
  what is still in the `.wal`.  DuckDB's extension API leaves no complete
  fix.  `IMPROV_DUCKDB_POOL=0`, which was ignored, now opens no connections,
  so the file closes as usual for anyone who uses `improv_calc` and not
  `improv()`.  The guide describes the rest, with `CHECKPOINT` before a copy.
- **DuckDB: a model over another model no longer hangs.** A source that uses
  `improv()` itself (a view over a model) needs a second connection while it
  holds the first.  On one core there was only one, and with as many callers
  as connections each could hold one and wait for another; both waited
  forever.  There are now at least two connections, a call inside another one
  goes first, and when no connection can come back the call fails and names
  `IMPROV_DUCKDB_POOL`, the setting to raise.
- **DuckDB: table names like `from_erp`, and comments in a source.** On
  DuckDB 1.5.6 a source named `from_...`, `with_...` or `values_...` was
  taken for a query and failed with a syntax error.  On every version a
  query that began or ended with a comment failed, and a comment after a
  table name (`sales -- all rows`) gave `PREV` the rows' order in the table
  instead of the items' order.
- **DuckDB: `SET default_order = 'DESC'` no longer reverses a model.** It
  turned every category's items around, so running totals, growth and
  `LAST` were computed backwards.
- **DuckDB: no more "index out of bounds" from `improv()`.** A category
  column with equal values that print differently (0.0 and -0.0, 1 month and
  30 days) failed that way; each is now an item.  Where an item is still not
  in the list (`b` and `B` in a `NOCASE` column, a source that gives other
  rows each time), the error names the item and the line of the model.
- **DuckDB: `count` counts any column.** `input Orders = order_date count`
  failed with "cannot bind a measure to a column of type DATE", and so did
  enums, UUIDs, and the other types that cannot be an input themselves.  The
  guide now lists `count_distinct` too.

#### Android
- **Android: a workbook that cannot be read is no longer replaced by the
  example.** When a stored workbook failed to load (one unreadable row was
  enough, or a view saved by a later release), opening it saved the example
  model over it and said "Opened". A workbook whose file could not be
  opened at all ran in memory, reported every edit as done, and was gone
  when the app closed. Both now leave the file alone, stay in the library,
  and say what went wrong. A new workbook whose file cannot be made is not
  listed.
- **Android: selecting a cell far down a large sheet no longer crashes.**
  In a sheet 50 columns wide, any cell past row 55 closed the app.
- **Android: a what-if no longer changes the stored values.** Each "+10%"
  tap multiplied every cell of the measure for good, rounded it to two
  decimals (a rate of 0.004 became 0), and could not be undone. A what-if
  now only changes what is shown, computed, and exported. A strip above the
  grid names the measures it covers and has a Reset button; those measures
  take no edits until then. Closing the workbook ends the what-if.
- **Android: a change whose save failed is saved with the next one.** It
  stayed on screen, but nothing wrote it later, so it was missing the next
  time the workbook opened. Closing a workbook now also tries again, and
  says so if the changes are lost.
- **Android: importing a CSV over a formula is refused.** Export and Import
  share one text box, so exporting Revenue and tapping Import turned its
  formula into fixed numbers, with no way back. An import that breaks a
  formula reading the measure now changes nothing; it used to report an
  error and blank every computed cell.
- **Android: a constant formula shows its value.** `Budget = 5` was accepted
  and left every cell of Budget empty. It also turned the input measure into
  a formula with no way back; a formula named after an input measure is now
  refused, as in the TUI. A formula such an edit already left blank shows
  its value once you enter it again.
- **Android: an edit no longer changes cells you did not touch.** A measure
  that does not vary by a category on the rows or columns shows the same
  value for each of its items, and typing in one changed them all. Such an
  edit is now refused; with the category on the page axis it works.
- **Android: a category with a numeric name, such as "2025", works.** Adding
  an item to it failed, and every later category, item, and pivot of that
  session went unsaved, some without a word. A pivot or page choice that
  cannot be saved now says so.
- **Android: a typed value is entered when you go on to something else.**
  Tapping another cell, or anything else but Set or the keyboard's Done key,
  dropped it. Text that is not a number is refused with a message.
- **Android: rows past the 100th and columns past the 50th can be reached.**
  They were left out without a word; the example's six measures reach that
  at 17 items on the rows. A strip above a larger grid now says which part
  it shows, such as "Rows 1 to 100 of 4,000", and has buttons for the rest.
- **Android: moving between cells of a large sheet does less work.** Each
  tap recomputed the statistics over the whole sheet; now only a change or
  another measure does.
- **Android: `NaN` and `Infinity` are refused as cell values**, typed or
  imported. No store can hold them, so one stopped later saves.

#### Packages
- **`improv-gui` from the `.deb` or `.rpm` starts on a minimal system.** The
  packages did not name the X11 and OpenGL libraries it opens at run time, so
  without a full desktop it stopped with `libXcursor.so.1: cannot open shared
  object file`. They now recommend them, and `apt` and `dnf` install them.
- **The release archives and Linux packages no longer carry `improv-cosmic`'s
  man page and completions.** The program itself is not in them; it is built
  from source.

### Security
- **External functions stay within their memory limits.** A WebAssembly
  function could go far past its 64 MiB by growing a table or declaring many
  memories; it now gets one memory of 64 MiB and one table of 65,536 elements,
  and a module with more is refused. In the sandbox of the other languages a
  body could fill the machine's memory with files in `/tmp`, `/home`, `/root`,
  `/dev` or `/`; only `/tmp` and `/dev/shm` can be written now, up to 64 MiB
  each. That size needs bubblewrap 0.7: an older one (RHEL 9 has 0.6.3) still
  runs functions, without it.
- **pg_improv: a role can no longer ask for the names hidden from it.**
  `improv.cell_name`, which the result tables' row-level security called,
  returned the names of items that access policies hide, to the very role
  they are hidden from. It now returns NULL, and nothing else the row-level
  security calls tells a hidden name from one that does not exist. The new
  library alone closes this, also for policies set before the update and for
  restored dumps. **The cost: a role with one or two hidden items in a
  category reads result tables more slowly,** because each row is now
  checked by a function, as it already was with three or more. For a table
  of 1 million rows the design note measured 115 ms before and 158 ms for
  the per-row check with one hidden item (64 ms for the owner), and 126 ms
  and 167 ms with 99 items named in policies (PostgreSQL 17,
  `docs/reviews/2026-11-02-cedar-policies.md`; not measured again for this
  release). Reads by the owner, and by a role nothing is hidden from, are as
  fast as before.
- **pg_improv: a policy change reaches open clients.** `improv.set_policies`
  now moves the model's version, as it does for models in a file or in
  DuckDB, so a client that has the model open is notified and reloads. A
  user who had just lost a measure kept it on screen until something else
  changed. The sync worker rebuilds a `logical` model once after each policy
  change, as after any structural change.
- **pg_improv: an error no longer names other people's data.** A model that
  could not be computed reported why with the item or value at fault, such as
  `duplicate coordinate for measure V: ["Jane Doe"]`, to roles that may not
  read the table: any `improv_user` through `improv.status`, a writer of
  another table of the model in `trigger` and `commit` modes, and a role
  access policies restrict through `improv.cells`. Only a superuser and
  roles that may act as the model's owner read the whole error now; others
  learn that it failed and the kind of error, and the server log has the
  rest. **If you alert on `last_error` as another role,** it is still set
  when a model fails, but grant that role membership in the owner to read
  the text.
- **pg_improv: a refused edit no longer shows a hidden row.** When a table's
  constraint or trigger refused an `improv.set_cells`, `improv.define` or
  `improv.drop_measure` by a role that access policies restrict, the role got
  Postgres's own error. For a `CHECK` or `NOT NULL` that error prints the
  whole row, with measures the policies hide and columns no measure binds.
  The role now gets the kind of failure and its SQLSTATE; the details go to
  the server log, and the owner still sees them. The same holds for what the
  owner's triggers say: a `RAISE NOTICE 'price was %', OLD.price` on the
  bound table reached the role even when its edit went through. Notices,
  warnings and `INFO` messages raised while the change runs as the owner now
  go to the server log only, as far as `log_min_messages` lets them. A role
  that writes the bound table by SQL no longer gets those its model's
  recompute raises.
- **pg_improv: a role that may not redefine a LAMBDA's callers cannot change
  the LAMBDA under another spelling.** With `replace => true`, `'Levy' =
  LAMBDA(…)` and `Levy[Time] = LAMBDA(…)` redefined Levy without the check
  that `Levy = LAMBDA(…)` gets. A hidden measure with the name of a category
  could also be read through a formula where either name fits; such a
  definition is now refused.
- **Passwords stay out of messages and logs.** `improv init` and the TUI's
  "cannot open model" printed the whole database URL, password included.
  improv-server wrote it to its log when a store's policies could not be read
  or its formulas did not build, and its audit log showed a password that
  holds a `/` or a `?`. If a log of yours has one, change that password.
- **Dependency updates** for the advisories published since 0.15.0:
  serde_json 1.0.158 (RUSTSEC-2026-0649, -0650, -0659), zbus 5.19.3
  (RUSTSEC-2026-0724, -0740, -0752) and zvariant 5.15.2 (RUSTSEC-2026-0741), in
  every lockfile; url 2.5.9 in pg_improv's too. The yanked wasmi,
  owned_ttf_parser, serde and pin-project-lite releases are replaced.
- **DuckDB: the source of `improv()` can only be read.** A source text with
  several statements (`sales; DROP TABLE prices; FROM sales`) ran all of them,
  on another connection, so the caller's `ROLLBACK` did not undo them.  An
  application that let its users name the table gave them write access.  A
  source is now one table or one query, and anything else is refused before
  it runs.
- **A formula can no longer read a measure its author may not read, on
  improv-server and in pg_improv.** Under access policies a user who could
  define measures could write `Copy = Salary` and read a hidden Salary through
  the copy: on improv-server whatever hid it, in pg_improv when the policy
  forbade only `ReadCell` on all of Salary. A measure of which the author may
  read no cell is now unknown in their formulas, LAMBDAs and redefinitions.
  Undo and redo on improv-server no longer bring such a formula back after
  the policies changed: the step is refused (403).
  On improv-server, hints ("did you mean …?"), the reason a measure cannot be
  deleted, and cycle errors no longer name hidden measures either.
  **A policy that hides only some cells of a measure still does not keep them
  from a user who may define measures,** because a formula is computed from
  all its cells. `improv policy lint`, which said that such a user could infer
  nothing hidden, now lists those measures: forbid `ReadMeasure` on them, or
  do not permit `DefineMeasure` (see
  [Formulas and hidden cells](docs/src/policies.md#formulas-and-hidden-cells)).
  **If your model has policies, look for measures already defined over a
  hidden one**: they stay readable until they are deleted or forbidden
  (`improv policy lint MODEL --user U` lists, for a user, each readable
  measure that reads a hidden one).
- **Redefining a LAMBDA needs the right to redefine every measure that calls
  it, on improv-server** (403 otherwise), as in pg_improv. A policy that kept
  a user from redefining a measure did not hold when the measure called a
  LAMBDA: the user could change the LAMBDA.
- **A new measure or item no longer takes over a deleted one's permits, on
  improv-server.** Policies name objects by id, and the server gave a new
  object the id after the highest in use, which could be the id of one just
  deleted. A user allowed to read the deleted measure could then read the new
  one. The server now skips every id a policy names.
- **One request can no longer stop improv-server on a model with many
  categories.** The limit on a window's size multiplied item counts without
  checking for overflow. A measure over 16 categories of 16 items has 2^64
  cells, which came out as 0 and passed; the request then ran without end
  while every GUI request waited. A read token was enough to send it. Such a
  window is now refused (400).
- **The change stream checks who may open the model.** Under access policies a
  user in no policy got 403 from every other route of improv-server, but `GET
  /v1/changes` still told them that the model had changed, and when. It now
  answers 403 too, and an open stream ends when its user loses the right.
- **Clients without a token can no longer use up improv-server's memory or
  file descriptors.** One that asked for a response and never read it held
  its connection for good, nothing limited how many it opened, and each
  request for a `--static` file held a whole copy of the file.  A connection
  is now closed when its client takes nothing of a response for 60 seconds;
  the server keeps at most 512 connections open, 384 from one address (a
  reverse proxy counts as one); and static files are sent as they are read.
  See [Limits](docs/src/server.md#limits).
- **A web page can no longer reach an improv-server that has no tokens.** A
  page could point its own domain at 127.0.0.1 (DNS rebinding) and then read
  and change the model through its visitor's browser.  Without tokens the
  server now answers only as `localhost` or an IP address, and refuses any
  other name in `Host` with 403.  **If you reach a server without tokens by a
  host name (`IMPROV_ALLOW_OPEN=1`, a container's service name, Caddy in
  front), use its address, have the proxy send that as `Host`, or give the
  server a token.**  A server with `--tls-cert` is not affected.  A page
  could also press Undo and Redo without any such trick, since a browser
  sends those without asking the server first; without tokens they are now
  refused from other sites' pages.  See
  [Without tokens](docs/src/server.md#without-tokens).
- **One long misspelled name no longer blocks improv-server for everyone.**
  A formula with an unknown name was compared with every name in the model
  for its "did you mean", while all other requests waited: with a name and a
  word of 200,000 characters, until they timed out.  Only words of up to 100
  characters get the hint now, in the desktop and terminal editors too, and
  a new name has at most 500 characters on the server.  Longer names that a
  model already has stay, and what they name can still be edited.
- **The audit log no longer grows with writes over the rate limit.** Each one
  was logged with its 429, so a client without a token could fill the disk.
  They are not logged now; refused writes within the limit still are.
- **A write whose client hangs up is in the audit log.** It was saved but
  not logged, so a client could write unseen by not waiting for the answer.

## [0.15.0] - 2026-11-23

### Added
- **pg_improv supports PostgreSQL 19.** The extension builds, tests, and
  ships for PG 19 alongside 15 to 18 (pgrx 0.19.4); CI runs the full
  per-major gate on 19 and tests pg_upgrade from 18 to 19.
- **The Android app is now a generic multidimensional-workbook app.** It
  opens on a workbook library listing the models stored on the device, with
  create (blank `Period x Department` starter or the `Time x Product x
  Region` example), open, rename, and delete. The ViewModel opens and
  switches the engine between workbook `.db` stores at runtime over an
  Android-free, unit-tested `ModelStore`, so no single engine is pinned for
  the app's life, and nothing in the UI is tied to the sample model: the
  selected coordinate, formula hint, analytics measure, pivot presets, and
  what-if buttons all derive from the open model's own categories and
  measures. The phone keeps the grid as the hero with bottom sheets; the
  tablet/laptop keeps the multi-pane trays, grid, and inspector.
- **A Nix `android` dev shell** (`nix develop .#android`) provides the
  Android SDK (platform 35), NDK r27c, `cargo-ndk`, and the Rust Android
  targets, so the APK builds without a hand-installed SDK.
- **An Android port** (`android/`, contributed by David Gerbino): a new
  `improv_android_ffi` workspace crate exposes the engine to a Jetpack
  Compose app through UniFFI. The engine is unchanged; the crate adapts its
  types across the FFI boundary.  CI builds the debug APK and runs the
  FFI tests on each push.

- **A Windows installer, for x64 and native Arm.** Each release carries
  `improv-X.Y.Z-x64.msi` and `improv-X.Y.Z-arm64.msi` (built with the WiX
  Toolset 7 from the release zip's programs; `packaging/windows/improv.wxs`,
  `ci/windows-msi.ps1`). It installs per user, with no administrator
  prompt, into `%LOCALAPPDATA%\Programs\Improv`: the four programs, the
  README, the licences and the changelog, an **Improv** Start menu entry
  for the GUI, and its `bin` folder on the user's PATH, which uninstalling
  removes again. A newer version upgrades in place, an older one is
  refused, and Settings, Apps shows the icon, publisher, version and home
  page. It is not signed yet, so SmartScreen may warn: check the download
  against `SHA256SUMS` (the installers are in it, signed with cosign) and
  choose More info, Run anyway. Windows on Arm gets native binaries, built
  and tested on GitHub's `windows-11-arm` runner, with their own zip and
  SBOMs. Every tag and dry run installs, upgrades and uninstalls both
  installers on clean runners before anything is published
  (`ci/windows-msi-test.ps1`).
- **Docs: a movie of the web GUI.** `docs/demo/web-movie.sh` records two
  browsers on one improv-server (a login, a pivot, an edit one browser
  sends and the other shows with the server's new Revenue, a refused
  formula, an undo, the Model Browser); the README shows it beside the
  desktop, COSMIC and terminal movies, and the web GUI chapter plays it.
- **DuckDB-hosted models.** A model can live in a DuckDB file:
  `improv init 'duckdb:/srv/plans.duckdb?model=plan'`, then every `improv`
  command, `improv policy` included, works on that target. The file holds
  an `improv` catalog shaped like the Postgres one (categories, items,
  measures, cells, views, LAMBDAs, the meta, the access policies and a
  version per model), any number of models, and saves only what changed.
  DuckDB lets one program at a time write a file, so a second one is
  refused with the holder's name instead of corrupting it. New crate
  `improv_storage_duckdb`, on the bundled DuckDB 2.0 the workspace already
  links; `improv_store` opens it behind its `duckdb` feature. On a
  1M-cell model one cell saves in 14 ms and a load takes 1.1 s.
- **improv-server serves DuckDB-hosted models.** `improv-server
  'duckdb:/srv/plans.duckdb?model=plan'` holds the file from start to exit,
  as the model's one writer: other programs (the CLI, a second server) are
  refused, naming the server, while web GUI and other `/v1` clients edit
  the model live under its access policies, each edit reaching the others
  on `GET /v1/changes`.
- **The web GUI works with a screen reader and the keyboard.** eframe's
  web runner drops egui's accessibility tree, so the web GUI keeps hidden
  ARIA elements inside its canvas in step with it (never drawn: the
  screenshot golden is unchanged). The worksheet grid is an ARIA grid
  whose cells are announced with their row and column headers and value.
  Tab reaches it at a cursor cell that the arrows, Home and End move,
  and Enter or typing edits the cell. Tab also reaches the tiles (Enter
  opens Move to…), the formulas and the menus, and a screen reader's
  "activate" runs a menu row. The status bar is a live region and a
  formula error an alert. Not yet tried with a real screen reader (the
  checks read Chromium's accessibility tree), and a field's text cannot
  be read back while typing. See the web GUI guide, "Accessibility".
- **improv-cosmic on Windows: rich copy and paste, and drag and drop with
  other applications.** libcosmic's Windows clipboard keeps one string and
  does no drag and drop, so improv-cosmic does these itself on Windows. Ctrl+C
  writes the range as text (tab-separated) and as an HTML table
  ("HTML Format") together, so Word and Excel paste a table. Ctrl+V reads
  the HTML when the clipboard has it, else the text. Text or a table dragged
  from another application onto a cell pastes there as one change; a
  dropped model file still opens. A range dragged out (press inside the
  selection and drag) carries the same text and table. Tested in-process
  on Windows 11 arm64. Not yet checked by hand: a real drag between two
  applications on an interactive desktop. Until that checklist is run
  (`docs/reviews/patches/window_clipboard-windows-formats.md`), these stay
  Windows release blockers.
- **improv-cosmic release builds replace libcosmic's one GPL file.**
  libcosmic's `src/localize.rs` (its translations loader) says
  GPL-3.0-only, while the rest of libcosmic is MPL-2.0. Until
  [pop-os/libcosmic#1500](https://github.com/pop-os/libcosmic/issues/1500)
  is answered, a release build (`crates/gui_cosmic/release/build.sh`, and
  the Solnix build) vendors libcosmic with that file replaced by Improv's
  own MIT OR Apache-2.0 implementation. Developer builds are unchanged.
- **A licence scan of the vendored crates' files.** CI reads every
  vendored file's `SPDX-License-Identifier` headers, for the root and for
  improv-cosmic, and fails on GPL or AGPL, and on an LGPL file that is
  not listed or differs from its upstream crate. The policy, in
  CONTRIBUTING.md ("Licences of dependencies"): Improv links LGPL code
  unmodified, and any change we make to it is offered upstream under that
  licence. Listed today: 18 LGPL-2.1-or-later KDE Wayland protocol
  descriptions inside two MIT crates.

### Changed
- **Dependencies refreshed.** The workspace, fuzz, and DuckDB extension
  lockfiles take the current compatible releases (including the pgrx 0.19.4
  security update, CVE-2026-6460); the property-test engine moves to
  hegeltest 0.54. The COSMIC GUI keeps its pinned graph.
- **The workspace, the DuckDB extension and the COSMIC GUI move to
  0.15.0,** to match pg_improv (which led with its 0.14.0->0.15.0 catalog
  upgrade). All components of a release carry one version again.

- **An Improv icon.** A worksheet with a pivot arrow, in NeXTSTEP's four
  grays (`crates/gui/assets/icon/improv.svg`; `make-icons.sh` renders
  the PNG and the 16 to 256 px `.ico` from it). The desktop GUI's window
  shows it on every platform in place of eframe's default, and the four
  Windows binaries carry it, with version information (product, company,
  description and version in a file's Properties), through a build script
  shared by the four crates (`packaging/windows/resource.rs`, on
  `winresource` 0.1.34, a Windows-host build dependency only).
- **improv-gui is a Windows GUI program.** Started from the Start menu or
  Explorer it no longer opens a console window beside its own. Started
  from a terminal, it attaches to that terminal's console until its window
  is up, so `--help`, `--version` and a model that fails to open still
  print there; a pipe or a redirection (`improv-gui --version | more`)
  receives them too. PowerShell does not wait for a GUI program, so
  `$v = improv-gui --version` captures nothing: pipe it instead.
- **improv-cosmic: a copied range's HTML marks its headers.** The row and
  column labels are `<th>` cells, and a paste skips `<th>` cells, so a
  range copied from improv-cosmic pastes back as its values, not offset by
  its labels, on every platform.
- **A native client for improv-server.** `improv_client::remote` (the
  `remote` feature) is the model service over the server's `/v1` API
  for programs outside a browser: a bearer token, requests in order on a
  thread of their own, and the change stream (`/v1/changes`) followed
  and resumed after a dropped connection. `https://` is always verified,
  against the operating system's CAs or `?sslrootcert=FILE`; `http://`
  is refused to any host but this machine, redirects are not followed,
  and a certificate error names the problem. `Request::Capabilities`
  (`GET /v1/capabilities`) joins the model service's requests.
- **The desktop GUI opens server models.** `improv-gui
  https://host[:port]` (or `http://` on this machine, or
  `?sslrootcert=FILE` for a private CA) runs the web GUI's worksheets
  natively, in the NeXT look, as the user `IMPROV_API_TOKEN` names (else
  the window asks): what the server's policies hide is absent, derived
  cells are the server's, and changes made elsewhere show as they
  happen. Both GUIs now grey out what the user may not do, from the
  server's capabilities (menus, the Model Browser's buttons, formula
  lines, cells), and show every refusal on the status line. A server
  model is a reduced view for now: the web GUI's commands, without the
  desktop's graphs, printing, Inspector, Format panel or CSV wizard; the
  title bar says `(server view)`, and those commands are greyed.
- **The TUI opens server models.** `improv-tui https://host` shows one
  measure's grid over the server's `/v1` API, as the token's user, with
  pages, pivoting, cell edits and undo on the server; a cell the user may
  not edit says so, a refusal says why, and other writers' changes
  redraw as they arrive. The token comes from `IMPROV_API_TOKEN` or a
  prompt.
- **pg_improv 0.15.0: live updates.** A transaction that moves a model's
  version or applies its inputs or writes its results (the sync worker,
  trigger and commit modes, `improv.recalc`) sends `NOTIFY improv_<model
  id>, '<tx>.<data_gen>'` at its commit: two numbers and nothing else,
  since any role may `LISTEN`. A rolled-back transaction or savepoint
  and a prepared one send nothing. `ALTER EXTENSION pg_improv UPDATE`
  (`pg_improv--0.14.0--0.15.0.sql`) adds the version trigger and
  `improv.stale.data_gen`; no existing value changes.

- **The GUI and the TUI follow a Postgres model live.** On a
  `postgres://` model under pg_improv 0.15 the desktop GUI and the TUI
  `LISTEN` for its notifications on a second connection, in place of the
  GUI's two-second probe and the TUI's check on every key. Another
  program's `UPDATE` of a bound table shows by itself: the window
  re-reads the input cells (at most once a second; about 220 ms at
  100,000 cells, off the UI thread) and takes in those that differ,
  recomputed, when nothing in it is unsaved, and never overwrites an
  unsaved edit. A structural change or another program's save still
  offers Reload (GUI) or says so (TUI, now without a key). A database
  without the notifications is polled as before.
  `improv_store::Store::listen` and `improv_storage_pg::{Listener, Heard}`
  are the API.

### Fixed

- **Mentat 1.20.0: a long-lived store sees other programs' writes.** The
  stale-handle workaround (a reopen before each write when another program
  had committed) is gone: Mentat now notices another connection's commits
  itself and re-reads its ids, schema and caches, so a GUI or the server
  writing after the CLI no longer risks reusing its ids. The test that
  caught the data loss stays. Storage timings are unchanged
  (`docs/reviews/2026-11-09-mentat-1.20-upgrade.md`).

### Security
- **url 2.5.9** closes RUSTSEC-2026-0592, a stack overflow in
  `Url::origin()` on deeply nested `blob:` URLs.

- **cargo-deny: chrono's unmaintained advisory (RUSTSEC-2026-0543) is
  ignored,** with a reason in `deny.toml`. chrono has no safe upgrade or
  drop-in replacement, and an unmaintained advisory is not a
  vulnerability.
- **Bundled SQLite 3.54.1 (RUSTSEC-2026-0459, CVE-2026-119375).** SQLite
  before 3.54.0 could return uninitialized memory when it opened a
  database together with a `-wal` file of a different page size, so a
  crafted model file and its `-wal` could make queries return, and a save
  write back, stale bytes of the program's memory. Mentat 1.20.0 (`mentatdb`)
  and rusqlite 0.41 bundle the fixed SQLite; every Improv binary that opens
  a model file or a SQL source (the CLI, TUI, GUIs and improv-server)
  carries it.

## [0.14.0] - 2026-11-08

The release that encrypts every connection off the machine. Every Improv
connection to Postgres (the CLI, TUI, GUIs and improv-server on a
`postgres://` model, and SQL data sources) uses TLS to a host off the
machine, by rustls, and verifies the server's certificate; `sslmode`
`require` checks the name too, stricter than libpq, and `prefer` never
falls back to cleartext off the machine. improv-server serves HTTPS with
`--tls-cert`/`--tls-key`, and with API tokens it refuses plain HTTP off
loopback unless `IMPROV_ALLOW_PLAIN=1`: a breaking change for containers
that publish the port and send tokens over plain HTTP (see Changed for
the one-line fix). pg_improv 0.14.0 changes only its library: the sync
worker now reports a REVOKE from a model's owner clearly every time. The
docs gain a movie of the COSMIC GUI.

### Added

- **Docs: a movie of the COSMIC GUI.** `docs/demo/cosmic-movie.sh`
  records improv-cosmic as `gui-movie.sh` records improv-gui; the README
  shows both GUIs' movies, and the COSMIC chapter plays it.
- **TLS to Postgres.** Every Improv connection to Postgres (a
  `postgres://` model in the CLI, TUI, GUIs and improv-server, and SQL
  data sources) uses TLS, by rustls, to any host off the machine, and
  verifies the server's certificate: against `sslrootcert=FILE` when
  given, else the operating system's CAs. `sslmode` takes `disable`,
  `prefer` (the default), `require`, `verify-ca` and `verify-full`.
  `require` checks the certificate and the name, as `verify-full` does,
  which is stricter than libpq; `verify-ca` (with `sslrootcert`) skips the
  name. Off the host, `prefer` never falls back to cleartext: a server
  without TLS is refused before the user name or password is sent. With
  a password, SCRAM binds to the TLS channel when the server offers it. A
  certificate error names the problem (an unknown CA, the names the
  certificate is valid for, an expiry) and never the connection string.
- **HTTPS in improv-server.** `--tls-cert FILE --tls-key FILE` (PEM)
  serves every connection over TLS 1.2 or 1.3 (rustls), HTTP/1.1 over
  ALPN; a plain-HTTP client is dropped, and the handshake gets the header
  read timeout. The server logs `listening on <addr> (TLS)`.

### Changed

- **Breaking, for containers that publish the port and send tokens over
  plain HTTP.** improv-server with tokens, on an address that is not
  loopback and without `--tls-cert`, now refuses to start, so a bearer
  token never crosses a network in cleartext unless someone opts in. The
  image binds `0.0.0.0` inside the container, so it is affected even
  behind `-p 127.0.0.1:3000:3000`. Fix: add `-e IMPROV_ALLOW_PLAIN=1`
  when the host or a proxy keeps the port off the network, or mount a
  certificate and pass `--tls-cert /tls/cert.pem --tls-key /tls/key.pem`.

- **A Postgres host off the machine now connects, over TLS.** It used to
  be refused ("TLS isn't built into this build") unless the connection
  string said `sslmode=disable`; `sslmode=require` was refused
  everywhere. Both now connect with TLS and a verified certificate.
  `sslmode=disable` still sends cleartext, as before. A server off the
  machine without TLS, or whose certificate the system's CAs do not know,
  is refused: add `sslrootcert=FILE`, or turn on `ssl` in Postgres.

### Fixed

- **pg_improv: a REVOKE from a model's owner now gives the clear error in
  logical mode, every time.** The sync worker checked the owner's
  privileges against a catalog cache that could predate the REVOKE, so
  the check passed, and the read failed with a bare "permission denied
  for table ..." instead of naming the owner and the columns. The check
  now applies other sessions' committed catalog changes first.

## [0.13.0] - 2026-11-06

The release that adds access control and new front ends. A model can
carry access policies, written in Cedar, that say per user, role and
group which measures, items and cells each may see and edit: the HTTP
server enforces them on every route, and pg_improv 0.13.0 enforces them
inside Postgres, with row-level security on the result tables (a 1M-row
read by a restricted role costs about 2.6x the owner's, down from 16x in
the first build) and an `improv_reader` role for restricted users. The
GUI runs in a browser (`crates/gui_web`, served by improv-server, with
live changes over SSE), and `improv-cosmic` is a first COSMIC desktop GUI
(a preview). The NeXTSTEP GUI gains Lotus Improv 1.0's menus, color
graphs, the Inspector and Format panels, printing, context help and
structured selection. Every dependency moves to its newest release,
including Mentat 1.19.1, differential-dataflow 0.26, pgrx 0.19.3 and a
bundled DuckDB 2.0. Two data-loss bugs are fixed: a long-lived Mentat
handle could reuse another program's ids, and `ALTER EXTENSION pg_improv
UPDATE` could deadlock with the sync worker. Known regression: an edit at
the root of a very wide or deep model (about 2,000 measures) is up to
1.34x slower than 0.12.2, in timely 0.32's progress tracking; most other
paths are faster.

### Added

- **Docs: console movies, slower and narrated.** The TUI and pg_improv
  movies are re-recorded, and there are new ones of access policies in
  Postgres, the CLI, improv-server's change stream and the DuckDB
  extension. Each pauses on its results and says what it is about to do
  (a `# ...` or `-- ...` line at the prompt, a caption under the TUI), and
  plays as an MP4 with a GIF fallback. `docs/demo/README.md` lists the
  scripts that re-record them.
- **The HTTP API a GUI drives (I2).** `improv-server` serves, under
  `/v1`: the visible structure (`GET /v1/structure`: categories and
  items in grid order, measures with formulas as typed, LAMBDAs, views),
  windows of cells computed by the server (`POST
  /v1/measures/{id}/window`), cell edit batches that apply whole or not
  at all and name the failing edit (`POST /v1/cells`), measures defined,
  redefined, renamed, formatted and deleted with formula errors located
  in the text (`POST`, `PUT`, `DELETE /v1/measures`), categories, items
  and views added, renamed and deleted, undo and redo per client session
  (`x-improv-session`), and `GET /v1/changes`, a Server-Sent Events
  stream of the changed cells that resumes with `?since=`. Values are
  typed (numbers, booleans, text, dates). Every route asks one policy
  hook, so a hidden measure, item or cell will be absent from every
  answer once Cedar policies plug in; today it allows what the token's
  scope allows. A cell edit never conflicts with another writer's: the
  server reloads and applies it. `docs/openapi.json`, the HTTP reference
  and `server.md` describe them.
- **The web GUI (I2).** `crates/gui_web` is the GUI in a browser: the
  desktop's NeXT worksheet drawn by egui into a WebGL canvas, over
  `improv-server`'s `/v1` API. `crates/gui_web/build.sh` builds it, and
  `improv-server MODEL --static DIR` serves it. It has a login panel
  (the token is held in memory), worksheet windows, pivoting by dragging
  category tiles, page items, cell edits, the formula pane with
  autocomplete and located errors, the main menu, views, undo per
  session, the model browser, and live updates from the change stream,
  resuming after a dropped connection. It computes nothing itself:
  every derived cell is the server's. It is not yet screen-reader
  accessible (eframe's web runner drops AccessKit). See
  `docs/src/web-gui.md`.
- **Change streams are bounded.** At most `IMPROV_MAX_STREAMS` (default
  256) `/v1/changes` streams are open at once, 8 per caller, with 429
  past either. A stream outlives the 30 s request limit and takes no
  in-flight slot, so open streams never hold up other requests. One task
  reads the store's high-water mark every 0.5 s for all of them, where
  each stream used to read it itself.
- **GUI: Edit ▸ Copy and Paste (Ctrl+C, Ctrl+V).** Copy puts the
  worksheet's selection on the clipboard as tab-separated text, as the
  cells show; Paste writes such text into an input measure from the
  cursor, all or nothing (a value the cell refuses refuses the paste), as
  one undo step. Improv 1.0's Edit menu had both (Command-c, Command-v).
- **GUI: Edit ▸ Select All (Ctrl+A).** Selects the whole worksheet, for
  Copy and the status bar's Sum; NeXTSTEP reserves Command-a for it.
- **GUI: formula status indicators.** Each formula row shows Improv's
  status indicator between its enable box and its number: a check when it
  checks with no errors, a cross when it has one (the error is described
  under the row). Screen readers hear "Formula Revenue checks".
- **GUI: the Inspector and the Format panel (fidelity gap 9).** Edit ▸
  Inspector… is Improv's multiform Inspector, a pop-up over Grid (Show Grid
  Lines, Lines In Cell Area / Item Area / Both), Layout (the Hidden Items
  marker) and Formulas (Show Errors In Line), with OK and Revert. Format ▸
  Format Panel… (Ctrl+Shift+F) has Number (General or Specific decimal
  places, Commas) and Alignment (Smart, Left, Center, Right) over a
  sample, applied by Set. Both follow the focused worksheet.
- **GUI: Print…, Page Layout… and Report Layout… (fidelity gap 11).**
  Print… (Ctrl+P) prints the focused worksheet as it shows, paged with
  the item names repeated, with Copies, a page range and Print Selected
  Data Only: to CUPS's `lp` or BSD `lpr` (PDF to CUPS, PostScript to
  illumos's LP and `lpr`), through the Windows print dialog, or saved as
  PDF or PostScript. Format ▸ Page Layout… sets the paper (Letter, Legal,
  A4), orientation and scale; Format ▸ Report Layout… the header and
  footer with Improv's markers (`<Date>`, `<Page #>`, …), the first page
  number, the page order and the content (data, formulas).
- **GUI: Edit ▸ Cut and File ▸ Close (fidelity gap 8).** Cut (Ctrl+X)
  copies the selection and clears its input cells as one undo step. Close
  (Ctrl+Shift+W, Improv's) closes the model to an empty desk, warning
  first about unsaved edits as Quit does. View ▸ Close Window takes
  NeXTSTEP's Ctrl+W.
- **GUI: context help (fidelity gap 12).** Info ▸ Context Help… (Ctrl+?)
  opens a Help window on the page for the window in front; Info ▸ Point
  for Help turns the pointer into a question mark, and the next click
  opens the page for what it lands on (the menu, a panel, a worksheet's
  tiles, grid or formulas) without acting on it. Each page links to its
  section of the user guide.
- **GUI: structured selection (fidelity gap 13).** A click on an item's
  heading selects the item and its cells (an outer item on a stacked axis
  selects its group); Shift+click extends. Edit ▸ Select Items Only
  (Ctrl+[) keeps the item names, so Copy copies them and Cut only copies;
  Select Cells Only (Ctrl+]) keeps the cells. Improv 1.0's Edit menu had
  both.

- **Access policies, in Cedar.** A model can carry policies, written in
  [Cedar](https://www.cedarpolicy.com), that say per user, role and group
  who may see and change which measures, items, cells, categories and
  views. A model without policies is unrestricted, as before. With them,
  the default is deny, a forbid wins, and an evaluation error denies.
  New: the `improv_policy` crate (the schema, the evaluator with an exact
  per-session decision cache, five templates, and a lint for what totals
  reveal); `improv policy validate|set|show|clear|check|template|lint`
  (`improv-policy(1)`); the guide's
  [Access Policies](docs/src/policies.md) chapter. A Mentat file stores
  them in four new `:policy/*` attributes, apart from the model. 0.12
  opens such a file, ignores them and keeps them (checked against the
  v0.12.2 binary)
  ([the design](docs/reviews/2026-11-02-cedar-policies.md)). New
  dependency: `cedar-policy` 4.14.0 (Apache-2.0), pinned exactly.
- **`improv-cosmic`, a COSMIC desktop GUI (preview).** A second desktop
  GUI on libcosmic (System76's toolkit, on iced), beside the NeXTSTEP-style
  `improv-gui`, over the same models (a store file or
  `postgres://…?model=`). It follows the desktop's COSMIC theme and accent,
  and opens, saves and prints through the XDG portals. A grid drawn only
  where it is in view (10^6 cells), keyboard movement and ranges, typed
  cell entry, the numbered formula list with located errors and
  completion, pivoting by dragging category tiles, saved views, charts in
  the theme's colors, copy and paste of ranges as TSV and HTML, and undo.
  The model loads, recalculates and saves on a thread of its own behind a
  model-service interface (a remote one can follow). Its own Cargo
  workspace, `crates/gui_cosmic`; built and run on Linux, FreeBSD and
  illumos (Solnix, in a COSMIC session), and built on Windows (no
  accessibility there yet; rich copy and drag and drop wait on libcosmic).
  Guide: [The COSMIC Desktop GUI](docs/src/cosmic-gui.md);
  `improv-cosmic(1)`; design note `docs/reviews/2026-11-02-cosmic-gui.md`.
- **`improv-server` enforces a model's access policies** on every route.
  The caller is the Cedar user its token names. A measure, item or cell
  it may not read is absent from every answer (lists, cells, windows,
  what-ifs, `/nl/parse`, the change stream, the scheduler's status), and
  a route about a hidden measure answers as for one that does not exist.
  Edits are checked cell by cell. Derived values are computed over all
  the data, then filtered. A change to the policies is seen by the next
  request, and policies that no longer validate refuse every request.
  New: `GET /v1/capabilities`, what the caller may do, for a GUI to grey
  out the rest. `GET /v1/model` is refused (403) for a model with
  policies.
- **GUI on illumos: `ci/solnix-gui.sh`.** Builds and tests `improv-gui`
  on Solnix the way Solnix builds its COSMIC applications: vendored crates,
  Solnix's illumos fixups, and glutin's illumos patch
  (`docs/reviews/patches/glutin-illumos.patch`, to be sent upstream),
  `--locked --offline`. The guide's GUI page has a Platforms section.
- **pg_improv 0.13.0 enforces a model's access policies** in the
  database, for psql and every other client. `improv.set_policies`,
  `improv.policies` and `improv.explain_access` set, show and explain
  them; `improv policy set|show|clear postgres://…?model=` use them. The
  Cedar user is the current role and its roles every role whose
  privileges it has. The owner, roles that may act as it and superusers
  are never restricted, so no policy locks the owner out. Everyone else
  sees only what the policies allow, by every read path: result tables
  are filtered by row-level security in every sync mode, the new
  `improv.categories`, `items`, `measures` and `cells` list what it may
  read, and the catalog shows it nothing; a hidden measure or item
  answers as a missing one. `improv.set_cells`, `define` and
  `drop_measure` let a role edit cells and define measures where the
  policies allow, as the owner. Each change is audited in
  `improv.policy_audit`; refusals in the server log. A change in one
  session applies from another's next statement. The update script
  (`pg_improv--0.12.2--0.13.0.sql`) adds `improv.policy`,
  `improv.policy_audit` and the functions, and changes no row.
  `tests/policies.sh` checks it on PG 15 to 18.
- **pg_improv 0.13.0: a restricted role's read of a result table costs
  2.7x the owner's, not 16x.** The row-level security qual decides once
  per statement (`improv.cell_rule`, an InitPlan): every row for the
  owner's side, none when the policies cannot be used or let the role
  read nothing of the measure; otherwise `improv.row_visible` checks each
  row from a decision table built at its first row, with no allocation.
  `SELECT count(*), sum(value)` of a 1M-row result table: 167 ms against
  the owner's 63 ms (was 1007 ms; `docs/reviews/bench/rls_1m.sh`). A row
  whose item name the model lacks stays hidden, as before. While a
  model's result rows are vouched for (`improv.stale`, cleared by a
  recompute of every measure that finds every row naming the model's
  items, set by any item rename or delete and any other result write), a
  role allowed everything reads every row (88 ms) and one with one or
  two hidden items a category has its rows compared with them in the
  qual (115 ms).
- **pg_improv 0.13.0: `improv_reader`,** a role for the users a model's
  policies restrict. It has `USAGE` on schema `improv`, `EXECUTE` on the
  functions Cedar filters (`categories`, `items`, `measures`, `cells`,
  `set_cells`, `define`, `drop_measure`, `explain_access`, `policies`)
  and the ones the row-level security quals call, and `SELECT` on
  `improv.model` and `improv.models`; nothing else in `improv`.
  `improv_admin` enrolls readers, as it enrolls builders; `improv_user`
  already has all of it. A role with only the owner's `SELECT` on a
  result table reads it too, through the policies.

### Changed

- **Mentat 1.19.1** (was 1.18.0). Nothing in Improv changes: its
  transactions use lookup refs, not tempids, and its queries aggregate
  nothing, so 1.19's stricter tempids and typed aggregates don't reach
  them. Saving and loading take the same time, and a file either version
  wrote opens in the other (`docs/reviews/2026-11-05-mentat-1.19-upgrade.md`).
- **DuckDB 2.0 in `improv_storage_sql`** (bundled, was 1.5.6; the
  `duckdb` crate 1.20000.1). It reads files DuckDB 1.x wrote, and 1.5.6
  still reads them after 2.0 writes to them, but a file 2.0 creates is
  2.0-only (storage version 69): DuckDB 1.5 refuses it. An untyped `NULL`
  column in a DuckDB query result is a null cell (the new crate panicked
  on it, duckdb-rs#933). The DuckDB extension is separate and still loads
  into DuckDB 1.5.6 and 2.0.
- **Dependencies:** cedar-policy 4.14.1 (was 4.14.0); hegeltest 0.52 (was
  0.50, tests only); smallvec 1.16 (was 1.13); the TUI's ratatui 0.30 and crossterm 0.29
  (were 0.29 and 0.28); improv-server's axum 0.8 (was 0.7; the routes and
  their URLs are unchanged); the web GUI's wasm-bindgen 0.2.130 (was
  0.2.127: build it with wasm-bindgen-cli 0.2.130); wasmi 2.0 (was 0.32)
  for Wasm external functions, with the same fuel and memory limits; and
  every other dependency at its newest semver-compatible release.
- **The engine runs on differential-dataflow 0.26.0 and timely 0.32.0**
  (were 0.13.0 and 0.13.0). Results are the same, bit for bit, on any
  worker count; `improv_engine`'s public API does not change.
- **pg_improv builds with pgrx 0.19.3** (was 0.17.0): building it from
  source, or from PGXN, needs `cargo install cargo-pgrx --version 0.19.3
  --locked`. Postgres 15 to 18 stay supported, and the SQL it installs is
  unchanged. Its other dependencies are at their newest.
- **Internal dependency refreshes:** the DuckDB extension's and the fuzz
  targets' lockfiles take the newest compatible versions; the Verus
  proofs check with Verus 0.2026.11.02.8bf68ee and vstd
  0.0.0-2026-11-01-0251 (were 0.2026.10.04.426d8b0 and
  0.0.0-2026-10-04-0306), unchanged; CI's actions move to their newest
  releases (checkout v7, upload-artifact v7, download-artifact v8, cache
  v6, rust-cache 2.9.3: Node 24). The DuckDB
  extension stays on duckdb-rs 1.10506 (the DuckDB v1.5.6 C API floor):
  duckdb-rs 1.20000 reads past the end of v1.5.6's API struct
  (`crates/duckdb_improv/README.md`, "Pins").
- **The DuckDB extension is tested against DuckDB v2.0.0** (was the
  v2.0.0-alpha46057 build), the release the Community Extensions registry
  now builds against, as well as v1.5.6, its C API floor. One binary
  still loads into both.
- **`improv_store::StoreError::Unsupported` is gone.** Nothing returns it
  since both backends keep access policies (pg_improv 0.13 for a Postgres
  model); a `match` with an arm for it no longer compiles.
- **GUI: color graphs in a NeXT graph window.** Graph ▸ New Graph (was
  Show Chart) opens `<worksheet> - Graph - <file>` charting the focused
  worksheet's range selection, or its whole grid, with Improv 1.0's seven
  types (Line, Bar, Scatter, Pie, Area, Stock, 3D Bar), its Rows / Columns
  / Smart series rule, and NeXT's named colors, or the four grays with
  Color off. It replaces the docked grayscale chart panel. Sources:
  `docs/reviews/2026-11-02-nextstep-fidelity.md`.
- **GUI: Lotus Improv 1.0's menus and key equivalents.** Read from
  Improv's own main menu: File has Open…, New, Save, Save As… (Ctrl+Shift+S)
  and Model Browser… (was View ▸ Model Browser); Edit has Add Category,
  Add Item, Add Input Measure, Rename and Delete… (were in Worksheet);
  Worksheet has Recalculate (Ctrl+R, the formula pane's Calc) and Save
  View; View has New View (was Worksheet ▸ Add Matrix, Ctrl+Shift+V),
  Close Window (was Remove Matrix) and Swap Rows/Columns (was Pivot,
  Ctrl+/). The unbuilt File ▸ Close row is gone. The guide's "Key
  equivalents" table gives the Ctrl (Cmd on macOS) mapping.
- **GUI: NeXTSTEP 2 window chrome.** Title bars are 21 px (were 23, the
  3.x AppKit's) and the resize bar is 8 px of a dark-gray, a white and six
  light-gray rows, as the NeXTSTEP 2 guidelines give them; it is notched
  30 px from each end, where it moves a corner (the corner zones were
  thirds of the bar). Between the notches it moves the bottom edge.
- **GUI: NeXTSTEP's key, main and other title bars, the broken close box
  and the miniaturize button.** A window that is not key had a dark-gray
  title bar; now, as on NeXTSTEP 2, the key window's is black, the
  worksheet or graph you work in keeps a dark-gray one while a panel (Info,
  Functions, the model browser) has the key, and every other window's is
  light gray with black text. A worksheet's close box is drawn broken while
  the model has unsaved changes, and its title bar has NeXT's miniaturize
  button at the left, which minimizes the GUI's window (pointer only; Ctrl+H
  hides from the keyboard).
- **GUI: the NeXTSTEP 2 menu frame.** The application menu and its
  submenus have a 21 px title bar (was 23) and a dark-gray border on their
  top and left sides only, the bottom and right edges being the items' own
  black bevels, as the NeXTSTEP 2 guidelines draw menus.
- **GUI: NeXT scroller clicks.** A click in a horizontal scroller's trough
  makes the knob jump there, as NeXTSTEP's did, instead of paging by a
  view; Alt+click on a scroll arrow scrolls a view less one line (NeXT's
  Alternate-click), on both scrollers.
- **`improv export` lists the model's maps in another order.**
  cedar-policy turns on serde_json's `preserve_order` feature, which the
  `improv` binary now links. Every JSON output was checked. The only one
  whose bytes change is `improv export`: its categories, items, measures
  and other maps come out in the order the model holds them, which was
  already different from run to run, not sorted. The JSON value is the
  same, and a model saved by 0.12.2 and then by this release is
  identical (checked against the v0.12.2 binary). `improv-server`'s audit
  lines and `/v1/scheduler/status`, `/v1/nl/parse`'s formula and the
  generated HTTP reference now sort their keys themselves, so none of
  them depends on which crates a binary links. The server, GUI, TUI,
  pg_improv and the DuckDB extension do not get the feature.

### Fixed

- **A model file written by two programs no longer loses a write.** Mentat
  keeps a store's next entity and transaction ids in memory and never
  re-reads them, so a program that kept the file open (improv-server, a
  GUI, the TUI) and wrote after another program (`improv set`) had written
  reused that program's transaction id, and could give a new item or cell
  the id of the other program's: the two merged and one was lost. The
  reused transaction also kept the model's version from moving, so an open
  web page never heard of the server's next edit. Each write now reopens
  the store first when another program has committed since.
- **pg_improv: `ALTER EXTENSION pg_improv UPDATE` no longer deadlocks with
  the sync worker.** The update locks catalog tables one after another, and
  a poll reads them in another order; when a poll held a read lock the
  update wanted while waiting on one the update held, Postgres failed the
  update with "deadlock detected" (a retry worked). Each update script now
  takes an advisory lock first that every worker transaction holds shared,
  so a poll waits for the update, or the update for the poll, holding no
  catalog lock. A worker from before this release (no restart after
  installing it) does not take the lock: restart before updating, as the
  README says.
- **improv-server on a Postgres-hosted model answers the measure routes
  again.** The access check that came with Cedar enforcement read the
  stored policies on the async request thread, where the blocking
  Postgres client panics ("Cannot start a runtime from within a
  runtime"); `GET /measures/{id}/values` and the other older routes failed
  on any `postgres://` model. The check now runs off the async thread.
- **A browser sees another program's change even when a request finds it
  first.** improv-server's change streams were woken only by its own
  writes and by its 500 ms poller. Every request also refreshes from the
  store first, and when one found another program's write before the
  poller did, the poller saw nothing new and no stream heard of it: an
  open page missed that change (a new category or measure) until the next
  one. Anything that moves the model's version now wakes the streams.
- **`/v1/structure` no longer reports an error for a formula that builds.**
  A measure calling a named LAMBDA (`Half(Revenue)`) or reading a
  category's items (`POSITION(Time)`, `@ITEMCOUNT(Time)`) was listed with
  an `error` ("unknown function", "needs the model's categories") while
  its cells computed. The check now compiles against the whole model, as
  the engine does.
- **`improv` no longer overflows Windows' 1 MiB main-thread stack.** With
  `improv policy`'s subcommands, clap's command tree outgrew it in a debug
  build: every command, `--version` included, crashed. The CLI now parses
  and runs on an 8 MiB thread of its own, and CI runs the CLI tests on
  Linux under a 1 MiB stack too (`IMPROV_TEST_STACK_KB=1024`).
- **Autocomplete quotes a name that is a formula keyword.** A measure or
  category named `Where`, `Into`, `Except` or `All` was inserted bare by
  the GUI's autocomplete and then read as the keyword. It is inserted
  quoted (`'Where'`), as the formula printer already wrote it.
- **`improv_extfn` builds on illumos.** It set `RLIMIT_NPROC`, which
  illumos lacks (it caps processes per project and zone); the sandbox
  now skips that one limit there.

## [0.12.2] - 2026-10-29

An idle pg_improv sync worker no longer re-reads its model catalog on
every poll, which at 1,000 logical models was most of its idle CPU.
Nothing else changes; pg_improv's update from 0.12.1 only moves its
version.

### Changed

- **An idle pg_improv sync worker no longer lists its models every poll.**
  At 1,000 logical models that listing (the catalog, each model's bound
  tables and partitions) was most of an idle worker's CPU: about 0.12 of a
  core at `poll_ms = 50`. The worker now lists them only after some
  transaction has taken an xid since its last listing, which every change
  to them does. `logical.sh` §22 checks that an idle worker lists nothing
  for 5 s and that `define`, a new model, a switch to manual and back, an
  attached partition and a drop are still applied at once.

## [0.12.1] - 2026-10-27

The Linux release files run on every supported distribution again. 0.12.0's
were built on Ubuntu 24.04 and needed glibc 2.39 (pg_improv and the DuckDB
extension 2.35), so they did not run on RHEL 8 or 9, Debian 12 or Ubuntu
22.04. 0.12.1 builds them on EL8 (glibc 2.28) and install-tests them on
eight distributions. No code changes; pg_improv's update from 0.12.0 changes
only its version.

### Fixed

- **The Linux release artifacts run on RHEL 8 and later.** 0.12.0's were
  built on Ubuntu 24.04: the tarball's binaries and the `improv`
  `.deb`/`.rpm` needed glibc 2.39 (and `improv` GLIBCXX_3.4.29), so they
  did not install, or did not start, on RHEL/Rocky/Alma 8 and 9, Debian
  12 or Ubuntu 22.04; pg_improv and the DuckDB extension needed 2.35, so
  not RHEL 8 or 9. `release.yml` now builds all of them in
  manylinux_2_28 (AlmaLinux 8, `ci/manylinux.sh`), pg_improv against
  yum.postgresql.org's `postgresqlN-devel` (`ci/pg_improv-dist.sh`, the
  same tarball layout). Everything needs at most glibc 2.28 and
  GLIBCXX_3.4.25, which `ci/glibc-floor.sh` checks on each artifact. The
  `improv` package also depends on libstdc++.
  `ci/install-test.sh` installs and runs the packages on Debian 12/13,
  Ubuntu 22.04/24.04, Rocky 8/9, AlmaLinux 10 and Fedora, and pg_improv,
  the same `.so` in both formats, under PGDG's server on Debian and EL
  (PG 17 on four distributions, each other major on Debian 12 and
  Rocky 8).
  A `workflow_dispatch` run of `release.yml` is now a full dry run: every
  build and install test and the container checks, with nothing
  published.

## [0.12.0] - 2026-10-27

The release that makes Improv usable at scale and easier to use. The
desktop GUI opens its window before a model loads, and saves and
recalculates in the background, so no edit waits on a rebuild or a save
(a cell edit during a 1M-cell rebuild stalled up to 160 ms; now 0 ms).
A measure can carry a number format, in the GUI, the TUI, the CLI and
both stores (pg_improv 0.12.0, with an update script). An edit under
RANK or SORTBY recomputes only the results it moves (0.82 s → 1.6 ms at
1M items), windowed reductions are O(n), `evaluate` runs on several
threads, and FIXPOINT re-solves only what moved. pg_improv's sync worker
applies models in parallel, so one slow model no longer delays the rest,
and on PG 15 it no longer re-decodes old WAL on every poll. The TUI and
the CLI get the usability review's fixes. Releases add Linux packages, a
Homebrew formula and a container image. The release qualification,
against 0.11.0 on the same benchmark, is in
[docs/reviews/2026-10-27-v0.12.0-qualification.md](docs/reviews/2026-10-27-v0.12.0-qualification.md).

### Added

- **Number formats: a measure's cells can show a fixed number of decimals
  and thousands separators** (H1-22). A measure keeps its format with it
  (`NumberFormat`: decimals 0–15 or General, grouping on or off); the
  values are untouched, so formulas, exports and SQL see every bit.
  Decimals round half away from zero, the separators follow
  `IMPROV_LOCALE` (`1,234.50`; `1.234,50` in German). Stored in a model
  file as the new attribute `:measure/format` (an older file opens, its
  measures General) and in Postgres as the new column
  `improv.measure.format jsonb`. **pg_improv 0.12.0** adds that column
  (`ALTER EXTENSION pg_improv UPDATE`); until a database is updated, the
  GUI, TUI and CLI open its models with every measure General and refuse
  to save a format there, saying so. The GUI's **Format** menu, grayed out
  until now, sets the selected measure's decimals (General, 0–4) and
  thousands separators, with a check on the format in effect; cells, the
  Sum and the Info panel show it, and each change is one undo step.
  In the TUI, `#` sets the shown measure's format (`2`, `0 grouped`,
  `general`); the grid, its column widths and the Sum use it. The new
  `improv format <db> <measure> <format>` sets it from the shell (`2
  grouped`, `general`), and `show`, `eval` and `stream` print that
  measure's cells in it; a measure without a format prints as before, and
  `list` and the exports keep the values. `improv export` gains the
  measure's `format` field.
  Older releases open a file or database with formats: 0.11 shows those
  measures in the General form and keeps their formats when it saves.
- **The GUI's Help menu has Keys… and User Guide**, beside Functions…
  (H1-23). Keys… lists the key equivalents, read from the menu, and the
  grid and editor keys; User Guide opens the published guide,
  https://gburd.github.io/improv/, in the browser.
- **Saved views can be renamed and deleted in the GUI** (H1-15, the GUI
  part). A click on a view row in the model browser picks it, and
  Worksheet ▸ Rename and Delete… act on it; with a view picked, Delete…
  had acted on a measure picked earlier. Worksheet ▸ Save View without
  a typed name opens the rename line on its "view N". Deleting a view
  leaves its worksheets open; both are one undo step and autosave.
- **Linux packages and a Homebrew formula** on every release, from the next
  one on (`ci/packages.sh`, nfpm; `ci/homebrew-formula.sh`): `improv` as a
  `.deb` and `.rpm`, pg_improv per PostgreSQL major under PGDG's names and
  paths (`postgresql-17-improv`, `postgresql17-improv`), and `improv.rb`.
  The release installs each `.deb`/`.rpm` in a clean Debian and Fedora
  container and runs it before attaching it. Each declares the glibc its
  binaries need (2.39 for `improv`, 2.35 for pg_improv), so an older
  system refuses it at install.
- **The GUI recalculates in the background** (H3). After a new or edited
  formula, a rename, a new category or item, an import, the undo or redo
  of any of these, Calc, Revert to Saved, or opening a model, the engine
  is rebuilt on a thread of its own. Until then the grid shows the last
  results and the status bar says "Recalculating…". A cell edit made
  meanwhile is applied to the new engine when it is ready; a second
  structural change builds again. At 1M cells, a new formula held the
  window for 1.6–2.6 s (and its undo and redo for 1.8–2.0 s); the longest
  frame is now 15–26 ms. A change that leaves the cells alone no longer
  copies or diffs them for its undo step and its save (0.6 s at 1M).
  An engine that fails to build now says so in the status bar.
  A cell edit in the first moments of a rebuild no longer waits for the
  build to copy the model (up to 160 ms at 1M cells).
- **The GUI opens its window before the model has loaded** (H3). The
  store is read on a thread of its own, behind a desk (and title) that say
  "Loading…"; then the model shows and its engine builds. A 1M-cell
  Mentat store opened its window after 6.2–6.4 s, now after 0.2–0.3 s
  (opening the store). A path that cannot be opened still fails before
  any window; a store that opens but cannot be read says so in the status
  line and leaves an in-memory model, so nothing is saved over it.
  A wide grid's first frame, which sizes its columns, takes 60 ms for
  1,000 columns (was 155 ms).
- **A container image**, `ghcr.io/gburd/improv`, from the next release on:
  `improv-server` and the `improv` CLI (`Containerfile`), as an
  unprivileged user, refusing to start without a token. The release job
  checks that, `/health` and a 401 without a token, before it pushes.
- **CLI commands take a measure by name as well as by id** (H1-25):
  `improv eval budget.db Left`, `improv set budget.db Spent 300 --at …`.
  This covers `set`, `show`, `eval`, `scenario`, `refresh-ext`,
  `refresh-sql`, `export-sql` and `export-csv`, as `save-view` and `stream`
  already did. An argument of all digits is an id. An unknown name is an
  error that lists the measures, nearest first; a name two measures share
  (possible only in a file from before H1-9) gives their ids. `--at`
  already named categories and items by name. An argument that is not a
  number, which was a usage error (exit status 2), is now looked up, so a
  name not in the model exits 1, like any other model error.
- **The TUI renames and deletes categories, items and measures** (H1-21).
  `r` opens `rename>`: `Time = Year`, `Product.WidgetA = Gadget` (an item
  is named alone when one category has it). Formulas follow the new name.
  `D` opens `delete>`. The GUI's rules apply: a category, measure and
  LAMBDA may not share a name; a measure a formula reads, or a category a
  measure uses, is refused with the formulas named; an item goes with its
  cells, a measure with its cells and the matrices of saved views. Each is
  one undo step, and undo brings back a deleted measure's views.
- **The TUI names a saved view, and renames and deletes views** (H1-15,
  the TUI part). `S` asks for the name, offering `view N` for Enter; a
  name in use is refused. `V` takes `Old = New` to rename a view and
  `-Name` to delete one. Saving, renaming and deleting a view are now undo
  steps, as in the GUI; before, undo left views alone.
- **`Engine::submit` starts an edit round without waiting for it** (B1).
  It returns a `Pending`, whose `try_reply` gives the round's changes once
  the engine's thread has computed them (`None` before) and whose `reply`
  waits for them; `apply_delta` is `submit` then `reply`. A caller can
  keep several engines computing at once and take each reply as it
  arrives.
### Fixed

- **`SORT` and `SORTBY` no longer panic on a NaN.** Their comparison
  called a NaN equal to every number, which is not a total order, and
  Rust's sort can panic on one. A NaN now sorts after every number. A NaN
  bin in `FREQUENCY` sorts last and counts nothing.
- **pg_improv's sync worker on PG 15 decodes only new WAL.** After each
  applied batch the worker logs a standby snapshot so the slot's restart
  point keeps up, but it called `pg_log_standby_snapshot()`, which PG 15
  does not have. There the call failed, quietly, the restart point moved
  only with the bgwriter's own snapshots, and every poll's peek and
  advance decoded all the WAL since it: after `tests/logical.sh`'s
  300k-row batch it stayed 144 MB behind, and each peek took 0.67 s. The
  worker now makes the C call that function makes, on every major, and on
  PG 15 the restart point stays within a batch of the slot's position.
- **pg_improv's sync worker caps the engine's threads** at
  `max_parallel_workers_per_gather` + 1, as trigger and commit mode
  already cap `evaluate`: the live engine's FIXPOINT step (B8) would
  otherwise take up to 8 cores in one backend.

- **Typing on a TUI cell replaces its value.** `e` or Enter showed the old
  value with the caret at its end, so typing `350` over `300` stored
  `300350`. The old value now shows selected and the first key typed
  replaces it; an arrow, Home, End or Backspace first edits it in place. A
  digit, `-` or `.` in the grid starts an edit holding just that key
  (usability review H1-2).
- **The TUI grid never cuts a number short.** A column was 12 characters,
  so 12345678901234 showed as `123456789012`, a hundredth of its value.
  Each column now widens to its widest value, up to 20 characters; past
  that a number drops decimals to fit, and one that still cannot fit shows
  `###` (H1-3).
- **Enter on a TUI formula cell no longer turns the formula into a
  number.** Enter opened the formula, so Enter, `5`, Enter stored
  `Left = 5` and blanked the grid without a word. Enter on a derived cell
  now says "derived cells are computed, not editable; press e to edit the
  formula", as the GUI does; `e` edits it. A formula edit that leaves the
  measure one value over no categories asks for a second Enter, and when
  one is accepted the measure takes the formula's shape, so the grid shows
  the value instead of blank cells (H1-4).
- **The TUI saves each change as it is made.** Edits were held in memory
  until `w` or `q`, with nothing on screen to say so, and closing the
  terminal lost them. Each change (a cell, a formula, a category, an
  undo) is now written at once with the incremental save `w` uses, as the
  GUI does. A failed save puts "not saved" in the status box's title and
  the reason on the status line; `w` retries and `q` still refuses to drop
  the edits (H1-5).
- **An empty TUI edit clears the cell**, as in the GUI; it was refused
  with "not a number: ''" (H1-18).
- **The TUI's prompts show their syntax.** `category>`, `input>`, `define>`
  and the CSV prompts gave no hint of the form they take; an empty prompt
  now shows it dimmed, as in `category> Name: item, item, …` (H1-24).
- **`R` in the TUI asks before it drops edits or the undo history.** One
  key reloaded the saved model and left "nothing to undo". With unsaved
  edits or undo history it now says what would go, and a second `R`
  reverts (H1-20).
- **A TUI category may not take a measure's name**, nor an input measure
  a category's: `c Spent: a` made a category `Spent` beside the measure.
  Both prompts now refuse a name a category, measure or LAMBDA has, as the
  GUI does (H1-19).
- **Undo in the TUI keeps the cursor on its cell.** In a pivoted grid
  whose rows outnumber the natural layout's, `u` moved the cursor up a row
  (H1-26).
- **In the GUI, typing on a cell replaces its value**, as in any
  spreadsheet: a printable key opens the editor holding just that key.
  Enter, F2 and a double-click open it with the old value selected. Typing
  did nothing before, and Enter then put the caret after the old value, so
  the budget tutorial's "type a new number and press Enter" stored 3001
  for 300 (usability review H1-1). The tutorial no longer asks for File ▸
  Save after the edit, which the GUI has already saved (H1-29).
- **A formula the GUI refuses keeps the keyboard.** After Enter on a bad
  formula, in a formula row or on the `Name = formula` line, the editor
  lost focus and the next keys drove the grid: `n` switched the worksheet's
  measure. It now keeps the keyboard, the caret at the start of the
  underlined error (H1-8).
- **An in-memory model can be kept: File ▸ Save asks for a path**, writes
  the model there and switches the window to it, which then autosaves
  there; Undo still works. **File ▸ Save As…** does the same for any model,
  and refuses a store that already holds one. Save was grayed out on an
  `Untitled` model, and Save As was not built, so an hour's work could
  only be discarded (H1-7).
- **The GUI's Add Input Measure takes the measure's categories**, as the
  TUI does: `Spent: Month, Line` makes `Spent` over Month and Line, and
  `Tax:` a single cell. Every input measure ranged over every category,
  so the budget tutorial's `Budget` (per line) could not be built, and
  `Spent: Month, Line` made a measure of that name. A name with a comma,
  an unknown or a repeated category is refused (H1-6). The Info panel now
  has a box per category for an input measure, to add or drop one: an
  added category puts the cells at its first item, a dropped one keeps the
  cells at its first item, and the formulas that read the measure take
  their new shape (a change that breaks one is refused). One undo step.
- **The GUI's New, Open… and Save As… panels take the keyboard**, so a path
  typed straight away lands in the field (it went nowhere until the field
  was clicked), and **Esc closes them** (H1-12).
- **A cell entry the GUI refuses stays in the editor**, with the reason in
  the status line. `1,500` in a number cell closed the editor and lost the
  typing (H1-16).
- **The GUI's empty-model hint is drawn right of the menu**, not under
  it, and says "Empty model: Worksheet ▸ Add Category to begin, or File ▸
  Open…" instead of naming the command line (H1-13).
- **A view saved by `improv save-view` opens beside the GUI's menu.** The
  CLI saves no window position (the origin), which the GUI restored as
  it was, so the menu covered the row labels and the first column. A
  window at the origin now opens where a fresh one does (H1-14).
- **A GUI number cell takes `1,500` and `$1,500`** (H1-27, the GUI
  part): the locale's group separator between thousands and a leading
  `$`, `€`, `£` or `¥` (`1.500,25` and `€1.500` in German). Groups must
  be three digits, so `1,50` is refused rather than guessed, and a
  refusal now names the forms taken: `not a number: "1,50" (type 1500,
  1,500.25 or $1,500)`.
- **A TUI number cell takes `1,500` and `$1,500`** too (H1-27, the TUI
  part), and `1.500,25` and `€1.500` with `IMPROV_LOCALE=de`: the TUI
  now uses the GUI's parser, which moved to core_model
  (`Locale::parse_number`). It refused both, saying only "not a
  number"; a refusal names the forms taken, as in the GUI.
- **Worksheet ▸ Add Matrix opens the new window beside the last one**,
  or below it, where the desk has room and no window is covered; it
  opened 28 px from the last one, over it, which read as one window.
  With no room it cascades past the last one's title bar, on the desk
  (H1-28).
- **The GUI opens a model on its first saved view**, else on its first
  measure in id order, input or derived; it opened on the first formula
  (H1-34, the GUI part). A view saved by `improv save-view` opens sized to
  its grid, as a fresh window does.
- **The TUI opens a model on its first saved view** too, else on its first
  measure in id order (H1-34, the TUI part); it opened on the first
  formula. Tab now goes through the measures in id order, input or
  derived, as they were made; derived measures came first.
- **`improv set` refuses a formula measure, and a stored cell of one no
  longer panics the engine.** `set` on a derived measure was accepted and
  saved, and every later `eval` of the model panicked ("a session per input
  measure"). `set` now says the measure is computed by its formula, and
  `evaluate` and the live engine ignore such a cell in an existing file
  (usability review H1-10).
- **The CLI's `add-category`, `add-item` and `add-measure` refuse a taken id
  or name, and `define`/`add-derived` a name another measure or a category
  has.** A reused id silently renamed or replaced what had it
  (`add-category 1 Foo` renamed Month), `define 300 "Left = 1"` made a
  second `Left`, and a category could share a measure's name (H1-9).
  Redefining a measure under its own id still works.
- **A mistyped model path is an error**, not a new empty model that the
  command then ran against: every command but `init`, `import-csv` and
  `import-sql` needs the file to exist (H1-11).
- **`improv … | head` exits quietly** (status 141) instead of panicking with
  "Broken pipe" (H1-30).
- **`improv-server` stops on SIGTERM.** It had no handler: run as a
  container's PID 1, where SIGTERM's default is to ignore it, `docker stop`
  waited its 10 s and then killed it. SIGTERM and Ctrl-C now end it at once.
- **`improv add-measure` without the word `input` says where it goes.**
  `add-measure db 103 X number Line` answered "only 'input' measures are
  supported, got 'Line'". It now says "expected the word 'input' after the
  type, before the categories" and prints the command with it in place
  (H1-31).
- **The TUI's key list takes one line.** The status box listed every key,
  3 of 32 rows at 110 columns and 5 of 24 at 80. It now shows the common
  keys on one line, ending "?: all keys"; `?` and F1 still list them all
  (H1-32).
- **TUI formulas show and edit as typed.** `Left = Budget - Spent`, typed
  with `=`, came back on the status line and in `e`'s edit as `Left =
  Budget minus Spent`. The TUI now prints the symbolic form, as the GUI and
  CLI do, and shows controlled English only for a formula that form cannot
  spell. Text is shown only if it parses back to the same formula, so
  Enter on an unchanged edit changes nothing (H1-17).
### Changed

- **An edit under `RANK` or `SORTBY` recomputes only the results it moves**
  (B5). `RANK` (`RANK.EQ`) and `SORTBY … INTO` with literal parameters
  run on a new order-statistics operator (`reduce/order.rs`), which keeps
  each group sorted and, for a value that moves past k others, emits just
  those k ranks or the slots between its old and new place, instead of
  re-running the group. Release build, 1M items (`tests/probe.rs` `wide`,
  48-core box, min / median / max of 5 edits, median of 3 runs), before →
  after: `RANK(X OVER W)` tail edit 0.59 / 0.82 / 1.72 s → 1.4 / 1.6 /
  433 ms, new maximum 0.64 / 1.22 / 1.81 s → 23 / 173 / 569 ms (it moves
  every rank: O(n) output, no per-item recompute), evaluate 1.28 → 1.38 s;
  `SORTBY(X, X OVER W, -1 INTO K)` tail 0.96 / 1.18 / 2.15 s → 1.4 / 1.8 /
  407 ms, new maximum 1.03 / 1.60 / 2.32 s → 23 / 166 / 522 ms, evaluate
  2.27 → 1.61 s. The cost follows the results moved: the probe's first two
  tail edits move the value past about half the items (0.4 s, ~0.9 µs per
  moved result), the last three past none (1.4 ms). Results are the batch
  kernel's, bit for bit:
  a hegel property drives random edit rounds (ties, -0, text, booleans,
  dates, errors, NaN, deletions, bulk batches) through the operator on one
  and three workers against `reduce::per_item` / `reduce::array` over each
  group. An error among RANK's values, or a NaN, sends that group's round
  to the kernel; `RANK.AVG`, `RANK.DENSE`, `PERCENTRANK`, a `SORTBY` or
  `RANK` whose order is a measure, and windows stay on the reduce.
- **The GUI saves in the background** (H3). Each autosave runs on a
  thread of its own, one at a time and in order, so an edit no longer
  waits for the store: undoing a new formula on a 1M-cell Mentat store
  held the window 93–107 ms, now 1–2 ms. The title's `•` stays until the
  store has the edit. **A failed save no longer undoes the edit in the
  window**: the edit stays, marked `•`, the status line says it is not
  saved yet and why, and the next save or File ▸ Save writes every change
  that failed, merged. After a save conflict nothing more is saved from
  that window until Revert to Saved (the Changed panel opens at once).
  Quit and the close box wait for a running save, and warn once (a second
  Quit discards) when a change could not be saved; File ▸ Open… refuses
  until it is saved or reverted.
- **pg_improv's sync worker applies models in parallel** (B1). One worker
  serves every logical-mode model of a database, and each model's batch
  waited for the models before it to compute. Now every model's engine
  computes its batch at once, on its own thread, and the worker writes
  each model's results as soon as that model is done, each in its own
  transaction with the model's position. Beside four models whose
  applies take 1 s each in their formulas, a change to a fifth model was
  visible in 5.2–8.3 s; it is now visible in 40–103 ms. A model keeps one
  batch in flight, so its transactions still apply in commit order. The
  slot moves only past what every model has applied, so a crash still
  re-reads what any model had not recorded, and each model skips what it
  had (`tests/logical.sh` §21 kills the worker and stops the server in
  the middle of slow rounds). Decoding, folds, result writes and rebuilds
  stay on the worker's one thread.
- **A formula may be 256 levels deep** (was 40; C3b). The limit
  (`MAX_FORMULA_DEPTH`) is now the load bound (`MAX_STORED_FORMULA_DEPTH`),
  so a 45-term sum is fine as a new formula too, and a formula at the limit
  saves, exports, reloads and evaluates in every store and on every thread
  Improv runs on, a 1 MiB Windows main thread included. The parser's nesting
  bound is 320 (was 64, and 100 for stored text), the controlled-English
  parser's too (was 200). Past 256: "formula nests too deeply (257 levels;
  the limit is 256)", and a stored formula past it still loads as `#REF!`
  (JSON) or names its measure (Postgres text).
- **Model and formula JSON reads past serde_json's 128 levels** (C3b).
  `improv_core_model::json` reads up to 784 levels (a whole model holding a
  formula 256 deep) and writes at any depth, on a stack that grows
  (`serde_stacker`); the Mentat and Postgres stores, `improv export` and the
  server's `/nl/describe` use it. A stored formula past the load bound (256
  levels) still loads as `#REF!`. The parser, the compiler, named-LAMBDA
  expansion, the scalar evaluator and the controlled-English parser and
  describer grow the stack where the caller's thread is nearly used up
  (`stacker`), and engine threads have 16 MiB (was 8).
- **`evaluate` runs on several timely workers** for `improv eval`, the
  server's derived-measure reads, DuckDB's `improv()` and pg_improv's
  trigger and commit modes: one per 10,000 input cells, at most 8 and the
  cores (`IMPROV_ENGINE_WORKERS` overrides it; in Postgres, at most
  `max_parallel_workers_per_gather` + 1). Release build, 48-core box,
  before → after (8 workers): `tests/stress.rs` 1M cells 0.88 → 0.22 s,
  2M 1.80 → 0.45 s, `SUM` over 1M cells 1.30 → 0.28 s; DuckDB `improv()`
  over 2.5M distinct cells 4.55 → 4.0 s (its `evaluate` 0.75 → 0.35 s;
  the rest is building the model). Peak memory rises 15–20 % (each worker
  arranges its share and buffers exchanges). Results are the same, bit for
  bit, on any count (a reduction still sees a whole group, sorted, on one
  worker); a FIXPOINT model and the live `Engine` stay on one worker,
  since workers make single edits slower.
- **Windowed reductions cost O(n) per group, not O(n²).**
  `SUM(X OVER W[FIRST..THIS])` at 5,000 items went from 1.12 s to 6 ms
  per edit, and at 20,000 items from 18.1 s to 25 ms (evaluate 17.9 s to
  32 ms); `SUM(X OVER W[THIS-1..THIS])` at 20,000 items from 228 to 8 ms
  (release build, `tests/probe.rs` `wide`). Each row's window is found
  with two pointers, and `SUM` … `XOR` slide a running state over the
  rows: an exact sum that terms leave as well as join, a monotone deque
  for `MIN` and `MAX`, counts for `AND`/`OR`/`XOR`. Results are the old
  kernel's bit for bit (a property test holds them to it). A window
  bound past the largest offset now reaches the last item instead of
  overflowing.
- **`Engine::apply_delta` returns what an edit round changed**: per
  measure, each changed cell's coordinate, old and new value, consolidated
  (`session::Changes`). `Engine::snapshot` returns the current snapshot.
  A caller that held the previous `Snapshot` across an edit made the
  engine copy each changed measure whole: at 1M cells of
  `Revenue = Price * Quantity` an edit took 40 ms with the old snapshot
  held and 0.06 ms through `apply_delta` (release build, `tests/probe.rs`
  `grid`). The GUI drops its snapshot before each cell edit: its
  incremental recalc went from 52 to 0.8 ms per edit and an undo from 67
  to 15 ms at 1M cells (`h3_scale_probe`). pg_improv's logical worker
  applies batches through `apply_delta` and writes the changed rows
  straight from it, instead of holding the last snapshot and re-diffing
  every changed measure.
- **Reduction rows are stored inline** (B8). A reduction's row (its item
  positions and values, as the dataflow's `reduce` arranges it) held two
  `Vec`s; it now holds them inline for up to four reduced categories and
  one value, the common shape, with no allocation. PageRank at 100k
  nodes / 10M edges: engine heap 556 -> 501 bytes per edge, peak RSS
  8.8 -> 7.9 GB, `Engine::new` 43 -> 34 s; at 10k / 1M, 611 -> 555
  (`Out = SUM(W OVER Dst)` alone 264 -> 208). `RANK(X OVER W)` at 1M items
  evaluates in 1.8 s (was 2.5) and its edits take about 20% less; a
  one-cell edit under `SUM(X OVER W)` at 1M items 0.65 -> 0.49 ms
  (release build, `tests/probe.rs` `pagerank` and `wide`; RANK's edits
  vary 2x run to run on a shared box). Every result is unchanged.
- **A measure reduced and joined on the same categories is arranged once**
  (B8). The dataflow arranged PageRank's `W` twice, keyed by `Src` both
  times: as the input of `Out = SUM(W OVER Dst)` and of `M = W / Out`'s
  join. Each build now keeps one arrangement per measure and key
  categories, which every join and every one-input, one-result reduction
  over few rows per group (a sparse sum, a category of at most 1,024
  items) reads; such a reduction lays out and sorts its group's rows
  itself, in the order the kernels saw before. PageRank at 100k nodes /
  10M edges: engine heap 501 -> 414 bytes per edge, peak RSS 9.2 -> 8.4
  GB, `Engine::new` 34.6 -> 28.4 s (release build, `tests/probe.rs`
  `pagerank`, three runs each). Every result is unchanged.
- **A FIXPOINT re-solve after an edit refills only what moved** (B8). The
  host step read every cell of each measure its body reads again after an
  edit and refilled every row of its layouts from them; it now keeps the
  cells it read and refills only the positions whose values moved (laying
  out again only where a cell came or went), and its layouts no longer
  keep a per-row copy of the iterate, which changes every round anyway.
  PageRank at 100k nodes / 10M edges, warm re-solve after one edge's
  weight changes: 6.4-6.6 -> 5.85-5.95 s; engine heap 414 -> 390 bytes per
  edge, peak RSS 8.4 -> 8.2 GB (release build, `tests/probe.rs`
  `pagerank`, three runs each). Results are bit for bit as before.
- **A large FIXPOINT step reduces on several threads** (B8). The host step
  splits a reduction's laid-out groups (from 20,000 rows) into runs, one
  per thread, as many as `evaluate` would take for that many input cells
  (`IMPROV_ENGINE_WORKERS`, or one per 10,000, at most 8 and the cores),
  and joins their results in order, so they are one pass's, bit for bit.
  PageRank at 100k nodes / 10M edges on 8 threads: warm re-solve after
  one edge's weight changes 5.85-5.95 -> 2.75-2.79 s (v0.10.0: 9.66 s),
  after a new edge 12.6-13.2 -> 10.4-10.5 s, `Engine::new` 28.4-29.3 ->
  25.3-25.7 s (release build, `tests/probe.rs` `pagerank`, three runs
  each). With `IMPROV_ENGINE_WORKERS=1` the step runs on the engine's
  thread, as before.
- **An edit costs what it reaches, not the number of measures** (B6). The
  live engine groups measures into components by what they read and
  advances only the input sessions of the components an edit feeds; the
  rest of the dataflow sees no progress. An edit that reaches 1 of 20,000
  measures went from 44.7 to 0.18 ms (at 5,000: 8.5 to 0.03 ms; release
  build, `tests/probe.rs` `measures`, split). A model that is one big
  component (20,000 measures off one input) is unchanged, about 130 ms.

### Security

- **No text result is longer than 32,767 characters** (Excel's cell
  limit): longer is `#VALUE!`. `REPT` and `TEXTJOIN` had the limit;
  `SUBSTITUTE`, `&` and the other text functions did not, so a short
  formula could square a string's length per step:
  `SUBSTITUTE(REPT("x", 30000), "x", REPT("y", 30000))` is 900 million
  characters. Through `LANGUAGE improv`, any role that may create a
  function could exhaust a Postgres backend's memory with it (C3 review,
  `docs/reviews/2026-10-25-security-review.md`).

## [0.11.0] - 2026-10-25

The release that makes Improv safe to share and fast at scale. In
Postgres, every model now reads and writes as its owner, under
row-level security on its catalog; one replication slot serves a whole
database. Mentat 1.18.0 makes saving a large model linear (a 1M-row
import takes about 105 s; it did not finish in 15 minutes before), and a
one-cell save writes one cell (8 s → 4–8 ms at 1M cells). The desktop
GUI and the TUI build models from scratch, rename and delete, undo, and
offer a reload when another program saves; the GUI moves to egui 0.37
and passes keyboard-only and AccessKit checks. SUM and AVERAGE are
exactly rounded. Formulas have named arguments, exponent literals and a
depth limit that keeps every saved model loadable. Releases are signed,
with checksums and SBOMs. The release qualification, against 0.10.0 on
the same benchmark, is in
[docs/reviews/2026-10-25-v0.11.0-qualification.md](docs/reviews/2026-10-25-v0.11.0-qualification.md).

### Added

- **Incremental saves** (B12). `improv_store::Store::save_changes(model,
  &ChangeSet)` writes only what an edit changed: the cells it names (each
  read by an index seek and upserted, or removed), and, if
  `ChangeSet::structure` is set, the categories, items, measures, views,
  LAMBDAs and meta, without a pass over every stored cell. It runs under
  the same high-water conflict check as `save_model`, so a concurrent
  writer is still refused, never overwritten. `ChangeSet::between(old,
  new)` derives the set in memory. The same API is in both backends
  (`ModelStore` / `PgModelStore::save_changes` and `save_cells`).
  `Store::take_save_token` / `adopt_save_token` move a save token
  without copying its Postgres snapshot. On a 1M-cell Mentat store a
  one-cell save takes 4–8 ms (it took 8.1 s), and on a 1M-cell Postgres
  model 2–11 ms (1.9 s).

- **Tutorials, tested in CI** (guide, new "Tutorials" section). "A
  household budget on the desktop" builds a model with the CLI and opens
  it in `improv-gui`. The page is the test: `docs/tutorials/mdtest.py`
  runs its `sh` blocks in order and checks each `text` block against the
  output (`crates/cli/tests/tutorials.rs`, part of `cargo test`).
  "A live sales model in Postgres" binds an orders table, defines four
  formulas, switches to logical sync and watches inserts and deletes
  arrive; `crates/pg_improv/tests/tutorial-sales.sh` runs its `sql`
  blocks through `psql` on a scratch cluster configured from the page,
  in `ci/pg_improv.sh` on every Postgres major. "Analyzing a Parquet
  file in DuckDB" writes a Parquet file from DuckDB and models it with
  `improv(source, model)`; `crates/duckdb_improv/test/tutorial.sh` runs
  it under both DuckDB CLIs in `ci/duckdb_improv.sh`.
- **A generated pg_improv SQL reference** (`docs/src/pg-reference.md`):
  every function in schema `improv` with its signature, every `improv.*`
  GUC with its type, default, range and context, and the columns of
  `improv.status` and `improv.models`, read from a live extension by
  `crates/pg_improv/tests/pg-reference.py`. `ci/pg_improv.sh` runs it on
  every major and fails when the page is stale, or when a function, GUC
  or column has no description (`UPDATE_DOCS=1` rewrites the page).
- **Generated CLI and HTTP references** (`docs/src/cli-reference.md`,
  `docs/src/http-reference.md`): every command, argument, flag, default
  and environment variable of `improv`, `improv-gui`, `improv-tui` and
  `improv-server` from their clap definitions, and every operation of
  `docs/openapi.json` with its scope, parameters, body, responses and
  schemas. `cargo test -p improv_cli` fails when either is stale, as for
  the man pages.
- **Build a model from scratch in the TUI.** `improv-tui new.db` opens
  a new (or empty) model instead of refusing it, and new keys build it:
  `c` adds a category and its items (`Time: 2025, 2026`, again to add
  more items), `n` a number input measure over the categories you list
  (`Quantity: Time, Product`), and `w` saves without quitting. `=` opens
  a `define>` line that takes what `improv define` takes: `Revenue =
  Price * Quantity` adds a derived measure (or gives an existing one a
  new formula), and `Margin = LAMBDA(p, q, p - q)` defines a named
  LAMBDA. Its errors are located and completed like a formula edit's.
  `?` now lists the keys above the function search. Every change undoes.
- **TUI undo and redo.** `u` undoes the last change to the model (a
  cell, a formula, an import) and Ctrl+R redoes it, up to 50 steps, as
  the GUI's Edit ▸ Undo does: the history keeps whole-model snapshots.
  Saved views are layout and stay.
  A failed import is no longer half-applied: it leaves the model as it
  was.
- **Build a model from scratch in the GUI.** **File ▸ New** (Ctrl+N)
  starts an empty model at a new store file, a `postgres://` URL, or in
  memory, and **File ▸ Open…** (Ctrl+O) opens one, both from a small
  panel; neither was built before. **Worksheet ▸ Add Category**, **Add
  Item** and **Add Input Measure** open the model browser at a new
  "New category" / "New item" / "New input measure" line, which each of
  its lists now ends with. A category's tile also takes a new item: its
  right-click menu ends in a New item line. Each add autosaves and is one
  undo step; a name already used by a category, measure or LAMBDA is
  refused. A new input measure is a number over every category.
- **`improv-server --static DIR` and `IMPROV_CORS_ORIGINS`.** For a web
  front end on the API: `--static` serves a directory's files at `/`
  beside the API (an `index.html` for `/`, `.wasm` typed, nothing outside
  the directory); `IMPROV_CORS_ORIGINS` lists the browser origins allowed
  to call it cross-origin (off by default; `*` is refused). The HTTP
  Server page documents both, and polling `/v1/measures` as the way to see
  other writers until a change feed exists.
- **Accessibility checks (H2).** Tests dump the GUI's AccessKit tree and
  require a name on every Tab stop (573, with every window open); drive
  the grid and the menus with key events only; compute the theme's WCAG
  contrast ratios; and check that the TUI shows nothing by color alone.
  Fixed on the way: menu rows, window title bars and close boxes, grid
  cells, tiles, view and function rows and 15 text fields had no
  accessible name (a cell now reads "2025, WidgetA: 100"); scroller
  arrows and resize bars were empty Tab stops; Enter on a grid cell
  opened its editor and committed it at once, so a cell could not be
  edited from the keyboard; and the TUI's cursor and range were shown by
  color only (now reversed and underlined too), which `NO_COLOR` hid.
- **The TUI keeps your edits when a save fails (H6).** `q` saves first;
  when that fails, from a full disk or because another program saved
  the model, the TUI stays open with the reason, and a second `q` quits
  without saving. A full disk now says so and that the edits are still
  there, and a conflict says to press `R`. Tests kill a TUI mid-save
  (`kill -9`) and reopen without loss or corruption, fill a 1 MB tmpfs
  under a save, and run two writers on one store.
- **The GUI and TUI notice other writers (H9).** The GUI checks the
  store's high-water every two seconds; when another program has saved,
  a **Changed** panel offers **Reload** (Revert to Saved) or **Not Now**,
  which hides it until the next outside save. The TUI checks on each key
  press and says once per outside save that `R` reloads. Nothing is
  overwritten meanwhile: a save from the stale window is refused as a
  conflict, as before.
- **The GUI says it is importing.** A CSV import and its save block the
  window (8 s at 1M cells); the status line now reads "importing and
  saving…" with a wait cursor before the work starts, instead of the
  window freezing with no sign.
- **Rename and delete in the GUI.** Click a category, item or measure in
  the model browser to pick it. **Worksheet ▸ Rename** turns its row into
  a line with the name selected (double-clicking an item or a measure
  does the same), and Enter renames it. Formulas follow the new name, and
  the clash rules are the ones adding uses. **Worksheet ▸ Delete…** asks
  in a panel what goes with it (an input measure's or an item's cells, a
  category's items), then deletes. A measure a formula reads, or a
  category a measure ranges over or names, is refused with a message
  naming them, as `improv.drop_measure` refuses. Saved views lose a
  deleted measure's worksheets and a deleted item's filters and pages.
  Each autosaves and is one undo step.
- **Named LAMBDAs from the GUI's formula list.** `Name = LAMBDA(p, …,
  body)` on the last line defines a named LAMBDA, parsed by
  `parse_definition` and stored as `improv define` stores it; an existing
  name is redefined under its id, so its callers recompute. A redefinition
  that breaks a caller is refused. Each is autosaved and one undo step, and
  the model browser lists them.

- **`improv.status` shows each logical model's memory, and
  `improv.max_model_memory` caps it.** Two new columns, `fold_bytes` (the
  fold state of the model's aggregated bindings) and `engine_bytes` (its
  live engine and input cells), estimate the heap the model holds in the
  sync worker, as of its last apply. They come from the sizes of what the
  worker holds and match the live heap within about 10 %. The new GUC
  `improv.max_model_memory` (MB, reloadable, 0 = no cap, the default) refuses
  a model whose live state would exceed it: the worker logs why, sets the
  model's `last_error`, drops its live state and retries it with backoff,
  instead of growing until the backend is OOM-killed. New in
  `improv_engine`: `Engine::estimated_bytes`; in `improv_pg_model::live`:
  `Mapper::fold_bytes` and `inputs_bytes`. The 0.10.0 → 0.11.0 update adds
  the columns.
- **`TEXTSPLIT` takes Excel's `match_mode` and `pad_with`:**
  `TEXTSPLIT(Code, "x", "", FALSE, 1 INTO Part)` splits on `x` or `X`
  (match_mode 0 is exact, the default; any other value is `#VALUE!`).
  `pad_with` is accepted; it pads the short rows of a 2-D split, and a
  row delimiter is still `#VALUE!` (now a documented difference from
  Excel, with the reason), so it changes nothing yet. Both were argument
  count errors before. Goldens from Excel's documentation; LibreOffice
  25.2 and Gnumeric have no `TEXTSPLIT`.
- **`""` inside a text literal is one `"`**, as in Excel: `"say ""hi"""`
  is the text `say "hi"`. It was a parse error, so no formula changes
  meaning. The GUI formula bar prints such text the same way, so a formula
  with a `"` in a literal shows as DSL instead of controlled English.
- **Named arguments in formulas:** `PMT(0.05, 12, Loan, type => 1)`,
  `XLOOKUP(Id, Key OVER Row, Name, search_mode => -1)`,
  `FIXPOINT(0, LAMBDA(r, r / 2 + 1), max_iter => 50)`. After the positional
  arguments, `name => value` sets a parameter by its Function Reference
  name (case-insensitive), each once and not one already given by
  position. A skipped optional parameter takes its documented default
  (the reference now writes it: `[fv=0]`, `[if_not_found=NA()]`,
  `[lower_tail=TRUE]`); one without a default cannot be skipped. Functions
  with a repeating parameter (`SUM`, `LINEST`, `IFS`) take arguments by
  position only. A misspelt name suggests the right one. The formula is
  stored and shown as the positional call, so saved models are unchanged.
  The GUI and TUI editors offer `name => ` for the call's remaining
  parameters, and signature help follows a named argument. New in
  `improv_core_model::functions`: `FnDef::param_index`, `param_name`,
  `param_default`, `closest_param`, and `complete_named`; `call_at` maps a
  named argument to its parameter.
- **`improv.commit_capture = 'rows'`: commit mode recomputes only what a
  transaction touched.** Commit mode recomputed the written tables'
  dependents in full at every `COMMIT` (2.1 s at 2.5M rows). Set the GUC
  to `rows` before `improv.set_sync_mode(model, 'commit')` and entering
  the mode installs statement triggers that capture the touched
  coordinates, so `COMMIT` recomputes only those: a 1,000-row INSERT
  commits in 145 ms, ten one-row INSERT statements in 112 ms. The
  triggers cost about 30% on a 1M-row INSERT. A write the capture did not
  see, a `TRUNCATE`, partitioned bound tables and aggregating formulas
  fall back to the full recompute. The default, `relations`, is
  unchanged: no triggers on your tables.

- **pg_improv: the resource limits left in D7.** If `max_worker_processes`
  leaves no room for the sync worker, `improv.status` says the worker is
  not running and names the setting. `wal_keep_size` turns out not to
  limit the slot. On disk full while writing results, logical mode reports
  the error in `last_error`, leaves nothing half-written, and keeps the
  worker and the other models going. The new `tests/limits.sh` checks all
  three, and `ci/pg_improv.sh` runs it.
- **pg_improv: the full privilege matrix**, in the README's Privileges
  and summarized in the guide's Postgres page. It covers superuser,
  `improv_admin`, owner, `SET` member, `improv_user`, writer and `PUBLIC`
  against every API action and read, and `tests/privileges.sh` checks each
  cell.
- **pg_improv: `improv.models`**, a view listing every model with its
  owner, sync mode and result schema, plus `may_change`, which says
  whether the caller may act as its owner. It follows the catalog's read
  policy.
- **pg_improv: the `improv_user` and `improv_admin` roles.** `CREATE
  EXTENSION` (and the update to 0.11.0) makes them when missing.
  `improv_user` is what a non-superuser needs to build models: `USAGE` on
  schema `improv`, `EXECUTE` on the API, and the catalog DML that
  row-level security confines to its own models. Result schemas are now
  made by the extension, owned by the model's owner, so a builder needs no
  `CREATE` on the database. `improv_admin` grants and revokes
  `improv_user`. It does not act on other roles' models, because that
  would mean acting as their owners; only a superuser does. `DROP
  EXTENSION` keeps both roles. `drop_model` and `drop_measure` drop result
  tables as the model's owner, so a member of the owner with `SET` but not
  `INHERIT` may drop them too.
- **Release sums, signatures and SBOMs.** Every GitHub Release carries
  `SHA256SUMS` over all its files, `SHA256SUMS.sigstore.json` (a cosign
  keyless signature from the release workflow's GitHub OIDC identity,
  logged in Rekor), and a CycloneDX SBOM per binary, target and extension.
  `ci/release-attest.sh` makes them, and runs locally without the signing.
  Verifying a release is in the guide's Running page and in
  CONTRIBUTING.md.
- **improv-server: token scopes, a token file, limits, an audit log, `/v1`
  and OpenAPI.** Each token has a name and a read or write scope; the
  read routes take either, `POST /cells` and `/eval` with
  `"persist": true` need write. `IMPROV_API_TOKEN_FILE` reads
  `name:scope:secret` lines, so secrets need not sit in the environment;
  the existing variables still work (`IMPROV_API_TOKEN` is a write token).
  `IMPROV_MAX_BODY_BYTES` sets the body limit (default 1 MiB), and
  `IMPROV_RATE_LIMIT` a per-token (or per-address) limit, 600 a minute by
  default, answering 429 with `Retry-After`. Every write, allowed or
  refused, is logged as a JSON line (who, route, model, status) to stderr or
  `IMPROV_AUDIT_LOG`. Routes are served under `/v1`, the old paths kept as
  aliases; `/v1/openapi.json` serves `docs/openapi.json`, which a test
  keeps in step with the router. The guide's server page gains Audit log
  and Deployment (TLS through Caddy or nginx) sections.
- **What 1.x promises:** [Compatibility](docs/src/compatibility.md), a new
  Reference page. For each surface (formulas, the pg_improv functions,
  GUCs, result tables and `improv.status`, model files, the CLI's arguments
  and exit codes, the `/v1` HTTP API, the DuckDB functions and version
  floor) it says what is stable, what a 1.x minor may add, and how a
  deprecation works. The pg_improv catalog tables are internal, and the
  Rust crates are not a stable API in 1.x (J2 first).
- **pg_improv's upgrade test covers every release on every major.**
  `tests/upgrade.sh` checks that each released version (0.8.0, 0.8.1,
  0.9.0, 0.10.0) has a chain of update scripts to this one and that
  `ALTER EXTENSION pg_improv UPDATE` finds a path from each. Then, on the
  Postgres major it runs on (CI: 15, 16, 17 and 18; 0.8.x shipped for 17
  only), it updates a database from each release, with one model in each
  sync mode that release had (logical, trigger, manual, and commit from
  0.10.0), and checks every model's results, the 0.11.0 owner and
  row-level security, the worker, `define`, `pg_dump` and commit mode.
  Each release's build is cached (`PGI_OLD_CACHE`, default
  `~/.cache/pgi-old/<version>/<major>`, and an `actions/cache` in CI), so
  the whole matrix takes under a minute per major once warm. The test now
  runs Postgres from a private copy of the install, so it never writes the
  system's extension directories.
- **A weekly scale regression gate** (`.github/workflows/scale-gate.yml`,
  also run by hand). It runs the v0.10.0 benchmark's probes at sizes that
  fit a GitHub runner: the engine's wide, measures and pagerank probes,
  `stress.rs` at 100k cells, `improv import-csv` of 100k cells into
  Mentat, and pg_improv's `tests/scale.sh`. It fails when a probe is more
  than 25% slower than `docs/reviews/bench/baseline.json`. Each time is
  taken relative to a reference workload (`reference.rs`, no Improv code)
  measured in the same run, so a slow or fast runner does not move the
  result. `docs/reviews/bench/scale-gate.py` runs and checks the probes,
  and writes a new baseline.

- **Concepts, operations and troubleshooting guides.** The guide gains
  Concepts (the ideas before the syntax), When to Use Improv (each wrong
  fit, what to use instead, and the measured limits), and an Operations
  part: Monitoring (`improv.status` column by column, the `improv_db`
  slot, the worker's log lines, alert rules, the HTTP server), Capacity
  Planning (sizing formulas and a worked 2.5M-row example), Backup and
  Restore and Operations runbooks (each procedure tested on PG 18), and
  Troubleshooting (every formula error message, CLI errors, "why is this
  slow"). `docs/ops/` ships a postgres_exporter queries file and a
  Grafana dashboard. The guide's contents are regrouped into Guides,
  Operations, Reference and Design.
- **Exponent literals in formulas:** `1e-10`, `2.5E+3`, `6.02e23`. Before,
  `2e3` was a parse error and FIXPOINT's tolerance had to be written
  `0.0000000001`. An exponent without digits (`1e`, `1e+`) is a located
  error; one that overflows a 64-bit float (`1e999`) is the error `number
  out of range` (not infinity, and not Excel's `#NUM!`), and one that
  underflows reads as 0. Names are unaffected, since a name never starts
  with a digit: `e`, `E` and `e1` are still measures. The GUI formula bar
  prints such numbers back in exponent form (below 1e-6 and from 1e21), so
  they stay editable, the controlled English reads and writes them
  (`price minus 1e-10`, and now `2.5`, which split at the point before),
  DuckDB's `improv_calc` and pg_improv's `plimprov` accept them, and
  `improv_core_model::parser::number_literal` is the shared printer.
- **Differences from Excel**, a section of the formula guide
  (`formulas.md`): every place the language departs from Excel on purpose
  (`==` for equality, `NOT` and `^` precedence, no coercion, case-sensitive
  `==`, dates as timestamps on LibreOffice's serial numbering, missing
  cells, `#N/A` for Excel's `#CALC!`, lists `INTO` a category, variadic
  `FREQUENCY` bins, `TEXTSPLIT`, no volatile functions), with what Excel
  does and why. Five that look accidental are planned as follow-ups
  (road-to-1.0 plan, E5).
- **The formula language's stability policy for 1.x**
  ([Language stability](https://gburd.github.io/improv/formulas.html#language-stability)): a 1.x
  release may add functions, optional trailing arguments, and syntax that
  is a parse error today. It will not change the result, result type or
  categories of a valid formula (except a documented bug fix, listed under
  Fixed), a function's name or argument order, precedence, or the stored
  function ids. A deprecated form keeps working, warns in the editors, and
  is removed only in 2.0.
- **A man page for every command and surface, generated from the
  parsers.** `improv(1)`, one page per command in the git style
  (`improv-import-csv(1)`, `improv-set(1)`, … 23 in all),
  `improv-gui(1)`, `improv-tui(1)` and `improv-server(1)` are built from
  the clap definitions and the hand-written sections in `crates/cli/man/`;
  `improv-functions(7)` from the function registry, the same source as the
  guide's Function Reference. New hand-written pages: `improv-formulas(7)`
  (the language), `pg_improv(7)` (the SQL API and settings) and
  `improv-files(5)` (the model file, the CSV import format, the DuckDB
  model text). `cargo test -p improv_cli` fails when `docs/man` is stale
  or `groff -man -ww` warns; `UPDATE_DOCS=1 cargo test -p improv_cli`
  regenerates it. The release archive installs them as `man/man{1,5,7}`.

- **Shell completions** for `improv`, `improv-gui`, `improv-tui` and
  `improv-server`, in bash, zsh and fish, generated from the same parsers
  into `docs/completions/` (checked for drift the same way) and shipped in
  the release archive's `completions/`.
- **pg_improv records each model's owner.** `improv.model.owner`
  (`regrole`) is the role that called `create_model`. The update from
  0.10.0 fills it from the owner of each model's result schema, which
  `create_model` made as the caller; a model without one gets the
  bootstrap superuser and a NOTICE.
- **`crates/pg_improv/tests/privileges.sh`** (in `ci/pg_improv.sh`): a
  bound table with a row-level security policy that shows the owner half
  its rows gives results over that half in trigger, commit, logical and
  manual + `recalc` modes, whoever writes the table.

### Changed

- **The GUI runs on egui and eframe 0.37** (was 0.29), the newest release
  (H4). The NeXTSTEP look is kept; text renders a little differently, the
  formula enable boxes draw filled, and the empty formula line's hint is
  gray. Ctrl+Q again goes through Quit's check for an unsaved in-memory
  model (egui 0.37 would close the window by itself). `cargo deny` allows
  egui's Ubuntu font licence and no longer needs three advisory ignores.
- **FIXPOINT holds 34% less memory per edge, and a warm re-solve is
  31% faster** (B8, in part). At 10M edges (PageRank, 100k nodes) the
  live engine went from 845 to 556 bytes per edge, peak RSS from 13.3 to
  10.1 GB, and the re-solve after one edge's weight changes from 9.7 to
  6.6 s. The FIXPOINT host evaluator keeps a reduction's rows in flat
  vectors (it held two vectors per row), and a measure's cell order
  stays put across an edit, so the row layouts still fit. A sum over a
  large category whose groups are sparse (`SUM(W OVER Dst)` of an edge
  list, a few cells per node) reduces in one level: its blocks held a
  row or two each and cost two arrangements. With exact sums the result
  is the same bits either way. The 500 bytes per edge and 2× re-solve
  targets are not met yet; what is left is in the road-to-1.0 plan, B8.
- **A category growing past 1,024 items no longer rebuilds** (B4(b)).
  Over more than 1,024 items the simple reductions reduce in blocks, and
  the live engine (`Engine::serves`, so also pg_improv's logical worker)
  treated the crossing as a change of plan and rebuilt the model. With
  exact sums, the blocked `SUM`, `AVERAGE`, `MIN`, `MAX`, the counts and
  `AND`/`OR`/`XOR` give the flat results bit for bit, so new items keep
  arriving as data. `PRODUCT` and `SUMSQ`, whose blocked rounding
  differs, still rebuild once at the crossing. `MIN` and `MAX` now order
  `-0` below `0` (they took either, by position).
- **`SUM` and `AVERAGE` are exactly rounded.** They add every value
  with no rounding (a fixed-point superaccumulator) and round the total
  once to the nearest double, in every evaluation path: the flat reduce,
  the two-level reduce of a category of more than 1,024 items, the live
  engine and the FIXPOINT host step. A flat and a blocked sum of the same
  values are now bit-identical whatever the grouping; before, Neumaier
  compensation was the exact sum's nearest double except under extreme
  cancellation. No golden moved (the 10,000-value goldens were already
  exact). `PRODUCT` and `SUMSQ` are unchanged. The cost (none
  measurable on the 1M-item `SUM` probe) is in the guide's Formula
  Language page.
- **Saves write what changed** (B12). `improv set` and `stream` save only
  their cells; `add-*`, `define`, `register-ext`, `scenario` and
  `save-view` save structure without re-reading the cells. On the 1M-cell
  store `improv set` takes 5.3 s, all of it the load (it took 13.4 s; the
  save is now milliseconds). The GUI's autosave after a cell edit, an
  undo, a formula or a new category writes only what the edit changed: a
  cell edit on the 1M-cell store takes 64 ms in total, of which the save is
  16 ms (it took 8.0 s on the UI thread). A failed autosave's changes are
  kept and written by the next save. The TUI's saves (`w`, saving a view,
  the quit autosave) write the difference from the last save. Opening a
  Mentat store no longer re-transacts an installed schema: 0.21 s and
  490 MB less per open of a 1M-cell store, which every GUI and TUI save
  paid. Imports and refreshes still do the full save.

- **Mentat 1.18.0** (was 1.16.0). Saving a large model is linear again:
  identity upserts and lookup-refs no longer scan the whole datom view per
  value. `import-csv` of 1M rows takes about 105 s; under 1.16.0 it did not
  finish in 15 min. At 200k rows it went from 99.5 s to 16.1 s, and a re-save
  from 185 s to 21 s. Reads are unchanged, and stores written by 1.16.0 open
  as they are (`docs/reviews/2026-10-23-mentat-1.18-upgrade.md`).

- **DuckDB `improv()` over 2.5M distinct coordinates: 11 s and 2.34 GB is
  now 4.6 s and 1.47 GB** (DuckDB v1.5.6; v2.0: 4.7 s, 1.49 GB). The
  results are no longer turned into a row of owned strings per cell at
  bind time: they stay in the engine's form, and each output chunk writes
  its 2,048 rows from them. The cells are sorted with a key per
  comparison, not one allocated per cell. The loaded inputs move into the
  model instead of being copied, so they are never held twice. New in
  `improv_duckdb_model`: `cells` and `Cells` (a range at a time);
  `run` still returns every row.
- **The engine holds 63% less memory per cell, and evaluates 3× faster
  (B7).** A measure that joins measures of different categories
  (`Revenue = Price * Quantity`) is no longer collapsed by a `reduce`
  afterwards, nor is a single-result reduction, which saved two copies of
  every cell; the broadcast joins once, not twice; and coordinate keys stay
  inline. At 5M cells: the live engine 732 → 269 bytes per cell,
  `evaluate`'s peak RSS 3.38 → 2.35 GB, `evaluate` 13.5 → 4.5 s,
  `Engine::new` 14.2 → 6.0 s. Results are unchanged. The heap profile and
  the out-of-core decision (deferred past 1.0) are in
  `docs/reviews/2026-10-23-engine-heap-profile.md`.
- **improv-server: an unknown token gets 401, not 403.** 403 now means the
  token is valid but its scope is too narrow. A 401 carries
  `WWW-Authenticate: Bearer` and a JSON error body.
- **pg_improv trigger mode is 3x faster per statement, and 20x with an
  index.** A trigger-mode statement read each bound table once per
  binding, serially: pgrx ran the scoped load read-write, which kept
  Postgres from using parallel workers. It now finds the touched rows in
  one read-only (parallel) scan per table, reads them back by `ctid` for
  every binding, and reads only the touched coordinates' result rows.
  Integer, text, `bool`, `numeric` and `uuid` dimension columns compare
  as themselves, so an index on the bound dimension columns serves the
  scan. At 2.5M rows (PG 18): a one-row INSERT takes 105 ms (was 310),
  ten in one transaction 900 ms (was 2.9 s), a 1,000-row INSERT 159 ms
  (was 370); with an index on the dimension columns, 15 ms, 50 ms and
  79 ms. The guide's Postgres page says when to add the index.

- **The logical worker folds text `min`/`max` under the column's
  collation.** Before, every change to a text `min` or `max` binding
  reloaded the model. The fold now orders texts by the value column's
  collation: bytes for `C` and `POSIX`, Postgres's own compare
  (`varstr_cmp`) for any other deterministic one. A column with a
  nondeterministic collation, where only Postgres can tell which texts
  are equal, reloads on a change to its `min`, `max` or `count_distinct`
  (the rebuild reason is `nondeterministic collation`). Before,
  `count_distinct` compared bytes there and could count `Apple` and
  `apple` twice under a case-insensitive collation.
- **Float sums in the logical worker are exact and order-free.** A
  `float4`/`float8` column's `sum` and `avg` keep the floats' exact sum
  (a fixed-point accumulator) and round once, so the result no longer
  depends on the order the changes arrived in. A fresh `sum` adds floats
  in scan order and can still differ in the last bits; the guide's
  Postgres page documents this. An `avg` of a `numeric` column keeps its
  scale after deletes.
- **pg_improv: `what_if` is for those who may act as the model's owner,
  and computes as the owner.** It read as its caller, so a caller who saw
  other rows than the owner got deltas that came from what they could see,
  not from their edits. Once items became owner-only it would have
  returned nothing. Other roles now get `permission denied for improv
  model "m": what_if needs to act as its owner, alice (see Privileges)`.
  It then reads the bound and result tables as the owner, as `recalc`
  does. To give a role `what_if`, the owner either grants membership
  (`GRANT alice TO analyst WITH INHERIT FALSE, SET TRUE` on PG 16+, `GRANT
  alice TO analyst` on 15), which also lets the role change the owner's
  models, or creates a `SECURITY DEFINER` wrapper for one model and grants
  `EXECUTE` on it, which gives `what_if` on that model and nothing else.
  Either way the role sees results computed from what the owner can read.
  The pg_improv README's Privileges section has the wrapper's text.

- **`improv` parses its arguments with clap.** Every invocation that worked
  still works, with the same output (a test, `crates/cli/tests/compat.rs`,
  pins them). What changed: `--help` and `improv help <command>` are clap's,
  with a page per command; `-V`/`--version` print `improv <version>` as
  before. **A usage error (unknown command, missing or malformed argument)
  now exits 2, not 1**, and prints the usage line after the message; the
  message itself is unchanged (`missing argument <db>`, `<measure-id> must
  be a number, got 'x'`, …). Errors from the model itself still exit 1.
  `--at=Time=Q1` and `--` before an argument now work as clap allows.
  **An argument a command does not take is an error** (exit 2): the hand
  parser ignored it, so `improv eval m.db 102 --scenrio high` evaluated
  without the scenario and `improv init m.db extra` succeeded.
- **`improv-gui`, `improv-tui` and `improv-server` parse their arguments
  with clap**, and gain `--help` and `--version`. Their arguments are
  unchanged (`improv-server [model] [addr]`, `IMPROV_ADDR` when `addr` is
  not given). An extra argument is a usage error (exit 2): `improv-server`
  panicked on one, and `improv-tui` with no model now exits 2 (it exited
  1).
- **Adding items to a wide category is linear, not quadratic.**
  `Model::add_item` and `ItemInterner::register` (CSV/SQL import, every
  pg_improv load, DuckDB `improv()`) scanned the category's item list once
  per item. 300k items took 12.5 s through `add_item` and now take
  40 ms (1M items: 140 s, now 0.15 s); DuckDB `improv()` over one
  300k-item category went from 38 s to 1.6 s.
- **Defining many measures is linear, not quadratic.**
  `Model::measure_by_name` and `category_by_name` scanned every measure
  (category) per lookup; they now go through a name → id index the model
  builds on first use (never saved). Parsing 20k chained definitions took
  558 ms and now takes 25 ms.
- **One edit under `SUM`/`AVERAGE`/`MIN`/`MAX`/`COUNT` … over a large
  category is incremental.** Over more than 1,024 items those reductions
  (and `PRODUCT`, `SUMSQ`, `AND`, `OR`, `XOR`, `COUNTA`) reduce in two
  levels, by blocks of 1,024 item ids, so an edit re-reduces one block:
  `SUM(X OVER W)` over 1M items takes 0.4 ms per edit (0.6 s before).
  Fractional `SUM`/`AVERAGE`/`PRODUCT`/`SUMSQ` over such a category are a
  fixed two-level summation and may differ from a single pass in the last
  bits; at up to 1,024 items results are unchanged.
- **Edits cost less per tracked measure.** A measure that maps one input or
  map measure (`M = X + 1`, `-X`, `X * 2`) no longer gets a collapse
  operator and arrangement of its own, and the live engine has one output
  probe instead of one per measure: at 20,000 such measures an edit takes
  0.13 s (0.73 s before), and the engine uses 1.4 GB (3.4 GB before).
- **`improv_engine::CoordKey` is a `SmallVec<[(u32, u32); 3]>`** (was a
  `Vec<(u32, u32)>`): a key of up to three categories needs no heap
  allocation. `evaluate` of a 1M-cell grid takes 2.2 s (4.3 s), 5M cells
  12.7 s (27.7 s), with 10–15 % less memory; a single-cell edit 56 µs
  (73 µs). API: build keys with `CoordKey::from_slice`, `.into()` from a
  `Vec`, or `improv_engine::smallvec::smallvec![…]`, and look them up by
  slice (`map.get(&[(c, i)][..])`).
- **A live engine keeps two fewer copies of its input cells.** `Engine`
  no longer shadows every input cell (nothing read the copy), and the
  worker frees the seed once it has applied it: a PageRank FIXPOINT over
  10M edges peaks at 15.0 GB (16.8 GB before), about 1.0 kB per edge in
  the engine (1.2 kB).
- **`count_distinct` bindings load about 4x faster.** pg_improv, `storage_pg`
  and the DuckDB `improv()` function read them as `count(v)` over
  `SELECT DISTINCT dims, v` (two hash aggregates) instead of
  `count(DISTINCT v)`, which sorted every fact row by its text keys. On
  2.5M rows the load query drops from 4.5 s to 1.1 s. Results are
  unchanged, NULLs included. `recalc` and a `commit`-mode transaction on
  the benchmark model drop from 5.6 s to 2.1–2.4 s.
- **pg_improv 0.11.0: one replication slot per database, not per model.**
  Logical-mode models share the slot and publication `improv_db` (the
  union of their bound tables, kept by the new `improv.sync_publication()`).
  The sync worker decodes the WAL once per poll and routes each change by
  table to the models bound there; each model records its own position
  with its result writes, so a crash re-applies nothing twice, and a
  failing model rebuilds from its tables on its retry (backing off from
  0.5 s to 60 s) instead of holding the slot back. One standby snapshot is logged per poll, not one
  per model. At 1,000 small models a one-row change used to wait 5–70 s and
  a write touching every model 97 s. `ALTER EXTENSION pg_improv UPDATE`
  drops the old `improv_<model>` publications, and the worker drops their
  slots and catches each model up with one rebuild. `improv.status` reports
  `slot = 'improv_db'`.
- **`improv.what_if` loads only the edited coordinates** when every edit
  has the same categories and the chain they feed is element-wise (as in
  trigger mode): 0.27 s instead of 5.3 s for a one-cell edit on 2.5M
  rows. Other edits still load the whole model.

### Fixed

- **FORECAST.ETS no longer panics on a target past 2⁶⁴ steps.** A target
  far beyond the series (1E300 on a series of dates milliseconds apart)
  saturated the step count, and the next step overflowed; it now
  saturates too. Found by the reduction contract property test.

- **Evaluating a deep formula no longer overflows on Windows.** `evaluate`
  ran on the caller's thread, 1 MiB on Windows, where a formula at the
  depth limit (40) overflowed; the live engine's worker had the platform
  default too. Both now run on an 8 MiB engine thread.

- **A formula nested too deeply no longer makes a model unopenable.** A long
  operator chain (about 63 `+` terms) or deep nesting was accepted and saved,
  then every `list`/`show` failed with "recursion limit exceeded". A formula's
  tree may now be at most 40 levels deep (`MAX_FORMULA_DEPTH`) and 100,000
  nodes once `LET` and LAMBDAs are expanded (`MAX_FORMULA_NODES`); past
  either, the parser says "formula nests too deeply (N levels; the limit is
  40)" or "formula is too large", at the operator where a chain passes it or
  the expression's start. Every entry point checks: the CLI, the GUI and TUI
  editors, controlled English, `improv.define`, `LANGUAGE improv`, the DuckDB
  model text, and named-LAMBDA expansion. A `LET` chain that doubles per
  binding fails at once instead of taking seconds.
- **Formulas saved before the limit keep working.** One stored as text (the
  Postgres catalog, `LANGUAGE improv`) loads up to 256 levels, so a 45-term
  sum defined in 0.10 still computes. Past that, the error names the measure,
  and `drop_measure` or `define(…, replace => true)` of it still work. One
  stored as JSON and too deep to read back loads as `#REF!` with a
  description saying why, instead of making the model unopenable.
- **The guide's examples, checked against the product** (the pre-1.0
  docs review, `docs/reviews/2026-10-23-docs-review.md`). Getting
  Started's quick start now shows the line `add-derived` prints, and runs
  as a test. In The Formula Language, the immediately-called LAMBDA
  example is in parentheses (as written it parsed as a named LAMBDA and
  failed), and the page says the `-- notes` are not formula syntax. Improv
  in DuckDB gives the parse error's real position. Running Improv's
  quality gate leaves out both extension crates, so its `cargo fmt` line
  works.
- **`crates/pg_improv/tests/finance.sh` passes again, and CI runs it.**
  It waited for four replication slots, one per model, but since 0.11.0
  a database's models share the one slot `improv_db`, so the guide's
  family-finance example failed its logical-sync check. It now waits for
  that slot, and `ci/pg_improv.sh` runs it on every major.
- **`improv-server` sees other writers (H9).** It cached the model and
  served that copy until one of its own writes was refused with 409, so a
  CLI `set` stayed invisible to `GET /measures/:id/values`. Each request
  now checks the store's high-water mark first (Mentat's newest
  transaction, a Postgres model's `improv.model_version`: one query on a
  kept connection) and reloads when it moved. A write that races another
  writer's save still gets 409.

- **A wide GUI grid draws only its visible columns.** Rows were
  virtualized, but every row laid out every column, off screen or not:
  at 1,000 × 1,000 cells a frame took 125 ms (8 fps), idle or scrolling.
  Cells past the window's edges are now skipped, and a row stops at the
  first column past the right edge. The same grid draws in 7.4 ms (135
  fps) idle, 7.5 ms scrolling down and 9 ms scrolling right (release
  build, headless, tessellation included).
- **A GUI cell edit no longer clones the model.** Every grid edit took
  a whole-model copy for its undo step (170 ms at 1M cells), and undoing
  it rebuilt the engine (2 s). An edit's undo step is now the cell's
  previous value, put back through the live engine: at 1M cells an edit
  takes 66 ms instead of 209, and its undo 52 ms instead of 2 s.
  Structural changes still record the whole model.
- **A failed GUI undo or redo can be retried.** When the save behind an
  undo failed, the undo stack got the current model back instead of the
  undo point, so the retry, once the store was writable again, changed
  nothing and the step was lost. Redo had the same fault.
- **The GUI says why a save failed.** A save conflict now reads "another
  program changed this model since it was opened, so the change was not
  saved and nothing was overwritten. Choose File ▸ Revert to Saved…",
  and a full disk (SQLite's "database or disk is full", or the "disk I/O
  error" it reports when the disk fills as it grows a side file) says the
  disk is full. Before, the backend's text was shown as is. New tests
  kill -9 a process mid-save and reopen the store (every acknowledged
  save there, nothing of the killed one, `integrity_check` ok), fill a
  real disk during saves (a tmpfs in a user namespace), and run two
  writers against one store.
- **A Mentat store forgets what the model dropped.** `save_model` diffed
  only cells, so a category, item, measure or view the model no longer had
  stayed in the file and came back on the next load. An undone add in the
  GUI (a new derived measure, say) reappeared after a reopen. The save now
  retracts them in the same transaction, as the Postgres backend already
  deleted them. Likewise the last named LAMBDA, scenario or external
  function a model drops: the save skipped an empty meta blob, so the old
  one stayed.
- **`pg_ctl stop -m fast` no longer hangs on the pg_improv sync worker.**
  The worker saw SIGTERM only between polls, so a fast shutdown waited for
  the poll in progress. A large apply (a 300k-row batch) ran past
  `pg_ctl`'s timeout, and the stop failed with "server does not shut
  down". SIGTERM is now Postgres's own `die` handler, so the worker stops
  at its next interrupt check, in under a second, with `FATAL: terminating
  background worker "pg_improv sync" due to administrator command`. It
  restarts from the slot position, so no change is lost.
- **`R.QTUKEY` no longer stalls on small probabilities with nranges > 1.**
  It inverted `R.PTUKEY`, a double integral, by up to 65 bisections:
  `R.QTUKEY(1E-10, 2, 2, 19)` took 8 s in a debug build, and the property
  suite timed out on `R.QTUKEY(1E-300, 2, 2, 19)`. It now runs a regula
  falsi on log p against log q, about a dozen integrals and at most 32
  steps (R's qtukey uses a secant). Results agree with the bisection to
  1e-12 where `R.PTUKEY` is smooth, and the goldens are unchanged.
- **`LINEST` and `LOGEST` drop collinear x's**, as Excel documents
  ("removes any redundant X columns"), instead of `#NUM!`. An x that is a
  linear combination of the x's before it (or, with `const`, a constant x)
  gets m = 0 and se = 0, the others fit without it, and df gains one per
  dropped x. `LINEST(Y, X, D OVER T, TRUE, TRUE INTO K)` with D = 2·X was
  `#NUM!`; it is now Y's fit on X alone, with a 0 for D. Goldens from
  Gnumeric 1.12.57, which drops them the same way (dataset `C` in
  `array_reduce_goldens.tsv`); LibreOffice 25.2 returns an
  ill-conditioned fit or `#VALUE!`. One x was already dropped this way.
- **`UNIQUE` ignores case**, as Excel's does (and LibreOffice's and
  Gnumeric's): `"Fig"` and `"fig"` are one value, kept in its first
  spelling, and with `exactly_once` they count as a repeat. Before, text
  differing only in case stayed apart: `UNIQUE` of `pear, Apple, fig,
  apple, kiwi, Fig` was all six, now `pear, Apple, fig, kiwi`. Numbers,
  booleans and dates are unchanged. Goldens in
  `array_reduce_goldens.tsv`.
- **Number to text uses Excel's General form.** A number joined to text
  (`"x" & n`, `CONCAT`, `TEXT(n, "General")`), shown in the grid, or
  returned by DuckDB's `improv_calc_text` switches to an exponent below
  1E-4 and from 1E+15, with 15 significant digits, as Excel (and C's
  `%.15G`) does. Before: `"x" & 1e21` was `x1000000000000000000000`, now
  `x1E+21`; `"x" & 1e-10` was `x0.0000000001`, now `x1E-10`; `"x" &
  1.5e-7` was `x0.00000015`, now `x1.5E-07`. Numbers from 1E-4 to under
  1E+15 are unchanged. Goldens: `numtext_goldens.tsv`
  (`scripts/goldens/numtext.py`), checked against LibreOffice and
  Gnumeric, which differ from Excel and each other at the switch points
  (LibreOffice writes `1E+021` and switches at 1E-15 and 1E+16; Gnumeric
  keeps 17 digits).
- **pg_improv: a failed logical apply rolls back.** The sync worker
  committed a model's transaction even when its apply failed, keeping the
  result rows written before the error. Now the transaction aborts, so a
  failed apply (disk full, a constraint on a result table) writes nothing,
  and the abort releases everything the error left held.
- **`SUM` and `AVERAGE` are compensated sums: the exact sum's nearest
  double.** They now add with Neumaier compensation in every evaluation
  path, flat and two-level. Before, a sum of fractions could miss by
  tens of ulps in one pass and, over more than 1,024 items, a few ulps
  in the two-level reduce (which differed from 0.10.0's one pass). Now
  `SUM(0.1, 0.2, 0.3)` is `0.6` (was `0.6000000000000001`), and over
  10,000 fractional values `SUM` is bit-exact against mpmath where the
  old two-level sum missed by an ulp and a left fold by 14 to 18. A sum
  that was already exact (integers) is unchanged, and no existing golden
  moved. `PRODUCT` and `SUMSQ` are unchanged. The decision and its cost
  (none measurable on the 1M-item edit) are in the guide's Formula
  Language page.

- **`-0 == 0` is TRUE.** `==` and `!=` compared numbers by bit pattern, so
  `ROUND(-0.4, 0) == 0` and `0 * -1 == 0` were FALSE while `<=` said TRUE.
  Numbers now compare numerically (NaN stays unequal to itself); other
  values compare exactly, as before.

- **The coordinate-codec fuzz target builds again.** `CoordKey` became a
  `SmallVec` (no `Arbitrary`), so it fuzzes the pairs as a `Vec`. Its
  lockfile, last refreshed at 0.5.0, is current, and CI now checks that the
  fuzz targets build.
- **The function reference's date intro said serial date 1 is
  1900-01-01**, which is Excel's numbering. Improv numbers as LibreOffice
  does (1 is 1899-12-31, 61 is 1900-03-01); the text now says so.
- **`improv define` and `add-derived` refuse a formula cycle.** They saved
  formulas that depend on each other in a loop (`A1 = B1 + 1` with
  `B1 = A1 * 2`), and every later `eval` of them failed. Now the command
  fails and saves nothing. The engine names the loop in its error, everywhere:
  `formula cycle: A1 → B1 → A1` (was `unsupported plan node in v1 dataflow
  builder: cyclic measure dependency at MeasureId(300)`).
- **`improv refresh-all` reports measures in id order.** It walked a hash
  map, so the order of its lines changed from run to run.
- **pg_improv: the idle sync worker no longer floods the server log.**
  Every poll decoded the slot, and Postgres logs two LOG lines per decode
  ("starting logical decoding for slot improv_db", "logical decoding found
  consistent point"), about 310 MB a day at the default `poll_ms`. A poll
  now decodes only when WAL was written since its last decode, and it
  decodes with `log_min_messages = fatal`.
- **pg_improv: `pg_reload_conf()` reaches the sync worker.**
  `improv.poll_ms` and `improv.max_changes` changed only when the worker
  restarted. pgrx's latch wait never reread the configuration; the worker
  now does that on SIGHUP.
- **pg_improv: `pg_upgrade` carries logical-mode models (PG 17 → 18).** The
  sync worker exits in binary-upgrade mode, where it had held the slot that
  `pg_upgrade --check` reads ("replication slot improv_db is active"). An
  idle worker no longer writes WAL: two commit records a poll, which kept
  the slot from ever catching up, so `pg_upgrade` refused it. The
  README's "pg_upgrade" section gives the procedure, including from PG 15
  and 16 (drop the slot first, and the worker rebuilds), and
  `tests/pg_upgrade.sh` tests it.
- **pg_improv: failover.** On PG 17+ the sync worker makes `improv_db` a
  failover slot. With `sync_replication_slots` on a standby, the models
  continue on the synced slot after a promotion. Without it (or on PG 15
  and 16) the worker makes a new slot and rebuilds each model. `improv.status`
  works on a hot standby: `lag_bytes` was an error there, because it called
  `pg_current_wal_lsn()`, which recovery forbids. The README's "Standbys
  and failover" gives the settings, and `tests/failover.sh` tests a
  primary, a streaming standby and a promotion, in both modes.
- **pg_improv: logical mode follows partitioned tables.** The publication
  sent each partition's changes under the partition's own oid, which no
  model binds, so a model on a partitioned table followed no writes.
  `improv_db` is now `publish_via_partition_root` (set on an existing one
  too). Each partition gets the replica identity it needs, and attaching,
  detaching, dropping or truncating a partition rebuilds the model.
- **pg_improv: `DROP EXTENSION pg_improv CASCADE` no longer leaves the slot
  retaining WAL forever.** The worker saw no extension and did nothing, so
  the `improv_db` slot pinned WAL until someone dropped it by hand. It now
  drops the database's `improv_db` slot and publication when the extension
  is gone, and logs this once. The README's "Removing pg_improv" gives the
  clean order and what a bare drop leaves: the result schemas (user data)
  and `REPLICA IDENTITY FULL`.
- **pg_improv: logical mode outside `improv.database` is refused.** The sync
  worker serves one database. In any other,
  `set_sync_mode(m, 'logical')` succeeded and `improv.status` reported no
  error, with `lag_bytes` read from the served database's slot of the same
  name, while results never followed writes. It is now an ERROR, with a
  HINT naming `improv.database`, and so is `bind_measure` on a logical
  model. `improv.status` matches the slot by database, and a logical model
  outside it reports "no sync worker serves this database" in `last_error`.
- **pg_improv: `improv.max_slot_lag`** (default 4 GB, 0 = off). When the
  sync slot's restart point is further behind, the worker drops the slot
  and rebuilds each model rather than retain more WAL. Logged once, and in
  `last_error` until the rebuild.
- **pg_improv: a failed slot creation no longer blocks every slot in the
  cluster.** With `max_replication_slots` all in use, the worker's caught
  ERROR left `ReplicationSlotAllocationLock` held, since a caught error
  skips the abort that releases LWLocks. Every later slot creation or drop
  in the cluster, `pg_drop_replication_slot` included, then hung. The
  worker now releases them, reports the reason in `last_error`, and makes
  its slot once one is free.
- **pg_improv: an invalidated slot no longer stops logical sync silently.**
  When `max_slot_wal_keep_size` invalidated the `improv_db` slot, every poll
  logged "can no longer access replication slot", `improv.status` showed no
  error, and results stopped following writes. The worker now drops the
  slot, makes a new one, and rebuilds every model, and it logs this once.
  `last_error` reports the lost slot until each model's rebuild succeeds.
  Any other failure to read the slot also shows in `last_error`.
- **A plain restore of a database with a commit-mode pg_improv model
  failed.** `pg_restore` without `--single-transaction`, and `psql -f` of a
  plain dump, commit each table's data on its own and add primary keys
  last, so the commit hook's recompute upserted into a result table with no
  key yet and aborted the restore ("there is no unique or exclusion
  constraint matching the ON CONFLICT specification"). A commit-mode
  recompute is now skipped, with a NOTICE, while a result table lacks its
  primary key; the dump carries the results, and the next write or
  `recalc` recomputes. `tests/txn.sh` restores a model of each sync mode
  both ways.
- **The PGXN publish job found no cargo.** The `pgxn/pgxn-tools` image sets
  `CARGO_HOME=/usr/share/cargo`, so rustup's env file is not under
  `~/.cargo`; v0.10.0's upload failed there and was re-run by hand.

### Security

- **tokio 1.54.1** (was 1.53.1): RUSTSEC-2026-0386, `AsyncFd`'s safe
  constructors break I/O safety. Improv never constructs an `AsyncFd`; the
  bump clears `cargo deny`. pg_improv's lock has tokio only through its test
  harness, bumped too.

- **Dependencies: ctutils 0.4.5 and clipboard-win 5.4.3.** ctutils 0.4.2
  (pulled in through `postgres-protocol`'s `hmac`/`sha2`/`md-5`, so the
  server and the Postgres stores) could branch on secret values
  (RUSTSEC-2026-0385); clipboard-win 5.4.1 (the GUI's clipboard, on
  Windows) was yanked. `cargo deny check` fails on both.

- **The GUI's Postgres store refuses a model its role may not act as.**
  Under pg_improv 0.11's row security such a role sees none of the model's
  items or cells, so `improv-gui postgres://…?model=` (and the CLI) opened
  it empty. Opening now fails: "permission denied for improv model …: only
  its owner, …, or a role that may act as it may open it".

- **pg_improv models act as their owner (C1).** The logical sync worker
  connected as the bootstrap superuser and read every bound table that way,
  bypassing row-level security and table privileges, then wrote aggregates
  of rows the model's owner may not see into result tables with ordinary
  grants. Every read of a model's bound tables and every write of its
  results now runs as `improv.model.owner`
  (`SetUserIdAndSecContext(owner, SECURITY_RESTRICTED_OPERATION)`, with
  `search_path` pinned), in the worker, in trigger and commit mode (which
  ran as the writing role), in `define` and in `recalc` (which ran as the
  caller). A worker apply whose owner lost SELECT fails with a
  `last_error` naming the columns. `what_if` reads as the owner too (see
  Changed). Only a role that may act as a model's owner (a superuser, or a member
  with `SET`, the rule of `ALTER TABLE … OWNER TO`) may change the model or
  its owner: row-level security on every `improv.*` table, and a trigger on
  the owner. Before, anyone who could write the catalog could point a model
  at a superuser, or bind a table into another role's model and redefine a
  result it shared, and so publish a table they could not read. A model's
  input cells (`improv.cell`, `improv.meta`) are now readable by those
  roles only. A restore of the catalog runs as a superuser, as before, or
  as a role that may act as every model's owner (`pg_dump
  --enable-row-security --inserts`).
- **A model's items are readable only by those who may act as its owner.**
  `improv.item` holds the distinct values of every bound category column:
  the bound tables' keys. Its read policy was `USING (true)`, so any role
  with USAGE on schema `improv` could list the keys of a table it could
  not read. It now has the same owner-only policy as `improv.cell` and
  `improv.meta`, in a fresh install and in `ALTER EXTENSION pg_improv
  UPDATE` alike.
- **Writers no longer need privileges on schema `improv`.** With the
  library preloaded, any write by a role without USAGE on `improv` failed
  ("permission denied for schema improv": the commit hook looked up the
  catalog as the writer), as did any write to a trigger-mode model's table
  by a role without the catalog privileges. Those lookups now run as the
  bootstrap superuser.

- **rustls-webpki 0.103.16 and webpki-roots 1.0.10** (were 0.103.15 and
  1.0.9): RUSTSEC-2026-0382 and RUSTSEC-2026-0381, certificate paths through
  the distrusted emSign intermediates. Only libduckdb-sys's build script
  uses them (to fetch DuckDB's sources); no Improv binary links them.

## [0.10.0] - 2026-10-20

The formula language gets a function registry of 681 built-in functions
with Excel's and Gnumeric's names (0.9.0 had a few scalars): math, text,
dates, statistics, finance, lookups, arrays, LET and LAMBDA (named
LAMBDAs too), engineering, options, distributions, matrix analysis, and
`FIXPOINT` for iterative models such as PageRank. Every function has
parameter names, help, autocomplete with ghost arguments in the GUI and
TUI, and located error messages.

pg_improv 0.10.0 keeps large models live. Aggregated bindings (`sum`,
`count`, `min`, `max`, `avg` and the new `count_distinct`) and new items
apply incrementally in logical mode: on 2.5 million rows, a 1,000-row
batch is visible in about 0.1 s with no rebuild. There is a new `commit`
sync mode; you can redefine and drop measures from SQL; dimensionless
results are supported; and named LAMBDAs are kept in `improv.lambda`.

New here: a DuckDB extension, `improv`, which loads into DuckDB 1.5.6 and
2.0; Mentat 1.16.0 from crates.io; Verus-proven integer kernels; and every
release is published to PGXN.

Phases P1–P7 of the built-in functions plan: 674 functions (plus
aliases) with Excel's names, typed errors, the `IF` family,
positional forms and recurrences, lookups, list results, `LET` and
`LAMBDA`, and locale-aware entry.

### Added

- **Category parameters in named LAMBDAs.** A parameter the body uses
  where a category goes (`OVER c`, `POSITION(c)`, `RELABEL`'s categories)
  takes a category at the call, so `LOGNORM = LAMBDA(x, c, LN1P(x) /
  LN1P(MAX(x OVER c)))` is called as `LOGNORM(Authored, Person)`. A
  reduced parameter takes a measure, which keeps the body's `OVER` when
  the call expands.
- **Named LAMBDAs in pg_improv.** `improv.define(model, 'LOGNORM =
  LAMBDA(…)')` stores a named LAMBDA in the new catalog table
  `improv.lambda` (dumped with the model); the model's formulas call it
  by name. Redefining one (`replace => true`) recomputes every measure
  that calls it, in the caller's transaction, writing only the rows whose
  value changed; it is an error naming the measure when it would break
  one or change its type or dimensions. `improv.drop_measure` drops one,
  and refuses while a measure or another lambda calls it. The GUI's
  Postgres store reads and writes the same table (it creates it on an
  older catalog). A model it saved with its lambdas in `improv.meta`
  still loads, and its next save moves them into the table.
- **Redefine and drop measures from SQL.** `improv.define(model,
  definition, replace => true)` redefines a derived measure. Re-running
  the same definition changes nothing: no `model_version` bump, no
  result row written. A new formula recomputes the measure and its
  dependents in the caller's transaction, in every sync mode, and
  writes only the rows whose value changed. `improv.drop_measure(model,
  measure)` drops a measure: a derived measure's result table, or an
  input's binding and cells. A replacement that changes the value type
  a dependent reads, and a drop of a referenced measure, are errors
  that name the dependent.
- **Dimensionless results in pg_improv.** A derived measure with no
  categories, such as `MaxVol = MAX(Vol OVER Person)`, gets a one-row
  result table with just a `value` column. `recalc`, every sync mode,
  `what_if` (its `coord` is `{}`) and `status` handle it; `define` no
  longer refuses it.
- **Role-playing categories: `RELABEL(x, From, To)` and `SWAP(x, A,
  B)`.** `RELABEL(R[Dst, Iter], Dst, Src)` ranges over `Src × Iter` with
  the same values; `W > 0 AND SWAP(W, Src, Dst) > 0` is the reciprocal
  test (W read with its two roles exchanged), with no `@ITEM` or
  `XLOOKUP`. Items match by name; one with no namesake is dropped. See
  *The Formula Language → Roles*.
- **`COALESCE(a, …, default)` and `FILL(x, default)`: a value for a missing
  cell.** `COALESCE` has a cell wherever an argument over all the result's
  categories has one, and takes the first argument with a cell there;
  `FILL` has a cell at every item combination of x's categories. With
  `Authored` set for 2 of 4 people, `COALESCE(Authored, Vol * 0)` and
  `FILL(Authored, 0)` both give 4 cells, where `IFNA` and `IF(ISNUMBER(…))`
  give 2. Both are an outer union in the dataflow (the arguments' cells,
  tagged by position, reduced to the first per coordinate), so input edits
  stay incremental; `IF`'s laziness is unchanged. See *The Formula
  Language → Missing cells*.
- **`FIXPOINT(init, LAMBDA(r, body), [max_iter=100], [tolerance=1e-10])`.**
  A measure that is the fixed point of a step: r = init, then r = body(r),
  until Σ|Δ| ≤ tolerance or max_iter rounds pass. Past max_iter it is the
  last iterate, never a hang (max_iter ≤ 10,000), so the language stays
  total. The engine solves it round by round, warm-starting from the
  previous result after an edit. A round evaluates the step's plan in
  memory, with the cells of the measures it reads fixed for the solve
  (they still update incrementally on the dataflow); a step the host
  evaluator does not cover (`PREV`, recurrences) is a dataflow round. The
  two give the same cells bit for bit. The customer's PageRank (damping
  0.85, dangling mass spread uniformly) on 1,500 nodes and 100,000 edges
  matches a plain power iteration to 3e-15 in L1, in 14 rounds and 0.44 s
  (release), and to the same after one edge weight changes (0.07 s). On
  10,000 nodes and 1,000,000 edges it takes 6.9 s, 1.2 s after an edit.
  See *Fixed points* in the formula guide.
- **Measures reduced together may range over different categories.**
  They need to share only the `OVER` categories. The rest broadcast, and
  the result keeps them: `SUMPRODUCT(r, M OVER Src)` with `r` over `Src`
  and `M` over `Src × Dst` gives one value per `Dst`, and `XLOOKUP(k,
  Key OVER Dst, X)` takes an `X` with more categories than `Key`. These
  were "the measures reduced together must range over the same
  categories".
- **`RANK.DENSE(x OVER T, [order])` and `COUNTUNIQUE(x OVER T)`.**
  `RANK.DENSE` equals SQL's `dense_rank() OVER (ORDER BY x DESC)`, ties
  included (order 1 ranks ascending); `COUNTUNIQUE` (Google Sheets' name)
  equals `count(DISTINCT x)`. The goldens are checked against PostgreSQL's
  `dense_rank()` and `count(DISTINCT …)`; LibreOffice and Gnumeric have
  neither function.
- **pg_improv: aggregated bindings are incremental in logical mode.** A
  measure bound with `agg` (`sum`, `avg`, `min`, `max`, `count`,
  `count_distinct`) keeps per-coordinate fold state in the sync worker,
  so an INSERT, UPDATE (also one that moves a row to another coordinate)
  or DELETE updates its cell without a rebuild; deleting one of two rows
  that share a `count_distinct` key keeps the count. A `TRUNCATE` removes
  the relation's cells without a rebuild too. Relations an aggregated
  binding reads get `REPLICA IDENTITY FULL`. A text `min`/`max` binding
  still rebuilds on change.
- **pg_improv: new items without a rebuild in logical mode.** A row with
  a dimension value the model has no item for no longer rebuilds the
  model: the worker mints the item through `improv.mint_items` in its
  own transaction (same ids and order as a load) and feeds the row to the
  live engine. It still rebuilds when a formula reads that category's
  item list (`POSITION`, `PREV`/`NEXT`, windows, `INTO`, `FILL`, `RANK`,
  …; the README lists them). `improv_engine::session::Engine::serves`
  tells whether a grown model still compiles to the engine's graph.
- **pg_improv: `improv.status` counts the worker's applies and
  rebuilds.** Two new columns: `incremental_applies` (batches applied
  to the live engine) and `rebuilds` (full loads). The 0.9.0 → 0.10.0
  update script adds them to `improv.sync_state` and recreates
  `improv.status`.
- **pg_improv: trigger mode loads only the touched groups.** When the
  recompute is element-wise, each binding is read under a `WHERE` on the
  statement's touched dimension values, so an aggregated binding loads
  only those coordinates' `GROUP BY` groups, not the whole fact table.
  Commit mode still recomputes the written relations' dependents in full
  (the README says why).
- **pg_improv: distinct counting.** `improv.bind_measure(model, measure,
  rel, key_col, agg => 'count_distinct')` counts each coordinate's distinct
  `key_col` values, as `count(DISTINCT key_col)` does (the result is a
  number). The `improv.binding.agg` CHECK accepts it; the 0.9.0 → 0.10.0
  update script widens it. DuckDB's `input X = col count_distinct` too.
- **A DuckDB extension, `improv`.** `improv_calc(formula, inputs)`
  evaluates any Improv formula on named inputs from a JSON object
  (`improv_calc('ROUND(PMT(rate/12, n, -pv), 2)', json_object(...))`),
  NULL for an error value; `improv_calc_text` returns any type and renders
  errors (`#DIV/0!`). `improv_functions()` lists the 674 built-in
  functions with signatures (`query :=` searches them). `improv(source,
  model)` reads a table or query, builds a model from a short spec
  (`category Time = year`, `input Quantity = qty sum`, `Revenue = Price *
  Quantity`) and returns one row per computed cell. Errors name the spec
  line. It uses DuckDB's stable C API, so one binary loads into DuckDB
  v1.5.6 and v2.0. The DuckDB-free logic is a new crate,
  `improv_duckdb_model`. See *Improv in DuckDB*.
- **Formally verified engine kernels.** A new crate, `improv_verified`,
  holds integer kernels with [Verus](https://github.com/verus-lang/verus)
  specifications and machine-checked proofs, and the engine calls them:
  `GCD` / `LCM` (the result is the greatest common divisor, and `LCM`'s
  2⁵³ overflow check is exact), base conversion (`DEC2BIN`, `HEX2DEC`,
  …, `BASE`: decoding an encoding gives back the value, every digit is
  in range), the 48-bit `BIT*` operations, the derived-measure build
  order (each measure after its dependencies; an error exactly when
  there is a dependency cycle), `TAKE` / `DROP`'s index range, and the
  coordinate-key projection and union behind every dimensional join (a
  sorted merge, which makes a 1M-cell `Price × Qty` evaluate about 18%
  faster). `scripts/verify.sh` and a CI job check the proofs. See
  *Architecture & Design → Formal verification*.
- **GUI formula autocomplete.** In both formula editors a name being
  typed drops a list of matching functions (with their signatures and
  descriptions), measures and categories; Up/Down select, Tab or Enter
  accepts (a function as `NAME(`, caret after the `(`), Esc closes, and
  with the list closed Enter commits. The rest of the selected name, or
  inside a call the parameters still to give, trail the caret in gray,
  and a tooltip shows the signature with the current argument in bold.
- **GUI function help.** Help ▸ Functions… (or F1, also while editing a
  formula) opens a window searching the built-in functions by name,
  alias and description, the matches grouped by category with their
  signatures, and the selected one's category, aliases, description and
  argument types. Insert (or a double-click, or Enter) puts `NAME(` into
  the formula being edited, at the caret.
- **GUI located formula errors.** Both formula editors (the selected
  row and the `Name = formula` line, which before reported only to the
  status bar) underline where a formula fails and show, under it, the
  message and a hint: the nearest measure or category names for an
  unknown one, what is missing or extra in a call, the `(` left
  open, the `OVER` form an aggregation needs. A type or dimension error
  underlines the first function or measure its message names.
- **TUI function help and formula editing.** `?` (or F1, also while
  editing) opens a search over the built-in functions: the matches with
  their signatures, and the selected one's category, aliases and
  description. Enter inserts `NAME(` into the edit. `e`/Enter on a
  derived measure edits its formula (symbolic or controlled English),
  with a caret. Tab completes function, measure and category names
  (again to cycle the matches); inside a call the status line shows its
  signature with the current argument marked, and the parameters still
  to type trail the caret, dimmed. A parse error keeps the edit open with
  the bad token underlined, a `^~~~` marker under it, the message, and a
  hint: "did you mean …?" for a misspelled name, the signature for a
  wrong argument count, the `(` left open.
- **pg_improv `commit` sync mode** (pg_improv 0.10.0;
  `improv.set_sync_mode(model, 'commit')`). Results commit or roll back
  with the writer's transaction, as in `trigger` mode, but nothing is
  installed on your tables, and the model recomputes once per transaction,
  just before COMMIT (or PREPARE), not once per statement: 100 one-row
  updates in one transaction on a 10k-cell model commit in 82 ms against
  6.6 s in trigger mode. A read before COMMIT sees the old results
  (`improv.recalc(model)` in the transaction reads your writes), and a
  recompute that fails aborts the COMMIT with an error naming the model.
  Needs `pg_improv` in `shared_preload_libraries` (or
  `session_preload_libraries`); `set_sync_mode` refuses it otherwise. As
  with trigger mode, the role that enables it needs the TRIGGER privilege
  on the bound tables, and every writer must be able to write the result
  tables. `ALTER EXTENSION pg_improv UPDATE` from 0.9.0 adds it.

- **Distributions** (phase P7, 72): Gnumeric's `BERNOULLI`, `CAUCHY`,
  `EXPPOWDIST`, `GEOMDIST`, `LANDAU`, `LAPLACE`, `LOGISTIC`, `PARETO`,
  `RAYLEIGH`, `RAYLEIGHTAIL`, `SNORM.DIST.RANGE`, `OWENT`,
  `CUM_BIV_NORM_DIST`; and the R-style `R.D*`/`R.P*`/`R.Q*` for BETA,
  BINOM, CAUCHY, CHISQ, EXP, F, GAMMA, GEOM, GUMBEL, HYPER, LNORM, NBINOM,
  NORM, POIS, RAYLEIGH, SNORM (skew-normal), ST (skew-t), T and WEIBULL,
  plus `R.PTUKEY`/`R.QTUKEY`, with R's `lower_tail` and `log_p` flags. 456
  goldens (Gnumeric 1.12.57; mpmath where Gnumeric is wrong: its bivariate
  normal is ½ too high for some sign combinations, `R.DSNORM` is wrong off
  location 0, `R.PST` ignores `log_p`).

- **Analysis reductions** (phase P7, 30): matrices as a measure over two
  categories (`MDETERM(A OVER R, C)`, `LOGMDETERM`, `MINVERSE`,
  `MPSEUDOINVERSE`, `CHOLESKY`, `EIGEN`, `LEVERAGE`; results row by row,
  `INTO R2, C2` for a block); time series (`HPFILTER`, `INTERPOLATION`,
  `FOURIER`, `PERIODOGRAM`); `SSMEDIAN`, `CRONBACH`, `LOGREG`, `LOGFIT`;
  the normality tests `ADTEST`, `CVMTEST`, `LKSTEST`, `SFTEST` and their
  `.STAT` statistics; `FORECAST.ETS` (`.ADD`), `.MULT`, `.STAT`,
  `.STAT.MULT`, `.SEASONALITY`, a port of LibreOffice's Holt–Winters, and
  `.CONFINT`/`.PI.MULT` for seasonality 0. 289 goldens (Gnumeric 1.12,
  LibreOffice), most to 1e-12.
- **Operands that share a category join over it**: `A[R, K] * B[K, C]`
  spans R × K × C, so a matrix product is `AB = A * B` then `SUM(AB OVER
  K)` (in place of `MMULT`). Measures with no category in common are still
  refused.

- **Math extras** (phase P7, 46): `LAMBERTW`, `AGM`, `GD`, `ILOG`,
  `REDUCEPI`, `FIB`; number theory (`ISPRIME`, `ITHPRIME`, `PFACTOR`,
  `NT_D`, `NT_SIGMA`, `NT_PHI`, `NT_MU`, `NT_OMEGA`, `NT_PI`, `NT_RADICAL`,
  `PARTITIONS`); `FLT.MAX`, `FLT.MIN`, `FLT.RADIX`, `FLT.NEXTAFTER`; the
  movable feasts (`EASTERSUNDAY`, `ASCENSIONTHURSDAY`, `ASHWEDNESDAY`,
  `GOODFRIDAY`, `PENTECOSTSUNDAY`); `DATE2JULIAN`, `HDATE_JULIAN` and the
  Hebrew calendar (`HDATE`, `HDATE_HEB`, `HDATE_DAY`, `HDATE_MONTH`,
  `HDATE_YEAR`, `DATE2HDATE`, `DATE2HDATE_HEB`); Erlang-B (`PROBBLOCK`,
  `OFFTRAF`, `DIMCIRC`, `OFFCAP`); text (`ASC`, `JIS`/`DBCS`, `BAHTTEXT`,
  `ROT13`, `ENCODEURL`, `ROMAN`, `ARABIC`). Bounded so each call finishes
  in about 2 ms. 303 goldens.

- **Engineering functions** (phase P7, 72, a new *Engineering* category):
  base conversion (`BIN2DEC` … `OCT2HEX`, `BASE`/`NUMTOBASE`,
  `DECIMAL`/`BASETONUM`, `HEXREP`); 48-bit `BITAND`/`BITOR`/`BITXOR`/
  `BITLSHIFT`/`BITRSHIFT`, `DELTA`, `GESTEP`; 45 complex-number functions
  over `"a+bi"` text, with Gnumeric's inverse trigonometric and hyperbolic
  ones, `IMFACT`, `IMGAMMA`, `IMIGAMMA`; `BESSELI`/`J`/`K`/`Y`; `CONVERT`
  with Excel's unit table and SI/binary prefixes. 530 goldens (LibreOffice,
  Gnumeric, Excel's docs).

- **Option pricing** (phase P7, 32 functions): Gnumeric's `OPT_BS` and its
  Greeks (`_DELTA`, `_GAMMA`, `_RHO`, `_THETA`, `_VEGA`, `_CARRYCOST`),
  Garman–Kohlhagen, French, Merton jump diffusion, Miltersen–Schwartz,
  Barone-Adesi–Whaley, Bjerksund–Stensland, Roll–Geske–Whaley, a binomial
  tree, executive, forward-start, time-switch, simple and complex chooser,
  compound, writer-extendible, two-asset correlation, exchange (European
  and American), Kirk's spread, fixed- and floating-strike lookbacks; and
  LibreOffice's `OPT_BARRIER`, `OPT_TOUCH`, `OPT_PROB_HIT`,
  `OPT_PROB_INMONEY`. 200 goldens from Gnumeric 1.12.57 and LibreOffice;
  where Gnumeric's bivariate normal is wrong, mpmath.

- **More list and LAMBDA forms.** `INTO R, C` lays a list over several
  categories row by row (Excel's 2-D spill); `LINEST`/`LOGEST` take any
  number of x's (`LINEST(y, x1, x2 OVER T, TRUE, TRUE INTO Row, Col)`
  gives Excel's 5 × (k + 1) block, checked against LibreOffice);
  `SORTBY` takes several by/order pairs; `SELECTS(values, tests OVER T,
  condition)`; `SELECTLIST` (`SELECT` with a lookup over its own
  category); `MAKEARRAY(R, C, LAMBDA(r, c, body))`; `SEQUENCE(T, [start],
  [step])`; `BYROW`/`BYCOL(x OVER C, LAMBDA(row, SUM(row)))`. An
  expression that reads no measure (positions, literals) now broadcasts
  with anything, so `POSITION(R) * 10 + POSITION(C)` spans R × C.
- **Named LAMBDAs.** `improv define model.db 1 "Margin = LAMBDA(p, c, p -
  c)"`, then `Margin(Price, Cost)` in any formula. Calls are stored as
  calls and expanded when compiled, so redefining a LAMBDA changes every
  use; a body reads only its parameters and earlier LAMBDAs (never
  itself). Saved in the Mentat (`:meta/lambdas`, installed over older
  stores on open) and Postgres (`improv.meta`) stores; the GUI and CNL
  print calls by name.

- **`LET`, `LAMBDA`, `MAP`, `SCAN` and `REDUCE`.** LET names values for its
  body; a LAMBDA is called on the spot or passed to MAP (cell by cell),
  SCAN (a running fold along a category, `SCAN(0, x OVER Time,
  LAMBDA(acc, v, acc + v))`) or REDUCE (its last value). Folds compile to
  recurrences and update incrementally; a LAMBDA cannot recurse, so every
  formula still terminates.

- **List results (array functions)** land along a category named with
  `INTO`: `Top = SORT(Sales OVER Product, -1 INTO Rank)` puts the largest
  value at Rank's first item: `SORT`, `UNIQUE`, `FILTER`, `SORTBY`,
  `TAKE`, `DROP`, `MODE.MULT`, `LINEST` and `LOGEST` (one x; with stats,
  Excel's 5×2 block row by row), `TEXTSPLIT` (each cell its own list, no
  OVER needed) and `FREQUENCY` (bins as separate numbers,
  `FREQUENCY(x OVER T, 10, 20 INTO Bin)`). Excel's empty-array `#CALC!`
  is `#N/A`.
- **Lookups** (phase P6), reductions whose key is a parameter (a key over
  another category gives one lookup per key cell): `XLOOKUP`, `XMATCH`,
  `MATCH`, `LOOKUP`, `INDEX` (`VALUEAT`), Quantrix's `SELECT`,
  `SELECTBETWEEN`, `SELECTGREATERTHAN`, `SELECTLESSTHAN`; the database
  functions as aggregations with `WHERE` (`DSUM`, `DAVERAGE`, `DCOUNT`,
  `DCOUNTA`, `DMAX`, `DMIN`, `DPRODUCT`, `DSTDEV`, `DSTDEVP`, `DVAR`,
  `DVARP`, and `DGET`); `ARRAYTOTEXT`.
- **Lookups' shape:** an aggregation's parameter may range over categories
  the reduced measure lacks; the result gains them and each cell reads the
  whole table (`TEXTJOIN(Sep, TRUE, x OVER Product)` with `Sep` per Time).

- **72 statistical reductions** (phase P4), each `F(x OVER T, …)`:
  - descriptive: `COUNT`, `COUNTA`, `COUNTBLANK`, `SUMA`, `AVERAGEA`,
    `MAXA`, `MINA`, `AVEDEV`, `MEDIAN`, `MODE` (`MODE.SNGL`), `GEOMEAN`,
    `HARMEAN`, `TRIMMEAN`, `DEVSQ`, `STDEV`/`STDEVP`/`STDEVA`/`STDEVPA`,
    `VAR`/`VARP`/`VARA`/`VARPA` (and the `.S`/`.P` spellings), `KURT`,
    `KURTP`, `SKEW`, `SKEWP`, `LARGE`, `SMALL`, `PERCENTILE`(`.INC`/`.EXC`),
    `QUARTILE`(`.INC`/`.EXC`), `PROB`, `SUBTOTAL` and `AGGREGATE`;
  - conditional, with Excel's criteria (`">5"`, `"<>x"`, wildcards
    `*`/`?`/`~`): `COUNTIF`, `COUNTIFS`, `SUMIF`, `SUMIFS`, `AVERAGEIF`,
    `AVERAGEIFS`, `MAXIFS`, `MINIFS`;
  - sums of products: `SUMPRODUCT`, `SUMX2MY2`, `SUMX2PY2`, `SUMXMY2`,
    `SERIESSUM`, `POLYNOMIAL`, `PERCENTOF`;
  - per item (the result keeps the category): `RANK` (`RANK.EQ`),
    `RANK.AVG`, `PERCENTRANK` (`.INC`/`.EXC`), `TREND`, `GROWTH`;
  - regression and tests: `CORREL` (`PEARSON`), `RSQ`, `COVAR`
    (`COVARIANCE.P`), `COVARIANCE.S`, `SLOPE`, `INTERCEPT`, `STEYX`,
    `FORECAST` (`FORECAST.LINEAR`), Quantrix's `EXPA`, `EXPB` and
    `EXPFORECAST`, `CHITEST`, `FTEST`, `TTEST`, `ZTEST` (and their dotted
    spellings), and `AUTOCORREL` (GSL's lag-1 autocorrelation).
- **Positions, neighbours, running totals and recurrences** (the plan's
  phase P3). `POSITION(T)`, `@ITEM(T)`, `@ID(T)`, `@ITEMCOUNT(T)`;
  `PREV(x, T, [n], [default])` and `NEXT`; windows `SUM(x OVER
  T[FIRST..THIS])`, `AVERAGE(x OVER T[THIS-2..THIS])`; and recurrences, a
  measure that reads its own earlier values (`Balance = PREV(Balance, Time,
  1, Opening) + Deposits`), computed as an incremental scan in item order.
- **Aggregations grow up:** several `OVER` categories (`SUM(x OVER Time,
  Region)`), `OVER ALL EXCEPT Region`, `WHERE` filters, parameters (one
  value per group, literal or a measure), reductions of several measures at
  once, and rows in item order. New: `FIRST`, `LAST`, `S`, `TEXTJOIN`.
- **Date arithmetic** in days: a date plus a number is a date, the
  difference of two dates a number of days.
- New measures (`improv add-derived` / `define`, the GUI's formula list,
  pg_improv `define`) take their type and categories from the engine, so a
  text- or date-valued formula is a text or date measure, and an
  aggregation's result drops the categories it reduces.

- **118 built-in functions**, with Excel's names (the plan's phase P1):
  - the logical family `IF`, `IFS`, `SWITCH`, `CHOOSE`, `IFERROR`, `IFNA`,
    `CLEARERROR`, `CLEARZERO` and `BETWEEN`, all lazy: an error or a missing
    cell in a branch `IF` does not choose never shows;
  - the error functions `ISERROR`, `ISERR`, `ISNA`, `NA`, `ERROR` and
    `ERROR.TYPE`;
  - 60 math and trigonometry functions (`POWER`, `MOD`, `LN`, `LOG`,
    `SIN`…`ACOTH`, `FACT`, `COMBIN`, `GCD`, `HYPOT`, …);
  - 17 rounding functions (`ROUND(x, digits)`, `ROUNDUP`, `TRUNC`,
    `CEILING`, `FLOOR.MATH`, `MROUND`, `EVEN`, …), decimal-correct
    (`ROUND(2.675, 2)` is 2.68);
  - 26 text functions (`LEFT`, `MID`, `FIND`, `SEARCH` with wildcards,
    `SUBSTITUTE`, `TEXTBEFORE`, `CONCAT`, `PROPER`, `VALUE`, …), counting
    characters, not bytes.
- **The date family, 66 functions** (phase P2):
  - information: `ISBLANK`, `ISNUMBER`, `ISTEXT`, `ISNONTEXT`, `ISLOGICAL`,
    `ISDATE`, `ISNUMBERORDATE`, `ISEVEN`, `ISODD`, `N`, `T`, `TYPE`;
  - text formatting: `TEXT` with Excel format codes, `FIXED`, `DOLLAR`,
    `NUMBERVALUE`, `VALUETOTEXT`; regular expressions `REGEX`, `REGEXTEST`,
    `REGEXEXTRACT` (first match only) and `REGEXREPLACE`, in the Rust
    `regex` syntax;
  - date and time: `DATE`, `TIME`, `DATEVALUE`, `TIMEVALUE`, the date and
    time parts, `WEEKDAY`, `WEEKNUM`, `ISOWEEKNUM`, `DAYS360`, `DATEDIF`,
    `EDATE`, `EOMONTH`, `YEARFRAC`, `NETWORKDAYS`/`WORKDAY` and their
    `.INTL` forms (no holidays argument yet), `NOW`, `TODAY`, LibreOffice's
    `DAYSINMONTH`…`YEARS`, Gnumeric's `UNIX2DATE`/`DATE2UNIX`, and Numbers'
    `DUR2*` over durations as days.
- **Statistical functions** (the plan's phase P4, scalars): 10 special
  functions (`GAMMA`, `GAMMALN`, `BETA`, `BETALN`, `DIGAMMA`, `IGAMMA`,
  `POCHHAMMER`, `ERF`, `ERF.PRECISE`, `ERFC`) and 44 distributions under
  Excel's names, with legacy names as aliases where they mean the same
  thing (`NORMDIST` = `NORM.DIST`) and their own entries where they do not
  (`NORMSDIST`, `TDIST`, `BETADIST`, `HYPGEOMDIST`, …): the beta, binomial,
  chi-square, exponential, F, gamma, hypergeometric, log-normal, negative
  binomial, normal, Poisson, Student's t and Weibull distributions and
  quantiles, plus `GAUSS`, `PHI`, `FISHER`, `FISHERINV`, `CONFIDENCE.NORM`,
  `CONFIDENCE.T` and `STANDARDIZE`. 326 more golden values
  (`scripts/goldens/statistical.py`). Dotted names whose prefixes are not
  functions themselves (`NORM.S.DIST`, `T.DIST.2T`) parse.
- **More aggregations:** `PRODUCT`, `SUMSQ`, and over booleans `AND`, `OR`
  and `XOR`; `AVERAGE` (with `AVG` as an alias). `SUM`, `MIN`, `MAX` and the
  rest also take a list of arguments (`SUM(a, b, c)`).
- **Optional and repeating arguments** (`ROUND(x)` or `ROUND(x, 2)`), and a
  parse error that shows the signature.
- **One function registry** (`improv_core_model::functions`) drives the
  parser, the type checker, the engine, the GUI's formula text, the CNL and
  a generated **Function Reference** page in the guide.
- 634 golden values, checked through both the scalar evaluator and the
  dataflow engine: from LibreOffice 25.8 headless
  (`scripts/goldens/p1.py`), or from the Excel, Gnumeric, Numbers and
  Quantrix documentation where LibreOffice lacks a function or disagrees
  with Excel.
- **49 financial functions** (the plan's phase P5 scalars), with Excel's
  sign convention (cash paid out is negative):
  - time value of money: `FV`, `PV`, `PMT`, `IPMT`, `PPMT`, `NPER`, `RATE`
    (Newton's method, then bisection; #NUM! without a root), `CUMIPMT`,
    `CUMPRINC`, `ISPMT`, `EFFECT`, `NOMINAL`, `PDURATION`, `RRI`, `DOLLARDE`
    and `DOLLARFR`;
  - depreciation: `SLN`, `SYD`, `DB`, `DDB`, `VDB`, and the French
    `AMORDEGRC` and `AMORLINC`;
  - bonds and securities, on the five day-count bases: `ACCRINT`,
    `ACCRINTM`, the `COUP*` family (`COUPNCD`/`COUPPCD` return dates),
    `DISC`, `DURATION`, `MDURATION`, `INTRATE`, `ODDFPRICE`, `ODDFYIELD`,
    `ODDLPRICE`, `ODDLYIELD`, `PRICE`, `PRICEDISC`, `PRICEMAT`, `RECEIVED`,
    `TBILLEQ`, `TBILLPRICE`, `TBILLYIELD`, `YIELD`, `YIELDDISC` and
    `YIELDMAT`.
  Day counting follows LibreOffice; where LibreOffice departs from Excel's
  documented results (`DURATION` on actual/actual, `PRICE`/`YIELD` with one
  coupon left, `EFFECT(0, n)`, `DOLLARDE`/`DOLLARFR` below 1, `ACCRINT`'s
  calc_method), Improv follows Excel. 457 golden values from LibreOffice
  25.8 and Gnumeric 1.12 (`scripts/goldens/financial.py`; Gnumeric for
  `ODDFPRICE`/`ODDFYIELD`, which LibreOffice cannot compute).
- **Cash-flow reductions** over an ordered category, in item order:
  `NPV(rate, cf OVER Time)`, `XNPV(rate, cf, dates OVER Time)`,
  `IRR(cf OVER Time, [guess])`, `XIRR(cf, dates OVER Time, [guess])`
  (Newton's method, then bisection; #NUM! without a sign change or a root),
  `MIRR(cf OVER Time, finance_rate, reinvest_rate)`,
  `FVSCHEDULE(principal, rate OVER Time)`, and GNU Oleo's financial
  management rate of return `FMRR(cf OVER Time, safe_rate, reinvest_rate,
  reinvest_min)`. A period with no cell is skipped, not zero (Excel's rule
  for blanks in a range); an error flow is the result. 65 golden values
  from LibreOffice 25.8 over a column of flows, and from a transliteration
  of Oleo's `do_fmrr` (`scripts/goldens/financial_reduce.py`).
- `improv.raise_errors` (pg_improv): raise a `LANGUAGE improv` error value
  instead of returning NULL.

- **Operators `^`, `&` and `%`.** `^` is power with the mathematical
  convention: right-associative and tighter than unary minus (`2^3^2` is
  512, `-2^2` is −4; the spreadsheets give 64 and 4). `&` joins two values
  as text, below `+`/`-` and above the comparisons. `%` divides by 100.

- **Formulas in your language.** The GUI formula bar and `improv define` /
  `add-derived` read formulas in the formula locale (`IMPROV_LOCALE`, else
  the OS locale); in German: LibreOffice's German names, a decimal comma and
  `;` separators (`WENN(Price > 1,5; RUNDEN(Price; 2); 0)`). The GUI shows
  formulas the same way. Models store the English form.

### Changed

- **Every release publishes pg_improv to PGXN, or fails.** The PGXN step is
  its own workflow (`pgxn.yml`): called by each tagged release, or run by
  hand for a tag that missed PGXN. It checks the tag, Cargo and control
  versions agree, uploads `ci/pgxn-dist.sh`'s zip (a re-run of an uploaded
  version is a warning, not an error), and waits until api.pgxn.org lists
  the version. Missing PGXN secrets now fail the release instead of
  skipping it, which is how 0.8.0–0.9.0 never reached PGXN.

- **Every function names its parameters** in signature help and the
  Function Reference, instead of their types: Excel's argument names where
  Excel has the function, else LibreOffice's, Gnumeric's or R's
  (`ROUND(number, [num_digits=0])`, `SUMIF(range OVER T, criteria,
  [sum_range])`, `SORT(array OVER T, [sort_order=1] INTO K)`).

- **Dimension errors say what and why**, by name: `A ranges over [Month]
  and B over [Region]: they share no category, so no cell has both …
  Reduce one first, e.g. SUM(B OVER Region), or give them a category in
  common`, instead of `[CategoryId(1)] vs [CategoryId(2)]`. The same for
  function arguments, IF, `[…]` that leaves a category out, and measures
  reduced together.

- **Mentat 1.16.0, from crates.io.** The storage engine is now the
  published `mentatdb` crate (`mentat = { package = "mentatdb", version =
  "=1.16.0" }`), no longer a git dependency on Codeberg; cargo-deny drops
  its git source and the per-crate license clarifications. No code
  changes; storage speed is unchanged (A/B benchmark:
  `docs/reviews/2026-10-18-mentat-1.16-upgrade.md`).

- **Errors are typed values**, shown as the spreadsheets show them:
  `#DIV/0!`, `#NUM!`, `#VALUE!`, `#N/A` (plus `#NULL!`, `#NAME?`, `#REF!`
  from `ERROR`). Division by zero is `#DIV/0!` and a domain error or
  overflow `#NUM!`, where they used to be `NaN`; an error operand
  propagates. `LANGUAGE improv` returns NULL for an error value (it used to
  return `NaN`), or raises it under `improv.raise_errors`.
- `MIN2`/`MAX2` are now aliases of `MIN`/`MAX`, which take any number of
  arguments.
- Comparisons order text, dates and booleans, not only numbers.
- **`NOT` binds looser than a comparison**, as in SQL: `NOT Price > 15` is
  `NOT (Price > 15)`. It used to parse as `(NOT Price) > 15`, a type error.
  Only a formula comparing a `NOT` of a boolean measure with `<`, `<=`, `>`
  or `>=` changes meaning (`NOT a == b` and `NOT a <> b` give the same
  values either way); write `(NOT a) < b` to keep the old reading.

### Fixed

- **The GUI's Postgres store loads `bool` min/max bindings.** `storage_pg`
  built `max(b)` for a boolean column, which Postgres does not have; it
  now reads `bool_or`/`bool_and`, as pg_model's loader does.

- **pg_improv: `agg => 'min'` or `'max'` on a `bool` column.** The load
  read `max(value)`, which Postgres does not have for `bool`, so every
  load of such a binding (in each sync mode, and the logical worker's
  rebuild) failed. It reads `bool_and` (min) and `bool_or` (max).
- **pg_improv: a `define` racing a logical-mode batch.** The worker read
  `model_version` before taking the model's lock, so a `define` that
  committed while the worker waited could see its new results
  overwritten by the old formula's. The version is read again under the
  lock.
- **Calls that never returned now finish in milliseconds.** Property tests
  over every built-in function (hegel, each call under a time budget)
  found loops whose trip count came from an argument: `FACT`, `COMBIN`,
  `PERMUT`, `MULTINOMIAL` of counts near 1e15 (now `#NUM!` once they
  overflow); `VDB` past 1e5 periods, `CUMIPMT`/`CUMPRINC` past 1e7,
  `AMORDEGRC` once its write-down rounds to 0 (0) or after 1e6 periods
  (`#NUM!`); the Bessel functions past order 1e7 and `OPT_BINOMIAL` past
  1e4 steps (`#NUM!`; Gnumeric allows 1e5, which took 11 s);
  `BINOM.INV` and the `R.Q*` discrete quantiles past 2⁵³ trials; the
  quantile bisections (now 65 steps in the floats' order, where
  `BETA.INV` with huge shapes took 16 s); `R.QHYPER` of huge
  populations; `R.PTUKEY` with nmeans near f64::MAX; `FMRR` with a safe
  rate at or below −100% (`#NUM!`); and the skew-normal and skew-t far
  tails.
- **Precision.** `FLOOR`/`CEILING` and their variants snap the quotient to
  15 digits as LibreOffice does (`CEILING(1.17e-10, 117)` is 117, it was
  0); `PV`/`FV` at small rates; `R.PBETA`'s upper tail at a small x; the
  incomplete beta just below x = 1, with one shape below the other's ulp,
  or with shapes whose sum overflows; `R.PF`'s upper tail at a small x;
  beta quantiles under ε above the median (they were 0); the
  hypergeometric mass of populations past 1e6.
- **Panics.** `HDATE` past Gregorian year 29000, `IMIGAMMA` of a real
  shape past 1e12 (`#NUM!`) and `FORECAST.ETS` with a seasonality near
  1e19 (`#VALUE!`); `UNIQUE(…, TRUE)` of only repeated values is
  `#N/A`, not an empty list.
- **`IMIGAMMA` off the real axis.** The upper regularized value for large
  |z| was computed as 1 − P and cancelled: `IMIGAMMA("0.5","30+i",FALSE)`
  gave 1.2e-5+3.4e-5i (it is 5.0e-15−8.1e-15i), the same as Gnumeric 1.12.
  For Re z > 0 past |z| ≈ Re a + |Im a|/2 it now uses Legendre's continued
  fraction, so all four forms match mpmath to about 2e-13. The
  unregularized lower value after the asymptotic series was the regularized
  one (`IMIGAMMA("1+i","40",TRUE,FALSE)` gave 1, not 0.498−0.155i), and
  Γ(0, z) is now E₁(z) rather than `#NUM!`.
- **`IMIGAMMA` left of the imaginary axis.** For Re z ≤ 0 (where neither
  continued fraction applies) it gave `#NUM!`, as Gnumeric does. All four
  forms now follow mpmath's `gammainc` on the principal branch:
  `IMIGAMMA("0","-1",FALSE,FALSE)` is −1.895−πi (Γ(0, −1) = −Ei(1) − iπ),
  through the lower series (or Legendre's fraction where the series would
  cancel) and Γ(a, z) = Γ(a) − γ(a, z). At a = 0, −1, −2, … the upper value
  is E₁ and its recurrence, the lower one `#NUM!` (a pole).
- **TUI import-csv that breaks a formula says so.** Importing into a
  measure a formula uses (giving `Price` a new dimension, say) left every
  derived measure blank with only "imported N cell(s)" in the status. The
  status now adds "formulas not recomputed: …" with the engine's error.
- **Binomial, beta, F and t with very large parameters.** The regularized
  incomplete beta behind `BINOM.DIST`, `BETA.DIST`, `F.DIST`, `T.DIST`,
  `NEGBINOM.DIST` and the `R.*` kernels lost accuracy once both shapes
  passed about 1000, and was wrong from about 10⁸: `BINOM.DIST(4e7, 1e8,
  0.4, TRUE)` gave −0.42 (it is 0.500043), and `R.QBINOM(0.3, 1e16,
  0.4)` was 5.7 standard deviations low. For large shapes it now uses
  Loader's saddle-point prefactor and runs the continued fraction to
  convergence.
- **`LAMBERTW` near −1/e.** For x within about 700 doubles of −1/e it
  returned `#NUM!`: Halley's iteration bounced between two values
  without converging. It now uses the branch-point series there, which
  matches mpmath to 1e-14 on both branches.
- **`RANK`, `PERCENTRANK` and `TREND` over an item that is text.** That
  item is now `#VALUE!`, as in Excel, LibreOffice and Gnumeric, and the
  other items keep their results. `PERCENTRANK(x OVER T)` used to panic
  on such an item, and `RANK` gave it a rank.
- **Saving a partially loaded Mentat model no longer deletes data.** A
  model from `load_partial` saved through its handle used to retract every
  cell outside the loaded closure; the save now only retracts the closure's
  missing cells, as the Postgres store already did.
- **The TUI edits text, boolean and date cells incrementally**, as it does
  numbers (through `session::input_cell`, like the GUI); it used to rebuild
  the whole engine for every non-number edit.
- **`Measure[Cat]` outside an aggregation is refused** when the list leaves
  out one of the measure's categories. It used to change only the type the
  checker saw: `X = Quantity[Product]` still produced every Time×Product cell.
  Inside an aggregation (`SUM(Quantity[Product] OVER Time)`) it works as
  before.

### Security

- **duckdb 1.10506.1** (was 1.10505.0) moves its build-time `zip`
  dependency from 6.0.0 to 9.0.4, fixing RUSTSEC-2026-0367, -0368 and -0369
  (SUID bits, symlink targets and permissions applied during ZIP
  extraction). It only ever unpacked DuckDB's own archive at build time,
  but it no longer needs a waiver.

## [0.9.0] - 2026-10-16

pg_improv is ready for real databases: it builds and is tested on
Postgres 15, 16, 17 and 18; it upgrades in place with ALTER EXTENSION;
pg_dump keeps its models; it installs without the preload; and it is
published to PGXN, with binary packages per Postgres major. A worked
family-finance example shows a household's accounts, statement
reconciliation, budgets, net worth and savings goals in one model.

### Added

- **pg_improv on Postgres 15, 16, 17 and 18** (pgrx features `pg15`…`pg18`;
  17 stays the default). CI runs the whole suite on each.
- **Upgrades:** `sql/pg_improv--0.8.0--0.9.0.sql` and `--0.8.1--0.9.0.sql`,
  so `ALTER EXTENSION pg_improv UPDATE` moves a live database forward.
  `tests/upgrade.sh` builds each earlier release, puts a logical-mode model
  on it, upgrades, and checks results, the worker, `define` and `pg_dump`.
- **`tests/txn.sh`:** the transactional guarantees, end to end. In trigger
  mode a writer reads its own results, other sessions see them only after
  commit, and ROLLBACK, an error or a rolled-back savepoint undo them. In
  logical mode aborted work never reaches the results. Also checks a
  no-preload `CREATE EXTENSION`, that every object is in schema `improv`,
  and dump/restore.
- **PGXN:** `crates/pg_improv/META.json.in` and `ci/pgxn-dist.sh`, which
  builds a buildable source dist (the extension and the six crates it links)
  that CI builds on every push and the release uploads with `pgxn-release`.
- **Release packages:** `pg_improv-<ver>-pg<N>-x86_64-linux.tar.gz` for each
  supported major, from `cargo pgrx package` against that major's PGDG build.
- **Release announcements:** `ci/announce.sh` drafts and submits the
  postgresql.org news item (which feeds pgsql-announce) for feature and
  major releases. A patch release is skipped unless its CHANGELOG section
  has `### Security`.
- **CI:** `ci/pg_improv.sh <PG>`, one script for GitHub, Forgejo and a
  local run: fmt, clippy, `#[pg_test]`, pgspot, `txn.sh`, `logical.sh`,
  and on 17 also `upgrade.sh` and the PGXN dist build.
- **Family-finance example** (`crates/pg_improv/examples/family-finance`,
  guide chapter *Improv in Postgres: a family's finances*).

### Fixed

- **pg_improv: `CREATE EXTENSION` without `shared_preload_libraries` killed
  the session.** `_PG_init` defined the postmaster-level GUC
  `improv.database` on every load; Postgres refuses that after startup with
  a FATAL. It is now defined only when preloading.
- **pg_improv: `pg_dump` lost every model.** The `improv.*` catalog was not
  registered as extension configuration, so a dump held the result tables
  but restored the models empty. The catalog and its sequence are now
  dumped, and a restored database's worker creates a new slot and catches
  up instead of trusting the dumped slot position.
- **pg_improv: binding a view gave an obscure error and left the model half
  bound.** Logical and trigger sync need a table's row changes, so
  `bind_measure` and `set_sync_mode` now refuse a view (or materialized or
  foreign table) up front with a message saying to bind a table or use manual
  mode. Views still bind in manual mode.
- **pg_improv on PG 18:** `HeapTupleHeaderGetRawXmin` is ambiguous there
  (PG 18 exports a C function of that name), which broke the build.

### Security

- **pg_improv's install and update scripts pass pgspot.** `improv.mint_items`
  pins `search_path`, and the extension creates its objects with plain
  `CREATE` instead of `IF NOT EXISTS` / `OR REPLACE`, so it cannot adopt an
  object another role created first. CI runs pgspot on every change.

## [0.8.1] - 2026-10-15

### Fixed

- **pg_improv: a measure defined after the sync worker caught up is
  computed at once.** In logical mode the worker rebuilt only when a
  decoded transaction touched a bound row, and `improv.define()` changes
  the model, not the data, so the new result table stayed empty until the
  next write to the fact table, with no error in `improv.status`. The
  worker now checks `model_version` on every poll. `logical.sh` covers a
  `define` with no data change.

## [0.8.0] - 2026-10-15

Improv runs inside Postgres, and a formula can be a SQL function. The
`pg_improv` extension models your own tables and keeps results current
incrementally (at 100k cells, a one-row change is visible about 50 ms after
commit); `LANGUAGE improv` writes SQL functions in the formula language;
the desktop and terminal apps open a Postgres-hosted model by URL and edit
its rows. The GUI now follows NeXTSTEP Lotus Improv closely, scrolls wide
grids sideways and can revert after a save conflict. A security review's
findings are fixed, and every crate is held at 90% function and branch
coverage.

### Added

- **Documentation.** A *Ways to Use Improv* chapter (GUI, TUI, CLI,
  streaming, Postgres, `LANGUAGE improv`, server: what each is for and how
  to start), a refreshed introduction, getting-started and running pages,
  and man pages for `improv-tui`, `improv-gui` and `improv-server`
  (`improv(1)` gains `stream`, `save-view`, the CSV and refresh commands).
  The guide and API docs publish to Codeberg Pages and GitHub Pages.
- **Demo movies:** the README and guide show the GUI, the TUI and Improv in
  Postgres in motion, each recorded by a script under `docs/demo/`.
- **Release binaries** for Linux, macOS (arm64 and x86_64) and Windows: the
  CLI, TUI, GUI and server, with the man pages.
- **GUI: grids scroll sideways.** A worksheet wider than its window has a
  NeXT horizontal scroller in the bottom strip, right of the row tiles, with
  the arrows grouped at its left end (spec §4.4). Before, the far columns
  could not be reached.
- **Revert to Saved** after a save conflict: GUI *File ▸ Revert to Saved*
  and TUI `R` reload the model from the store (with a fresh save token),
  picking up the other writer's changes, so the conflicting edit can be
  redone. Undo history is dropped; a failed reload changes nothing.
- **`LANGUAGE improv`: SQL functions written in Improv's formula language**
  (`crates/pg_improv`). `CREATE FUNCTION margin(price float8, cost float8)
  RETURNS float8 LANGUAGE improv AS $$ price - cost $$`. A trusted language:
  arguments are named inputs, `Name = expr` lines define intermediates, the
  last line is the result, and the DSL and controlled English both work.
  Numbers, booleans, text and dates/timestamps; NULL in gives NULL out where
  the result depends on it; division by zero is `NaN`; aggregations are
  rejected. Validated at `CREATE FUNCTION`; compiled once per backend
  (0.14 µs per call over inline SQL). Evaluation is the new
  `improv_engine::scalar`, which shares the dataflow engine's per-cell
  operators.

- **pg_improv: Improv models over Postgres data** (`crates/pg_improv`,
  `crates/pg_model`, `crates/storage_pg`, `crates/store`). Bind fact-table
  columns to categories and measures, define formulas, read results from
  `improv_<model>.<measure>` tables. Three update paths: **logical decoding**
  (default; a background worker tails a slot and applies each batch with the
  slot advance in one transaction), **triggers** (in the writer's
  transaction), and **`improv.recalc()`** (explicit, in your transaction);
  plus `improv.what_if` and `improv.status`. The GUI, TUI, CLI and server
  open `postgres://…?model=<name>`. Measured on a c7i.4xlarge at 100k cells:
  logical keeps a writer's UPDATE at 8 ms (results ~50 ms later); a trigger
  makes them visible at commit for ~1.1 s per write. See
  `docs/src/postgres.md`.

- **pg_improv: aggregated bindings.** `improv.bind_measure(…, agg => 'sum')`
  (or `avg`, `min`, `max`, `count`) folds a fact table's rows per coordinate
  into one input cell, in `recalc`, trigger and logical mode and in the GUI's
  load; without `agg` duplicate rows remain an error. The GUI's store refuses
  to save an edit to an aggregated measure (`Integrity`).
- **pg_improv: boolean, text and date measures.** `bind_measure` takes the
  measure's type from its column (`bool`; `text`/`varchar`/`char`;
  `date`/`timestamp`/`timestamptz`; the number types as before) and refuses
  others; `define` accepts boolean, text and datetime results, and result
  tables get a matching `value` column (`boolean`, `text`, `timestamptz`).
  Logical mode applies their row changes cell by cell like numbers' (the
  worker reads the slot's text with `TimeZone = UTC`, `DateStyle = ISO`).

- **`pg_improv` Postgres extension, layer L0** (in progress). A pgrx 0.17
  extension (`crates/pg_improv`, pg17) with an `improv.*` catalog that is a
  superset of `improv_storage_pg`'s, plus `improv.create_model`,
  `bind_category`, `bind_measure`, `define`, `recalc` and `drop_model`.
  `recalc` recomputes every derived measure in the caller's transaction and
  writes only the changed rows to `improv_<model>.<measure>`. The new GUC
  `improv.max_cells` (default 5M) caps the input size. The Postgres-free
  logic is the new workspace crate `improv_pg_model`. Install and quick
  start: `crates/pg_improv/README.md`.
- **`pg_improv` layer L1: trigger-mode sync.**
  `improv.set_sync_mode(model, mode)` installs (for `trigger`) or removes
  statement-level `AFTER INSERT/UPDATE/DELETE/TRUNCATE` triggers with
  transition tables on every bound relation. `improv.on_change` recomputes,
  inside the writer's transaction, only the derived measures that depend on
  the changed inputs. It restricts the recompute to the touched coordinates
  when the chain is element-wise. Also new: `improv.recalc(model, measures
  text[])` recomputes a measure subset and its dependents, and
  `improv.what_if(model, edits jsonb)` returns the derived cells an in-memory
  edit would change, without writing anything. README has the
  trigger/logical/recalc trade-off table.

- **Postgres-hosted models** (pg_improv layer L3). The CLI, TUI, GUI and
  server open `postgres://…?model=<name>` as well as a Mentat file, through
  the new `improv_store::Store` seam. The new `improv_storage_pg::PgModelStore`
  keeps the model in the `improv.*` catalog: bound input measures read and
  write their fact table, unbound cells live in `improv.cell`, and
  `improv.model_version` drives the existing reload-and-retry conflict check.
  `scripts/gui-shot.sh` takes `GUI_SHOT_DB` to capture such a model.

- **Coverage gate.** `scripts/coverage.sh` (and a `coverage` CI job on
  GitHub and Forgejo) fails when any crate drops below 90% of functions or
  branches; the workspace stands at about 96% / 95%. New guide
  `docs/src/running.md`: build, run each front end, security defaults, tests,
  coverage.

- TUI: Shift+arrows select a range, drawn highlighted, and the status line
  shows its `Sum` (numeric cells only; `Sum —` when there are none), as the
  GUI does. A plain arrow, a click, or any re-layout collapses the range.
- **GUI screenshot regression in CI (review plan D5).** A `gui-shot` job
  (GitHub and Forgejo, `rust:1.97-trixie`) runs `scripts/gui-shot-check.sh`,
  which compares the headless 1400×900 capture against the golden
  `docs/reviews/golden/gui-1400x900.png` and fails above 200 differing pixels
  (`magick compare -metric AE -fuzz 2%`), uploading the diff. `--update`
  refreshes the golden (see CONTRIBUTING.md).
- **CLI `save-view`.** `improv save-view <db> <view-id> <name> <measure>
  [--rows Cat,Cat] [--cols Cat,...]` writes a named view the same shape the
  GUI saves (stacked rows/cols, remaining categories as pages pinned to their
  first item). `improv list` now prints a `views:` section.

- **GUI screenshot harness (`scripts/gui-shot.sh`).** Builds the binaries,
  loads a fixed Time×Product×Scenario demo model, runs `improv-gui` on a
  headless Xvfb at 1400×900 and writes `target/gui-shot/gui.png` plus
  `compare.png`, the capture beside the NeXT Improv reference. Output is
  pixel-identical run to run.
- **GUI range selection.** Shift+arrow (or Shift+hjkl), Shift+click and
  dragging across cells select a rectangle; a plain arrow or click collapses
  it. The status-bar **Sum** adds the range's numbers.
- **GUI window title.** The native title reads `Improv — <file>`, with a
  trailing `•` while edits are unsaved (an edited in-memory model, or a
  failed autosave).
- **GUI transient status.** Status-bar messages (save, recalc, undo/redo,
  added formula, errors) clear themselves after 5 seconds.

### Changed

- **`improv_engine::session::Edit::value` is a `CellValue`** (was `f64`), so
  the live engine takes boolean, text and date edits and seeds every typed
  input cell. `Engine::set` still takes an `f64`.
- **`improv.what_if` returns `jsonb` values** (was `float8`), so it reports
  boolean, text and date measures too (dates as RFC 3339 strings), and its
  edits may set inputs of those types.

- **Mentat 0.14 → 1.11.1** (pin `6fc2bc7f`, Mentat `master` at v1.11.1).
  No Improv API changes were needed. Measured on 100k/200k-cell models
  (`docs/reviews/2026-10-10-mentat-1.11-upgrade.md`): loads, partial loads,
  evaluation and edits 9–26% faster, re-import 13–15% faster, first import
  ~10% slower, store files ~29% larger (new history and value indexes).
  Reported RSS is higher because Mentat now memory-maps the store (1 GiB cap);
  set `MENTAT_MMAP_SIZE=0` to turn that off. The old pin `1af15e15` lived on
  an unpushed branch and was not fetchable from a clean clone; the new pin is
  on Mentat's pushed `master`.

- TUI: the status box grows to fit its content, so the edit/command prompt
  and messages stay visible when `pages:`/`filters:` lines are shown. The
  key help wraps to the terminal width, and the prompt sits right under the
  title so a short terminal clips the help first.
- TUI: a derived measure's formula shows on a status line in controlled
  English (`Revenue = Price times Quantity`).

- GUI: the model browser now leads with a NeXT-style white list of saved
  views (`Name - Worksheet` rows with a worksheet icon). A single click
  selects a view and shows its computed description (measure, categories,
  pages); a double-click opens it. Categories and Measures move below as
  collapsible sections.
- GUI: NeXT scrollers. The grid, model browser and formula list show an
  always-visible 19 px `#808080` trough with a square `#AAAAAA` knob,
  a 1 px bevel on the knob and NeXT's two arrow buttons grouped at the
  bottom of the vertical trough (one line per click).

- **GUI filtering moved to the tile menu.** The worksheet's **Filters**
  shelf is gone; right-click a category tile for a checkbox per item (uncheck
  to hide it from that worksheet) and **Show all**. A filtered tile reads
  `Name*`.
- **GUI grid field fills the table area.** The white field reaches the
  worksheet's edges instead of stopping at the last cell.
- **GUI model browser labels measures.** Each measure shows a small gray
  `input` or `formula` label instead of the `·` / `=` prefix.
- **GUI first worksheet window.** A fresh window opens clear of the
  application menu and is sized to its grid (360–900 × 300–700 px).

- **GUI grid follows NeXT Improv.** Cells are plain white with thin black
  rules (no stripes, no per-cell buttons); the selection and its row and
  column header items fill `#AAAAAA`. Input cells carry a faint inset
  underline; derived cells show `formula: …` on hover. **Double-click** (or
  Enter / F2) edits a cell; a single click only selects it.

- **GUI category tiles follow NeXT Improv.** Tiles are 17 px dark-gray chips
  with white names (no grip, no ⏷ button; right-click for
  **Move to Rows / Columns / Pages**). Page tiles sit top-left, each above a
  white item field that picks the page (replacing the `< item [i/n] >`
  stepper); column tiles sit top-right and row tiles bottom-left. Gutters size
  to their tiles, with no placeholder text, and highlight as drop targets
  only during a drag.
- **GUI worksheet windows open at 560×420** (was 480×320) so the grid and
  formula list fit.
- **GUI formulas are edited in place in the formula list.** The top formula
  bar is gone: the selected row is the editor (Enter commits, errors show
  under the row, Esc reverts), and typing `Name = formula` on the list's
  last line adds a derived measure.
- **GUI formula list lives in each worksheet window**, under the grid, with a
  `Calc` button. The operator palette and the "New derived measure" form are
  gone.
- **GUI model browser and Info panel are NeXT windows.** The docked
  explorer and inspector side panels are gone, so the dark workspace spans
  the full width above the bottom panels. The model
  browser (`<file> - Model`, bottom left; Categories, Measures, Views) has a
  close box and **View ▸ Model Browser** toggles it. The Info panel (top
  right, closed at start) opens from **Info ▸ Info Panel…** and closes from
  its close box. A fresh matrix starts right of the application menu.
- **GUI matrices are NeXT worksheet windows on a dark workspace.** The
  scrollable canvas is gone: the area between the panels is a `#555555`
  workspace, and each matrix floats on it as its own window with a black
  (key) or dark gray title bar reading `<matrix> - Worksheet - <file>`
  (`Untitled` when in memory), a close box while more than one matrix is
  open, and a bottom resize bar. Drag the title bar to move a window; clicking
  a window gives its matrix the keyboard. Window positions and sizes are saved
  in views as before, so existing views load unchanged.
- **GUI application menu replaces the tool palette and tab strip.** A
  floating NeXTSTEP vertical menu (Info, File, Edit, Format, Worksheet, View,
  Graph, Print…, Services, Hide, Quit) with cascading submenus now carries
  pivot, undo/redo, chart, CSV, save view, save model, add/remove matrix, and
  the Info panel (inspector) toggle. The View submenu lists the saved views
  that the top tab strip used to show. New key equivalents: Ctrl/Cmd+S saves
  the model, Ctrl/Cmd+H hides and Ctrl/Cmd+Q quits, next to the existing
  undo/redo chords. None of them fire while a text field has focus. A
  selected row in the explorer and formula lists now shows a white face, so
  selection no longer looks the same as hover.
- **GUI theme is NeXTSTEP grayscale.** The GUI uses NeXT's four grays
  (`#000000`, `#555555`, `#AAAAAA`, `#FFFFFF`, plus a `#808080` scroller
  trough) and nothing else: the selection is filled `#AAAAAA` instead of blue,
  corners are square, strokes are 1 px, the grid sits on white, and category
  tiles are dark gray with white text. Formula errors are marked by a 2 px
  underline rather than red, and charts use gray shades. Body text passes WCAG
  AA: black on `#AAAAAA` is 9.0:1, black on white 21:1, white on `#555555`
  7.5:1.
- **GUI text is Arimo 12.** The GUI bundles Arimo 1.33 Regular and Bold
  (OFL-1.1, `crates/gui/assets/fonts/`), metric-compatible with NeXTSTEP's
  Helvetica, as its primary proportional font; egui's fonts stay as glyph
  fallback. Body and button text are 12 pt, and headings are 12 pt bold.
- **GUI grid right-aligns numbers** so their digits line up, as Improv does;
  text, booleans and dates stay left-aligned. The cell editor for a numeric
  measure is right-aligned to match.
- **GUI item headers are plain text in a ruled band.** Row and column headers
  (`Q1`, `Widget`) were beveled button chips. They now draw as plain dark text
  with rule lines, as in Improv, so only the category tiles look draggable.

### Performance

- **pg_improv logical mode applies changes incrementally (G1).** The sync
  worker keeps each model loaded with a live engine, turns decoded row
  changes into input-cell edits, and writes only the result rows that
  changed (a one-row UPDATE on a 100k-cell model rewrites two result rows).
  It rebuilds on a structural change, TRUNCATE, a new item, or an error. It
  also logs a standby snapshot after each batch so polls decode only new
  WAL. Commit → result visible at 100k cells (p50): 1161 → 52 ms for one
  row, 1552 → 559 ms for a bulk UPDATE.
- **Store load is no longer one query per cell (P1).** `load_model` /
  `load_partial` fetch (measure, coord, value) in one query per value
  attribute (three in all) instead of a query per cell. On a 100k-cell
  model (release CLI, 100×1000 CSV) `improv eval` went from 279.9 s to
  0.58 s and `improv list` from 283.2 s to 0.67 s. Date cells now load back
  as dates instead of text.
- **Engine edits cost O(changed measures), not O(model)** (P3).
  `session::Engine` now returns a copy-on-write `session::Snapshot`
  (`Arc<HashMap<MeasureId, Arc<MeasureValues>>>`): an edit shares every
  unchanged measure with the previous snapshot instead of cloning all
  tracked cells. On the `incremental_many_edits` stress test (release,
  5,000 single-cell edits) the time per edit drops from 950 us to 62 us at
  10k cells (1,052 to 16,097 edits/s), and from 5,639 us to 71 us at 100k
  cells (177 to 14,039 edits/s). It is now almost flat in model size.
  `Engine::new`/`set`/`clear`/`apply` return `Snapshot`, and callers clone
  it cheaply.

### Fixed

- **Numbers display without binary noise.** Every front end showed a value
  at full `f64` precision, so `1173 * 0.05` read `58.650000000000006`. They
  now show 15 significant digits (`58.65`); stored values and exports keep
  every bit.
- **pg_improv: item ids are minted in one place.** `improv.mint_items`
  (created by both the extension and `improv_storage_pg::CATALOG_SQL`) mints
  ids for new dimension values, serialized per model, with a unique
  `(model_id, category_id, name)` index. `improv.recalc`, the trigger and
  worker paths and the GUI's store all call it, so concurrent loads agree on
  ids and nothing is minted twice. Minting no longer bumps `model_version`.

- **Postgres saves no longer clobber SQL edits to bound fact tables**
  (`storage_pg`, design §9.2 G2). `save_model` now writes only what changed
  since the handle loaded (or last saved). Each bound cell it changes or
  removes is guarded by its loaded value (`… WHERE value IS NOT DISTINCT FROM
  <loaded>`), so a cell SQL changed in the meantime fails the whole save
  with `Conflict` ("reload and retry"). A removed bound cell sets the value
  column to NULL and keeps the row. A save deletes only the catalog rows
  (categories, items, measures, views, `improv.cell` cells) it had loaded, so
  rows added by another client survive. A save with no changes writes no
  cells. `PgModelStore::snapshot` / `set_snapshot` carry the base across
  handles, like `loaded_tx`; without a snapshot a save writes everything
  unchecked, as before.
- `pg_improv`: `recalc`, `define` and `bind_*` no longer fail with "SELECT
  FOR UPDATE is not allowed in a non-volatile function" when they are the
  first statement of a transaction.
- **Broadcast binary ops with the larger operand on the left.** A formula
  such as `Net = Price[Time,Product] - Discount[Product]` (or `*`, `+`, `/`)
  evaluated to no cells. Only the mirrored `Discount - Price` worked. The
  dataflow `MapBinary` joined its operands on the full coordinate, so a row
  matched only when the right operand already spanned the result's
  dimensions. `Join`, `MapBinary` and two-argument scalar calls now share one
  broadcast-join helper that keys both sides on their shared categories.

- **Incremental recalculation no longer drops cells whose value went down.**
  The engine's update stream orders a changed cell's `+new` before `-old`
  when the new value sorts lower, and the session snapshot applied the
  retraction by deleting the key, which wiped the value just written. So
  `Engine::set` lost, for example, `Revenue` when a `Price` decreased. A
  retraction now removes a key only if it still holds the retracted value.

- **Sandboxed external functions on non-FHS hosts (NixOS).** The interpreter
  is now run by its canonical host path, and `/nix/store` is bound read-only
  when present. Before, every sandboxed call failed on NixOS with
  `execvp python3: No such file or directory`.

- **A save no longer clobbers another process's writes.** `save_model` retracts
  stored cells the model lacks, so when two processes shared a store (`improv
  set` beside a running GUI or server) the second saver deleted the first's
  new cells. A save now checks the store's transaction high-water against the
  one it loaded at and, if another writer committed since, fails with
  `StoreError::Conflict` and writes nothing. The GUI and TUI report "reload and
  retry"; the server answers `409 Conflict` and drops its cached model so a
  retry reloads. New `ModelStore::{tx_high_water, loaded_tx, set_loaded_tx,
  reload_model}`.
- Storage: a measure's category order survives save/load. `:measure/categories`
  is a set, so a reload returned the categories sorted by id, and anything
  mapped by position (SQL/CSV columns, coordinates) landed on swapped
  categories: `refresh-sql` on a 2-dimension measure wrote
  `{Year=A,Region=2025}`. The order is now stored in a new
  `:measure/category-order` attribute. Stores written before it load as
  before (id order) and gain it on their next save; no migration needed.
- TUI: the grid scrolls to keep the cursor visible on models larger than
  the terminal (previously the cursor could move off-screen).
- TUI: mouse clicks select the cell under the pointer (they were offset by
  the row-label column and selected the column to the right).
- TUI: text and boolean input cells can be edited (parsed per the measure's
  type, as `improv set` does); previously every edit had to be a number.
- TUI: editing is refused when an axis is empty or fully filtered. It used
  to store a cell with a missing dimension.
- TUI: `[` / `]` page correctly when an empty category precedes another
  page dimension.

- **CLI `--at` accepts every natural spelling of a coordinate.** `set` and
  `scenario` now take repeated flags (`--at Time=Q1 --at Product=Widget`) and
  space-separated pairs (`--at Time=Q1 Product=Widget`) as well as the
  comma-joined form, merging them. Naming a category twice is a clear error,
  and stray non-pair arguments are still rejected.
- **GUI tool-palette icons no longer render as tofu boxes.** Undo, redo,
  import/export and save-view used glyphs (`↶ ↷ ⇄ ▤`) missing from egui's
  bundled fonts; they now use glyphs those fonts contain, and a unit test
  checks every palette glyph against the loaded fonts.
- **The matrix no longer draws over the Inspector.** Gutter tiles and the page
  well escaped the canvas clip (egui's nested panels reset the clip rect) and
  painted on top of the side panels in small windows. They are now clipped to
  the canvas. The window also opens at 1280×800 (was eframe's 800×600) with a
  960×600 minimum.
- **The GUI no longer loses in-memory work silently.** File ▸ Save (Ctrl+S)
  is disabled for an in-memory model instead of reporting "saved model", and
  quitting an edited in-memory model warns first; a second Quit discards it.
- **GUI menus stay on screen.** A submenu that would run off the right edge
  cascades to the menu's left instead and is lifted to keep its bottom on
  screen, and the menu now opens on the workspace rather than over the formula
  bar's label.
- **Re-saving a model no longer piles up cell datoms (P2).** `save_model`
  diffs cells against the store: an unchanged cell is not re-asserted, a
  value left under another type's attribute is retracted, and a cell removed
  from the model (cleared in the GUI, deleted through the server) is
  retracted instead of lingering on disk and coming back on the next load.
  An unchanged re-save of a 100k-cell model now adds no datoms (it added 200
  and grew the file ~30 KB) and takes 1.3 s instead of 321 s.
- **`improv init` no longer wipes an existing store.** It installs the
  schema only; it used to save an empty model, which under the cell diff
  above would have retracted every stored cell.

### Security

- **External functions: the host picks the sandbox.** Every body runs
  `Restricted` unless the operator sets `IMPROV_EXTFN_TRUSTED=1`; a model's
  `pure: false` no longer turns the sandbox off (S2).
- **External functions fail closed.** Without `bwrap` (bubblewrap) a
  `Restricted` body is refused with "bwrap not found; install bubblewrap or
  set IMPROV_EXTFN_ALLOW_UNSANDBOXED=1"; that variable falls back to rlimits
  only. A failed `setrlimit` aborts the spawn (S4, S18).
- **External functions: tighter bwrap.** Only `/usr`, `/bin`, `/lib`,
  `/lib64` and `/etc` are bound read-only; `/tmp`, `/home` and `/root` are
  empty tmpfs; all namespaces are unshared (no network). The child
  environment is cleared to `PATH=/usr/bin:/bin`, `HOME=/tmp` and `LANG`, so
  API tokens and cloud credentials no longer leak (S5, S6).
- **External functions: bounded output.** stdout and stderr are drained
  concurrently and capped at 1 MiB each; output over 64 KiB no longer
  deadlocks into a timeout (S7).
- **External functions: the timeout kills the process group**, so forked
  grandchildren die with the body (S8).
- **Wasm functions:** a fuel budget stops runaway loops (the worker thread
  ends), linear memory is capped at 64 MiB, and bodies must start with
  `wat:` or `base64:` (a bare path is no longer read from disk) (S9).
- **Python functions:** the body is passed verbatim as JSON data instead of
  inside an escaped raw string, so backslashes keep their meaning (S20).
- **Server: the refresh scheduler is off by default** (`IMPROV_SCHEDULER=1`
  enables it) and runs only external functions listed by digest in the
  `IMPROV_EXTFN_ALLOW` file, always in the `Restricted` sandbox. Serving a
  shared model no longer runs its code (S1).
- **Server: request limits.** 10 s header-read timeout (slow-loris), 30 s
  request timeout, 64 requests in flight, 1 MiB bodies, 10,000 edits per
  `/eval` (S10, S13).
- **Server: write validation.** Writes need an existing input measure, a
  coordinate covering exactly its categories, and finite values. Writes are
  serialized, so concurrent ones no longer lose updates. New
  `IMPROV_API_TOKENS_RO` read-only tokens (S12).
- **Server: internal errors** return `{"error":"internal error","request_id":N}`
  and log the detail, instead of echoing store paths (S14).
- **Server: auth hardening.** Constant-time token comparison; open mode on a
  non-loopback address needs `IMPROV_ALLOW_OPEN=1` (S15).
- **Server: model cache.** Requests share one cached model, reloaded only
  after a write, instead of loading the store up to three times per request
  (P4).
- **SQL refresh is read-only.** A stored `SqlSource.query` must be a single
  `SELECT`/`WITH` statement (`check_read_only_sql`; stacked statements are
  refused), and every backend executes it read-only: Postgres in a
  `READ ONLY` transaction, DuckDB in a `READ ONLY` transaction with
  `enable_external_access = false` (no `read_csv('/etc/passwd')`, URLs or
  `ATTACH`), SQLite only if `sqlite3_stmt_readonly`. A data-modifying CTE
  (`WITH x AS (DELETE ...) SELECT ...`) is refused by the server.
- **Postgres fails closed on cleartext:** this build has no TLS, so
  `connect_postgres` refuses a non-loopback host unless the connection
  string says `sslmode=disable` explicitly, and refuses `sslmode=require`
  (it cannot be honoured). Use an SSH tunnel to a loopback port.
- Postgres `NUMERIC` columns now import as numbers (they failed to decode).
- **CSV export neutralizes formula injection.** Text cells, item names and
  headers starting with `=`, `+`, `-`, `@`, tab or CR are written with a
  leading `'`, so Excel/LibreOffice show them as text instead of running
  them (S16). Numbers are untouched. `ExportSpec { neutralize_formulas:
  false, .. }` with `export_measure_csv_with` turns it off for an exact
  round trip.
- **CSV import is size-capped.** A field over 1 MiB, a record over 64 MiB
  (checked while streaming, so an unterminated quote can't buffer the
  file) or more than `ImportSpec::max_records` records (default
  10,000,000) is an error instead of an out-of-memory (S17).
- **CNL parser depth bound (S3).** The `nl_formula` recursive-descent parser
  had no nesting limit: one ~200 KB `POST /nl/parse` of nested parens
  overflowed the stack and aborted `improv-server`. Paren nesting plus
  operator count is now capped at 200 (as in the formula parser), returning
  the new `NlError::TooDeep`; tested on a 2 MiB stack with 100k parens.

## [0.7.0] - 2026-09-24

The GUI is rebuilt against Lotus Improv / Quantrix reference material, and
Improv becomes buildable by anyone who clones it.

### Added

- **Margin gutters with edge-docked category tiles.** Tiles now sit in gutters
  that *frame* the grid — column tiles along its top edge, row tiles down its
  left, page/unplaced categories in a corner well — and pivoting is dragging a
  tile from one gutter to another. The previous horizontal shelf above the table
  was structurally wrong: the references show the axes anchored to the edges they
  control. Adjacency is *constructed* from egui's panel contract rather than
  approximated, and is asserted by this codebase's first headless egui frame
  test, proven non-vacuous by feeding the old shelf's geometry in and requiring
  rejection.
- **A canvas of matrices.** A view holds several independently pivoted matrices,
  each with its own axes, filters, cursor and gutters, placed and resized on a
  scrollable canvas. This also delivers multi-measure display, previously open.
  Matrices are child `Ui`s, not `egui::Window`s, because a window is a floating
  layer that cannot scroll inside a parent scroll area.
- **Numbered formula list.** Every derived measure's formula is visible at once,
  numbered, with an enable checkbox per formula, inline error state, and
  click-to-select. Disabling is a real model operation that survives save and
  reload, not a GUI-only flag, and dependents recompute without the disabled
  formula.
- **Quoted and qualified names in formulas.** `'Unit Price'` — exactly what a
  CSV header produces — now has a spelling, with `''` for an embedded quote.
  Eight of nine previously unspellable names round-trip; only the empty name
  remains unspellable. Dotted names (`Matrix.Measure`) parse and fail with a
  clear error rather than inventing a namespace that does not exist yet.
- **Multi-matrix view schema**: `CanvasRect` and `MatrixPlacement`, with
  `View::from_matrices`/`primary`/`matrices`.
- **Per-matrix title bars, document tabs for saved views, and a selection
  aggregate readout.**
- **Undo/redo** over bounded model snapshots, and focus-aware keyboard shortcuts
  so grid keys only fire when the grid owns focus.

### Fixed

- **Strings containing newlines or tabs were silently corrupted on save.**
  `"Line\nBreak"` reloaded as `"LinenBreak"`. The escape was emitted but the EDN
  reader dropped the backslash, so any description, name, or Text cell carrying a
  newline or tab lost data with no error. Fixed on both sides: raw emission here,
  and the reader/printer fixed upstream in Mentat.
- **Models larger than ~5461 cells could not be saved** — `save_model` panicked
  inside Mentat's transactor. Saves are chunked, and the ceiling is per attribute
  queue rather than per transact.
- **Typed cell display and editing** key on the measure's declared type, never
  the text's shape, so `42` typed into a Text measure stays text.
- **Derived measures exported their empty input storage** instead of computed
  values; CSV export now evaluates through the engine.
- **`improv set` silently wrote a dimensionally invalid cell** when `--at` was
  forgotten: `improv set db 100 10 Product=A` reported success and stored a cell
  at the empty coordinate, which then evaluated to nothing. Stray arguments are
  rejected with a message naming the flag you meant, and the coordinate is
  checked against the measure's declared dimensions.
- A Unicode crash in the formula highlighter, an empty-axis divide-by-zero,
  CSV item-ID aliasing across imports, non-atomic CSV import and cell edits, a
  formula bar that offered text no parser would accept, and stale
  non-dimension categories blanking the grid.
- `rustls` 0.23.43 → 0.23.45 (RUSTSEC-2026-0285, build dependency only).

### Changed

- **Mentat is a pinned git dependency, not a sibling path dependency.** A fresh
  clone previously could not even *parse* its manifest (`failed to read
  ../mentat/Cargo.toml`), so nobody without a sibling checkout could build
  Improv; CI masked this by cloning Mentat beside the checkout in every job.
  Verified by building a bare clone with no sibling present.
- The demo scripts build the CLI once instead of invoking `cargo run` per
  command: `sample-model.sh` went from 12m31s to about 3s.
- Scale claims are stated end-to-end (build + save + reload + evaluate) rather
  than from `evaluate()` alone.

## [0.6.0] - 2026-09-07

### Added

- **`ModelStore::load_partial`**: loads only a measure set's dependency
  closure (its formula chain / external-call args), not every cell of every
  measure in the store — the out-of-core design doc's recommended first step,
  built. `engine::dataflow`/`engine::session` needed zero changes. CLI
  `eval`/`show` now use it.
- **`improv stream`**: a stdin→stdout streaming compute pipeline. Reads
  `<measure> <value> [Cat=Item,...]` edit lines from stdin, applies each
  incrementally to a live engine, and prints only the changed cells of one or
  more target measures to stdout as they land —
  `producer | improv stream model.db Revenue | consumer`.
- **CSV/TSV import/export** (`improv_storage_csv`): the baseline data on-ramp
  named in IMPROV.txt, previously missing. CLI `import-csv`/`export-csv`
  mirror `import-sql`/`export-sql`'s column-to-dimension mapping syntax; a GUI
  Import/Export wizard and a TUI `I`/`E` command prompt wire it into all three
  interfaces.
- **Hosted refresh scheduler** in `improv-server`: the same due-measure/
  refresh loop as the CLI's `serve-refresh` daemon now runs as a background
  task (`IMPROV_SCHEDULER`/`IMPROV_SCHEDULER_TICK_SECS`), with
  `GET /scheduler/status` to observe it.
- **`improv_data_source`**: shared import logic (category/measure setup,
  name→id item interning) extracted out of `storage_sql`/`storage_csv`'s
  independent duplication; every public function signature unchanged.
- **GUI formula syntax highlighting + inline error display**: the formula bar
  highlights identifiers/functions/numbers/strings/date-literals/operators and
  shows a failed parse's error position inline, via a pure
  `formula_highlight::scan`/`highlight_formula`.
- **Formula-parser fuzz target** (`fuzz/fuzz_targets/fuzz_formula_parser.rs`).
- **extfn OS-level sandbox**: subprocess runtimes (Python/R/Julia/Pure) now run
  under `bwrap` (namespace isolation) when available plus OS resource limits
  (CPU/memory/FDs/procs) always, fail-open by design; WASM was already
  sandboxed by construction (`wasmi`, no host imports).

### Fixed

- **Non-atomic model saves** (crash-safety): `save_model` transacted the
  model in up to 6 separate SQLite transactions; a crash between them left a
  partial save. Now one `InProgress`, one commit — all-or-nothing.
- **Parser panic on multi-byte UTF-8** (found by the new fuzz target /
  adversarial-input test): the tokenizer cast a raw byte to `char` and could
  walk off a UTF-8 character boundary. Now decodes real characters.
- **Parser stack overflow on deeply-nested parentheses** (a real DoS on
  attacker-controlled formula text): recursive descent now bounds nesting
  depth (`MAX_PARSE_DEPTH`) and errors cleanly instead of overflowing.
- **CI/local gate scoping**: `cargo fmt`/`cargo clippy` now target our 11
  crates explicitly; `--all`/`--workspace` could reach the vendored Mentat
  path dependency and, transitively, whatever it depends on.

## [0.5.0] - 2026-08-28

### Added

- **DuckDB** as a first-class SQL backend (bundled build; `Backend::Duckdb`,
  `ConnKind::Duckdb`).
- **Date values** in the engine's DD value lane (`CellValue::Date`), and
  **standalone/broadcast literal measures** (a bare `X = 5` scalar that
  broadcasts into other formulas).
- **What-if scenarios** as first-class model data: `Scenario` = a named overlay
  of input-cell overrides (`Model.scenarios`, `with_scenario`), deterministic;
  CLI `scenario` + `eval --scenario`.
- **External-function runtimes** R, Julia, WASM (in-process `wasmi`), and
  **Pure-lang**, alongside Python.
- **Server bearer-token authentication** (`IMPROV_API_TOKEN` /
  `IMPROV_API_TOKENS`; `/health` public; open mode when unset).
- **Virtualized large-grid rendering** in the GUI (mixed-radix on-demand row
  tuples via `body.rows` — millions of row lines never materialized), and
  **charting the full Cartesian product** of stacked axes.
- **Large-model stress tests** (`crates/engine/tests/stress.rs`): scale-eval up
  to 1M cells and an incremental-edit throughput test (`--ignored`).
- **NeXTSTEP look-and-feel for the desktop GUI**, matching the original Lotus
  Improv: a NeXTSTEP theme (gray desktop, chiseled/beveled controls, squared
  corners, paper-white grid), on-grid **category tiles at the grid margins** as
  the pivot gesture (drag a tile between Rows/Columns/Pages margins), a top
  **formula bar** (`<Measure> = <expr>`), chiseled grid headers with a
  `Rows \ Columns` corner stub, a NeXT-style **tool palette**, and
  **multi-category-per-axis stacking** (stack >1 category on an axis; the grid
  renders the Cartesian product with nested headers and group-outlined rows).
- **Refresh scheduler daemon** (`serve-refresh`): honors each measure's
  `RefreshPolicy` automatically — on every tick it refreshes the due measures
  (on-load once, interval every N seconds). The scheduling decision is a pure,
  unit-tested `core_model::schedule`; external-call measures also carry a
  policy (`define ... --refresh`).
- **SQL refresh policy + `refresh-all`**: `SqlSource` records a `RefreshPolicy`
  (manual / on-load / interval); CLI `import-sql --refresh ...` sets it and
  `refresh-all <db> [source.sqlite]` refreshes every external-sourced measure
  (CALL + SQL) at once. Policy is advisory metadata (a scheduler that honors
  timing is future work); the engine core is untouched.
- **`CALL(...)` / `SQL(...)` definition grammar**: `core_model::parser::
  parse_definition` parses a measure definition as an ordinary formula or a
  whole-RHS source form (`Target = CALL(func, args...)` /
  `Target = SQL("query")`), keeping source forms off the engine's expression
  grammar. CLI `define` / `register-ext` / `refresh-ext` make external-call
  measures usable end to end.
- **Chart view** (`improv-gui`): a Chart toggle plots the selected measure as
  grouped bars (optional line overlay), drawn with `egui::Painter` (no new
  dependency), honoring filters and page pinning.
- **External-function measures wired into the engine** (Phase 6): a measure can
  be defined as `func(arg_measures...)` (`Model.external_calls`);
  `engine::external::refresh_external_measure` evaluates the registered
  `ExternalFn` per coordinate via `improv_extfn` and writes input cells —
  host-side, so the dataflow core stays pure. `ExternalFn`/`Language` moved to
  `core_model`; defs + calls persist through Mentat.
- **Saved views + filters in the UI** (`improv-gui`, `improv-tui`): save the
  current layout as a named view, load it to reproduce measure + axis placement
  + pins + filters, and filter a category to a subset of items. GUI: Views
  panel + Filters checkboxes. TUI: `S` save, `v` cycle, `f`/`F` filter.
- **PostgreSQL backend + connection management** (Phase 7): SQL import/export/
  refresh now work over a backend abstraction (SQLite + Postgres via
  `postgres`); serde `Connection` descriptors keep credentials out of band
  (password-less DSN + `password_env`, resolved at connect time, redacted logs).
- **External-function runtime** (`improv_extfn`, Phase 6): a registry of typed,
  purity-asserted external functions evaluated in an isolated Python subprocess
  (timeout + JSON marshalling), speaking `core_model::Value` — the runtime the
  engine's `Expr::Call` will dispatch to (wiring pending). Isolated-mode +
  timeout, not yet an OS sandbox.
- **GUI keyboard grid navigation** (`improv-gui`): arrow/hjkl move a highlighted
  cell cursor; Enter/F2 edit, `[`/`]` page, `n`/`N` cycle measures; click also
  moves the cursor.
- **Saved views + filters** (`core_model::View`/`Filter`, Quantrix/Improv
  parity): a `View` captures a measure, an axis-order permutation
  (rows/columns/pages), pinned page items, and per-category filters (restrict a
  dimension to a subset). Persisted through Mentat (`:view/*` datoms), survives
  save/load. The data model both interfaces can drive; UI wiring follows.
- **GUI drag-and-drop pivoting** (`improv-gui`): an axis shelf (Rows / Columns /
  Pages) lets you drag category chips between axes (egui drag-and-drop) or use
  per-chip `→` / a Pivot button, with per-page-dimension `< >` selectors — the
  Improv/Quantrix re-pivot, no formula edits. Grid re-pivots live.
- **SQL live-query measures** (Phase 7): an imported SQL measure now records a
  refreshable `SqlSource` on the model (`improv_storage_sql::add_sql_measure` /
  `refresh_sql_measure`); CLI `refresh-sql` re-runs the stored query and
  replaces the measure's cells (persisted via a `:measure/sql-source` datom).
  SQL data re-enters as ordinary input cells, so the engine recomputes
  dependents with no SQL path of its own; these measures are marked
  nondeterministic (refresh-gated).
- **TUI pivoting + mouse** (`improv-tui`): `p` rotates categories across
  rows/columns/pages (Improv/Quantrix-style re-pivot, no formula changes), and
  left-click selects a cell (mouse capture enabled). Complements the existing
  arrow navigation, `[`/`]` paging, `e`/Enter editing, and measure cycling.
- **Nix flake**: `nix develop` dev shell with the Rust toolchain, GUI runtime
  libraries on `LD_LIBRARY_PATH` (so `improv-gui` runs), and the tooling.
- **TUI paging** (`improv-tui`): `[` / `]` cycle the pinned item of a measure's
  extra (3rd+) dimension, so multi-dimensional measures are fully viewable
  slice-by-slice; a `page i/n` indicator and a key-hint footer were added.
- **SQL connectivity** (`improv_storage_sql`, Phase 7, SQLite): import a
  `SELECT` into a new input measure (columns → categories/items/cells) and
  export a measure's cells to a SQL table. CLI `import-sql` / `export-sql`.
  SQL data enters as ordinary input cells, so the deterministic engine core is
  untouched; identifiers are validated and values bound (injection-safe).
- **Named scalar functions in formulas**: `ABS`, `ROUND`, `FLOOR`, `CEIL`,
  `SQRT`, `NEG`, `MIN2`, `MAX2` are now callable as `NAME(args...)` in formula
  text (parser registry `core_model::parser::scalar_func`, arity-checked),
  evaluated deterministically by the engine — the in-process foundation for
  Phase 6's external-language `CALL(...)` runtime.
- **Desktop GUI** (`improv_gui`, egui/eframe): `improv-gui <db>` — a model
  explorer, an editable pivot grid (input cells edit through the live engine
  with autosave; derived cells read-only), a formula editor (edit/add derived
  measures from formula text), and an inspector (metadata, dimensions,
  dependencies, formula-in-English, error-cell count). Phase 5 toolkit
  decision: egui/eframe.
- **Non-numeric value lane**: the engine dataflow now carries a tagged
  `CellValue` (`Num`/`Bool`/`Text`/`Err`), so boolean and text derived measures
  evaluate end-to-end (e.g. `Hot = Price > 15` yields a boolean). Comparisons
  and `NOT`/`AND`/`OR` produce `Bool`. CLI/TUI/server render via `CellValue`.
- **Live incremental edit API** (`improv_engine::session::Engine`): builds the
  differential-dataflow graph once and applies input-cell edits as deltas
  (`set`/`clear`/`apply`), recomputing only affected coordinates — no rebuild.
- **TUI live editing**: edit input cells in the pivot grid (`e`/Enter),
  derived measures recompute live via the session engine; autosave on quit.
- **Server** `POST /measures/:id/eval`: apply edits through the live engine and
  return the recomputed snapshot (what-if by default; `"persist": true` writes
  through).
- **Textual formula parser** (`improv_core_model::parser`): `parse_formula` /
  `parse_expr` accept Improv formula text (`Revenue = Price * Quantity`,
  precedence, comparisons, `AND`/`OR`/`NOT`, `SUM|AVG|MIN|MAX(x OVER Cat)`),
  resolving names against the model.
- **Scalar built-in functions** in the engine: `ABS`, `ROUND`, `FLOOR`, `CEIL`,
  `SQRT`, `NEG`, `MIN2`, `MAX2` (numeric); comparison/logical operators
  evaluate in the numeric lane (1.0/0.0).
- **CLI**: `add-derived <db> <id> <name> <formula>` (define a formula measure)
  and `eval <db> <measure-id>` (compute a derived measure via the engine);
  `add-measure` now takes trailing category names to declare a measure's
  dimensions. The full v1 flow — model, formula, incremental recalculation —
  now works end-to-end from the CLI.
- **TUI** (`improv_tui`): a VisiCalc-style terminal pivot viewer
  (`improv-tui <db>`) — renders a measure as a 2-D grid (categories on
  rows/columns, extra dims as pages), keyboard navigation, measure cycling,
  panic-safe terminal teardown.
- **Server** (`improv_server`): a JSON HTTP API (`improv-server <db> [addr]`)
  — `/health`, `/model`, `/measures`, `/measures/:id/values`, `/nl/parse`,
  `/nl/describe`, `/measures/:id/cells`.
- **Multi-layer derived measures**: `engine::evaluate` builds derived measures
  in topological order (cycles rejected), so a derived measure may reference
  another derived measure.
- **Tests**: property tests (proptest) for model/codec/CNL round-trips; fuzz
  targets (cargo-fuzz) for the CNL parser, model JSON, and coordinate codec;
  engine determinism suite (bit-for-bit reproducibility, insertion-order
  independence) and `#[ignore]` stress tests (100k-cell recalculation).
- **CI/CD**: GitHub + Codeberg workflows for the full quality gate,
  cross-platform build/test, release qualification, and docs publishing.
- **Core model** (`improv_core_model`): categories, items, measures,
  coordinates, dimension-aware formula AST, value/error types. JSON round-trip.
- **Storage** (`improv_storage_mentat`): persist a model as datoms on the
  embedded (SQLite) Mentat store and reconstruct it by query. Save↔load round
  trip.
- **Engine** (`improv_engine`): formula compiler (type + dimension inference,
  lowering to a Join/Aggregate/Map plan) and differential-dataflow evaluation.
  Verified against the canonical Time×Product revenue oracle.
- **CLI** (`improv_cli`): `init`, `add-category`, `add-item`, `add-measure`,
  `set`, `list`, `show`, `export` over a Mentat-backed store.
- **Natural language** (`improv_nl_formula`): controlled-English ⇄ formula
  parse/describe with a stable round trip.
- Project infrastructure: workspace, `rustfmt.toml`, `clippy.toml`, `deny.toml`,
  `.typos.toml`, CI, dual license (Apache-2.0 OR MIT), contributor guide.

[Unreleased]: https://codeberg.org/gregburd/improv/compare/v0.15.2...main
[0.15.2]: https://codeberg.org/gregburd/improv/compare/v0.15.1...v0.15.2
[0.15.1]: https://codeberg.org/gregburd/improv/compare/v0.15.0...v0.15.1
[0.15.0]: https://codeberg.org/gregburd/improv/compare/v0.14.0...v0.15.0
[0.14.0]: https://codeberg.org/gregburd/improv/compare/v0.13.0...v0.14.0
[0.13.0]: https://codeberg.org/gregburd/improv/compare/v0.12.2...v0.13.0
[0.12.2]: https://codeberg.org/gregburd/improv/compare/v0.12.1...v0.12.2
[0.12.1]: https://codeberg.org/gregburd/improv/compare/v0.12.0...v0.12.1
[0.12.0]: https://codeberg.org/gregburd/improv/compare/v0.11.0...v0.12.0
[0.11.0]: https://codeberg.org/gregburd/improv/compare/v0.10.0...v0.11.0
[0.10.0]: https://codeberg.org/gregburd/improv/compare/v0.9.0...v0.10.0
[0.9.0]: https://codeberg.org/gregburd/improv/compare/v0.8.1...v0.9.0
[0.8.1]: https://codeberg.org/gregburd/improv/compare/v0.8.0...v0.8.1
[0.8.0]: https://codeberg.org/gregburd/improv/compare/v0.7.0...v0.8.0
