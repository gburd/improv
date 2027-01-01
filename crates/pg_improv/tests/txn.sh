#!/usr/bin/env bash
# pg_improv transactional semantics and packaging checks, end to end:
#   1. CREATE EXTENSION works WITHOUT shared_preload_libraries (trigger and
#      manual modes, recalc), and every object it creates lives in `improv`
#   2. trigger mode: results are in the writer's transaction (read your own
#      writes), invisible to other sessions until commit, gone on ROLLBACK,
#      and undone with a rolled-back savepoint
#   3. logical mode (preloaded): an aborted transaction and a rolled-back
#      savepoint never reach the results; the committed part does
#   3b. commit mode (preloaded; refused without): results move at COMMIT, in
#      the writer's transaction; a read before COMMIT sees the old ones
#      (improv.recalc gives read-your-writes); ROLLBACK, an error and a
#      rolled-back savepoint leave no results; a failing pre-commit
#      recompute aborts the COMMIT with a clear message; with
#      improv.commit_capture = 'rows' the same holds (the capture triggers
#      see only what commits) and the trigger-mode triggers are not used
#   4. pg_dump / pg_restore of a database with a model: results and the
#      model survive, and recalc / the sync worker carry on
#   4b. a model in each sync mode, over tables that load after the catalog
#      (schema public), restored by a plain pg_restore (no
#      --single-transaction) and by psql -f of a plain dump: both succeed
#      (a commit-mode recompute is skipped while its result tables have no
#      primary key yet) and every model follows writes afterwards
#   4c. the same dump restored table by table in the orders that did harm (a
#      bound table must keep its rows in every mode, and two of them may
#      commit side by side), then by a plain pg_restore -j 2, 4 and 8, with and
#      without --exit-on-error, also into the database the worker serves:
#      no error, every catalog row is there once, and every model follows
#      writes; the catalog's foreign keys hold for everyone else; and the
#      runbook's repair of a database that 0.15.1 restored that way
#   5. changing a model in use, beside its writers, in trigger, commit and
#      logical mode: no statement of any session fails (no deadlock)
# Usage: tests/txn.sh   (needs pg_improv installed into $PG_BIN's install)
set -euo pipefail
PG_BIN=${PG_BIN:-/usr/lib/postgresql/17/bin}
D=$(mktemp -d /var/tmp/pgi-txn.XXXX)
P=${PGPORT_TXN:-55470}
stop() {
	"$PG_BIN/pg_ctl" -D "$D/data" stop -m fast >/dev/null 2>&1 || true
	find "$D" -delete 2>/dev/null || true
}
trap stop EXIT
start() { # extra postgresql.conf lines
	"$PG_BIN/pg_ctl" -D "$D/data" stop -m fast >/dev/null 2>&1 || true
	cat >"$D/data/postgresql.auto.conf" <<-EOF
		port = $P
		listen_addresses = ''
		unix_socket_directories = '$D'
		$1
	EOF
	"$PG_BIN/pg_ctl" -D "$D/data" -l "$D/log" -w start >/dev/null 3>&-
}
"$PG_BIN/initdb" -D "$D/data" -A trust -U improv >/dev/null
q() { "$PG_BIN/psql" -h "$D" -p "$P" -U improv -d "${DB:-t}" -qAtX -v ON_ERROR_STOP=1 -c "$1"; }
fail() { echo "FAIL: $*"; tail -20 "$D/log"; exit 1; }
eq() { [ "$1" = "$2" ] || fail "$3: got '$1', want '$2'"; }

# ---- 1. no preload ----------------------------------------------------------
start ""
"$PG_BIN/createdb" -h "$D" -p "$P" -U improv t
q "CREATE EXTENSION pg_improv"
outside=$(q "SELECT count(*) FROM pg_depend d JOIN pg_extension e ON e.oid = d.refobjid
             AND e.extname = 'pg_improv' AND d.deptype = 'e'
             WHERE (d.classid = 'pg_proc'::regclass AND (SELECT pronamespace FROM pg_proc WHERE oid = d.objid) <> 'improv'::regnamespace)
                OR (d.classid = 'pg_class'::regclass AND (SELECT relnamespace FROM pg_class WHERE oid = d.objid) <> 'improv'::regnamespace)
                OR (d.classid = 'pg_type'::regclass AND (SELECT typnamespace FROM pg_type WHERE oid = d.objid) <> 'improv'::regnamespace)")
eq "$outside" 0 "extension objects outside schema improv"
eq "$(q "SELECT count(*) FROM pg_proc WHERE pronamespace = 'improv'::regnamespace")" 39 "functions in improv"
q "CREATE TABLE sales (quarter text, product text, price float8, qty float8, PRIMARY KEY (quarter, product))"
q "INSERT INTO sales VALUES ('Q1','Widget',10,100), ('Q1','Gadget',20,30)"
for s in "create_model('plan')" "bind_category('plan','Time','sales','quarter')" \
	"bind_category('plan','Product','sales','product')" "bind_measure('plan','Price','sales','price')" \
	"bind_measure('plan','Quantity','sales','qty')" "define('plan','Revenue = Price * Quantity')" \
	"set_sync_mode('plan','trigger')"; do
	q "SELECT improv.$s" >/dev/null
done
REV="SELECT value FROM improv_plan.revenue WHERE time='Q1' AND product='Widget'"
eq "$(q "$REV")" 1000 "no-preload trigger mode, initial"
err=$(q "SELECT improv.set_sync_mode('plan','commit')" 2>&1) && fail "commit mode accepted without the preload"
case $err in *shared_preload_libraries*) ;; *) fail "commit mode without the preload: $err" ;; esac
echo "ok: CREATE EXTENSION without the preload; all objects in schema improv; trigger mode computes; commit mode refused"

# ---- 2. trigger mode is transactional ---------------------------------------
own=$(q "BEGIN; UPDATE sales SET price = 11 WHERE quarter='Q1' AND product='Widget'; $REV; ROLLBACK;")
eq "$own" 1100 "trigger mode: the writer reads its own results"
eq "$(q "$REV")" 1000 "trigger mode: ROLLBACK undoes the results"
# Another session must not see the uncommitted results.
"$PG_BIN/psql" -h "$D" -p "$P" -U improv -d t -qAtX -v ON_ERROR_STOP=1 \
	-c "BEGIN; UPDATE sales SET price = 12 WHERE quarter='Q1' AND product='Widget'; SELECT pg_sleep(2); COMMIT;" >/dev/null &
sleep 1
eq "$(q "$REV")" 1000 "trigger mode: other sessions see the old results before commit"
wait
eq "$(q "$REV")" 1200 "trigger mode: results visible after commit"
sp=$(q "BEGIN; UPDATE sales SET qty = 1 WHERE quarter='Q1' AND product='Gadget';
        SAVEPOINT s; UPDATE sales SET price = 99 WHERE quarter='Q1' AND product='Widget'; ROLLBACK TO s;
        COMMIT; $REV; SELECT value FROM improv_plan.revenue WHERE time='Q1' AND product='Gadget';" | tr '\n' ' ')
eq "$sp" "1200 20 " "trigger mode: a rolled-back savepoint's results are undone, the rest commits"
q "BEGIN; UPDATE sales SET price = 0 WHERE quarter='Q1' AND product='Widget'; SELECT 1/0;" 2>/dev/null && fail "1/0 succeeded"
eq "$(q "$REV")" 1200 "trigger mode: an aborted (errored) transaction leaves no results"
echo "ok: trigger mode: read-your-writes, isolation until commit, ROLLBACK/savepoint/error undo the results"

# ---- 3. logical mode: aborts never propagate --------------------------------
start "shared_preload_libraries = 'pg_improv'
wal_level = logical
improv.database = 't'
improv.poll_ms = 50"
q "SELECT improv.set_sync_mode('plan','logical')"
wait_rev() { # want label
	local v=""
	for _ in $(seq 200); do
		v=$(q "$REV")
		[ "$v" = "$1" ] && return 0
		sleep 0.05
	done
	fail "$2: got '$v', want '$1'"
}
q "UPDATE sales SET price = 13 WHERE quarter='Q1' AND product='Widget'"
wait_rev 1300 "logical: committed update"
q "BEGIN; UPDATE sales SET price = 77 WHERE quarter='Q1' AND product='Widget'; ROLLBACK;"
q "BEGIN; UPDATE sales SET price = 88 WHERE quarter='Q1' AND product='Widget'; SELECT 1/0;" 2>/dev/null || true
q "BEGIN; SAVEPOINT s; UPDATE sales SET price = 66 WHERE quarter='Q1' AND product='Widget'; ROLLBACK TO s;
   UPDATE sales SET qty = 200 WHERE quarter='Q1' AND product='Widget'; COMMIT;"
wait_rev 2600 "logical: the committed part of a transaction with a rolled-back savepoint"
sleep 0.5
eq "$(q "$REV")" 2600 "logical: aborted transactions never applied"
echo "ok: logical mode: ROLLBACK, errors and rolled-back savepoints never reach the results"

# ---- 3b. commit mode: one recompute at COMMIT -------------------------------
q "SELECT improv.set_sync_mode('plan','commit')"
eq "$(q "SELECT sync_mode FROM improv.status('plan')")" commit "commit mode: status"
eq "$(q "SELECT count(*) FROM pg_trigger WHERE tgname LIKE 'improv_plan_sync_%'")" 0 "commit mode: no triggers"
eq "$(q "$REV")" 2600 "commit mode: entering it leaves the results consistent"
q "UPDATE sales SET price = 15 WHERE quarter='Q1' AND product='Widget'"
eq "$(q "$REV")" 3000 "commit mode: committed update"
rb=$(q "BEGIN; UPDATE sales SET price = 16 WHERE quarter='Q1' AND product='Widget'; $REV;
        SELECT improv.recalc('plan') > 0; $REV; ROLLBACK;" | tr '\n' ' ')
eq "$rb" "3000 t 3200 " "commit mode: a read before COMMIT sees the old results; recalc() reads your writes"
eq "$(q "$REV")" 3000 "commit mode: ROLLBACK leaves the results"
q "BEGIN; UPDATE sales SET price = 0 WHERE quarter='Q1' AND product='Widget'; SELECT 1/0;" 2>/dev/null && fail "1/0 succeeded"
eq "$(q "$REV")" 3000 "commit mode: an errored transaction leaves the results"
sp=$(q "BEGIN; UPDATE sales SET qty = 2 WHERE quarter='Q1' AND product='Gadget';
        SAVEPOINT s; UPDATE sales SET price = 99 WHERE quarter='Q1' AND product='Widget'; ROLLBACK TO s;
        COMMIT; $REV; SELECT value FROM improv_plan.revenue WHERE time='Q1' AND product='Gadget';" | tr '\n' ' ')
eq "$sp" "3000 40 " "commit mode: a rolled-back savepoint is undone, the rest recomputes at COMMIT"
# A recompute that fails at COMMIT rolls the transaction back, saying why.
err=$(q "BEGIN; SET LOCAL improv.max_cells = 1; UPDATE sales SET price = 17 WHERE quarter='Q1' AND product='Widget'; COMMIT;" 2>&1) \
	&& fail "commit mode: an over-budget COMMIT succeeded"
case $err in *"could not recompute before COMMIT"*"rolled back"*) ;; *) fail "commit mode: pre-commit error: $err" ;; esac
eq "$(q "SELECT price FROM sales WHERE quarter='Q1' AND product='Widget'")" 15 "commit mode: the failed COMMIT rolled the write back"
# Two-phase commit recomputes at PREPARE.
start "shared_preload_libraries = 'pg_improv'
wal_level = logical
improv.database = 't'
improv.poll_ms = 50
max_prepared_transactions = 2"
# (The pre-commit recompute queues a NOTIFY; Postgres refuses to PREPARE
# a transaction that has notified, so a prepared one must send none.)
q "BEGIN; UPDATE sales SET price = 18 WHERE quarter='Q1' AND product='Widget'; PREPARE TRANSACTION 'p1';"
eq "$(q "$REV")" 3000 "commit mode: prepared, not yet committed"
q "COMMIT PREPARED 'p1'"
eq "$(q "$REV")" 3600 "commit mode: COMMIT PREPARED"
# Another session's mode switch reaches a live session's cache of the
# commit-bound relations (each -c is its own transaction, one session).
W1="UPDATE sales SET price = %s WHERE quarter='Q1' AND product='Widget'"
live() { "$PG_BIN/psql" -h "$D" -p "$P" -U improv -d t -qAtX -v ON_ERROR_STOP=1 \
	-c "$(printf "$W1" "$1")" -c "SELECT pg_sleep(2)" -c "$(printf "$W1" "$2")" >/dev/null; }
live 19 21 &
sleep 1
eq "$(q "$REV")" 3800 "commit mode: a live session's commit"
q "SELECT improv.set_sync_mode('plan','manual')"
wait
eq "$(q "$REV")" 3800 "a live session sees the switch to manual"
live 22 23 &
sleep 1
eq "$(q "$REV")" 3800 "manual: no sync"
q "SELECT improv.set_sync_mode('plan','commit')"
eq "$(q "$REV")" 4400 "re-entering commit mode recomputes"
wait
eq "$(q "$REV")" 4600 "a live session sees the switch to commit"
# The row capture: same semantics, a scoped recompute at COMMIT.
q "SET improv.commit_capture = 'rows'; SELECT improv.set_sync_mode('plan','commit')" >/dev/null
eq "$(q "SELECT count(*) FROM pg_trigger WHERE tgname LIKE 'improv_plan_cap_%'")" 4 "capture: four triggers"
eq "$(q "SELECT count(*) FROM pg_trigger WHERE tgname LIKE 'improv_plan_sync_%'")" 0 "capture: no sync triggers"
cp=$(q "BEGIN; UPDATE sales SET price = 24 WHERE quarter='Q1' AND product='Widget'; $REV; COMMIT; $REV" | tr '\n' ' ')
eq "$cp" "4600 4800 " "capture: old results before COMMIT, new after"
q "BEGIN; UPDATE sales SET price = 25 WHERE quarter='Q1' AND product='Widget'; ROLLBACK;"
q "BEGIN; SAVEPOINT s; UPDATE sales SET price = 26 WHERE quarter='Q1' AND product='Widget'; ROLLBACK TO s;
   UPDATE sales SET qty = 300 WHERE quarter='Q1' AND product='Gadget'; COMMIT;"
eq "$(q "$REV")" 4800 "capture: ROLLBACK and a rolled-back savepoint leave the results"
eq "$(q "SELECT value FROM improv_plan.revenue WHERE time='Q1' AND product='Gadget'")" 6000 "capture: the committed part"
q "BEGIN; UPDATE sales SET price = 27 WHERE quarter='Q1' AND product='Widget'; PREPARE TRANSACTION 'p2';"
q "COMMIT PREPARED 'p2'"
eq "$(q "$REV")" 5400 "capture: COMMIT PREPARED"
q "SELECT improv.set_sync_mode('plan','logical')"
eq "$(q "SELECT count(*) FROM pg_trigger WHERE tgname LIKE 'improv_plan_cap_%'")" 0 "capture: triggers gone"
wait_rev 5400 "back to logical"
echo "ok: commit mode: results at COMMIT/PREPARE; old results before it; ROLLBACK/error/savepoint undo; a failed recompute aborts the COMMIT; the same with commit_capture = rows"

# ---- 4. dump / restore -------------------------------------------------------
# Dump the logical-mode database and restore it into a fresh cluster whose
# worker serves it: the model, its sync mode and its results come back, and
# the restored worker creates its own slot and follows new writes.
q "SELECT improv.define('plan','Twice = LAMBDA(x, x * 2)')" >/dev/null
"$PG_BIN/pg_dump" -h "$D" -p "$P" -U improv -Fc t >"$D/t.dump"
# The dump is taken; this cluster is discarded, so stop it immediately: a
# fast shutdown on a loaded CI runner once outlasted pg_ctl's 60 s wait.
"$PG_BIN/pg_ctl" -D "$D/data" stop -m immediate >/dev/null
find "$D/data" -delete
"$PG_BIN/initdb" -D "$D/data" -A trust -U improv >/dev/null
start "shared_preload_libraries = 'pg_improv'
wal_level = logical
improv.database = 't'
improv.poll_ms = 50"
"$PG_BIN/createdb" -h "$D" -p "$P" -U improv t
"$PG_BIN/pg_restore" -h "$D" -p "$P" -U improv -d t --exit-on-error "$D/t.dump"
eq "$(q "$REV")" 5400 "restored results"
eq "$(q "SELECT count(*) FROM improv.measure m JOIN improv.model o ON o.id = m.model_id WHERE o.name = 'plan'")" 3 "restored model measures"
eq "$(q "SELECT count(*) FROM improv.lambda")" 1 "restored lambdas"
eq "$(q "SELECT sync_mode FROM improv.model WHERE name = 'plan'")" logical "restored sync mode"
q "UPDATE sales SET price = 31 WHERE quarter='Q1' AND product='Widget'"
wait_rev 6200 "the restored model follows new writes (new slot)"
eq "$(q "SELECT slot IS NOT NULL AND last_error IS NULL FROM improv.status('plan')")" t "restored status"
q "SELECT improv.define('plan','Double = Twice(Revenue)')" >/dev/null
q "SELECT improv.create_model('fresh')" >/dev/null
eq "$(q "SELECT count(*) FROM improv.model")" 2 "ids keep minting after restore"
echo "ok: pg_dump / pg_restore keeps models, sync mode and results; the restored worker resumes"

# ---- 4b. every sync mode through a plain restore ----------------------------
# pg_dump orders table data by schema, then name, and adds primary keys after
# all of it: public.* rows load after improv.* and improv_*, each COPY in its
# own transaction, while the result tables have no key yet. W reads f_* and
# g_*: when f_*'s COPY commits g_* is still empty, so a recompute would move
# W and upsert into a result table with no key to upsert on.
DB=s q "SELECT 1" >/dev/null 2>&1 || "$PG_BIN/createdb" -h "$D" -p "$P" -U improv s
DB=s q "CREATE EXTENSION IF NOT EXISTS pg_improv"
for m in lg tg cm mn; do
	DB=s q "CREATE TABLE public.f_$m (k text PRIMARY KEY, v float8)"
	DB=s q "CREATE TABLE public.g_$m (k text PRIMARY KEY, u float8)"
	DB=s q "INSERT INTO public.f_$m VALUES ('a', 1), ('b', 2); INSERT INTO public.g_$m VALUES ('a', 5), ('b', 5)"
	for s in "create_model('$m')" "set_sync_mode('$m','manual')" "bind_category('$m','K','public.f_$m','k')" \
		"bind_measure('$m','V','public.f_$m','v')" "bind_category('$m','K','public.g_$m','k')" \
		"bind_measure('$m','U','public.g_$m','u')" "define('$m','W = V - U')"; do
		DB=s q "SELECT improv.$s" >/dev/null
	done
done
for x in "tg trigger" "cm commit"; do DB=s q "SELECT improv.set_sync_mode('${x% *}','${x#* }')"; done
# No worker serves s, where logical mode is refused: lg is made logical as a
# dump restored here would leave it.
DB=s q "UPDATE improv.model SET sync_mode = 'logical' WHERE name = 'lg'"
# (Its position is one of another server, whose WAL is far ahead.)
DB=s q "INSERT INTO improv.sync_state (model_id, slot, publication, confirmed_lsn, last_applied_at)
  SELECT id, 'improv_db', 'improv_db', 'FF/0', now() FROM improv.model WHERE name = 'lg'"
DB=s q "SELECT improv.sync_publication()" >/dev/null
# (The worker serves database t, not s: recalc the logical model too.)
for m in mn lg; do DB=s q "SELECT improv.recalc('$m')" >/dev/null; done
W="SELECT string_agg(k || '=' || value, ',' ORDER BY k) FROM"
for m in lg tg cm mn; do
	for _ in $(seq 200); do [ "$(DB=s q "$W improv_$m.w")" = "a=-4,b=-3" ] && break; sleep 0.05; done
	eq "$(DB=s q "$W improv_$m.w")" "a=-4,b=-3" "$m before the dump"
done
DB=s q "SELECT improv.set_policies('mn', 'permit (principal, action, resource);')" >/dev/null # an audit row
"$PG_BIN/pg_dump" -h "$D" -p "$P" -U improv -Fc s >"$D/s.dump"
"$PG_BIN/pg_dump" -h "$D" -p "$P" -U improv -Fp s >"$D/s.sql"
"$PG_BIN/createdb" -h "$D" -p "$P" -U improv r1
"$PG_BIN/createdb" -h "$D" -p "$P" -U improv r2
"$PG_BIN/pg_restore" -h "$D" -p "$P" -U improv -d r1 --exit-on-error "$D/s.dump" 2>"$D/r1.err" ||
	fail "plain pg_restore of every sync mode: $(cat "$D/r1.err")"
"$PG_BIN/psql" -h "$D" -p "$P" -U improv -d r2 -qX -v ON_ERROR_STOP=1 -f "$D/s.sql" >/dev/null 2>"$D/r2.err" ||
	fail "psql -f of a plain dump of every sync mode: $(cat "$D/r2.err")"

for db in r1 r2; do
	for m in lg tg cm mn; do
		eq "$(DB=$db q "$W improv_$m.w")" "a=-4,b=-3" "$db: $m's restored results"
		eq "$(DB=$db q "SELECT sync_mode FROM improv.model WHERE name = '$m'")" \
			"$(DB=s q "SELECT sync_mode FROM improv.model WHERE name = '$m'")" "$db: $m's sync mode"
		DB=$db q "UPDATE public.f_$m SET v = 3 WHERE k = 'a'"
	done
	DB=$db q "SELECT improv.recalc('mn')" >/dev/null
	eq "$(DB=$db q "$W improv_tg.w")" "a=-2,b=-3" "$db: trigger mode follows a write"
	eq "$(DB=$db q "$W improv_cm.w")" "a=-2,b=-3" "$db: commit mode follows a write"
	eq "$(DB=$db q "$W improv_mn.w")" "a=-2,b=-3" "$db: manual mode recalcs"
done
# The worker serves database t only: a logical model in r1 or r2 is checked
# by a recalc; the restored model in t above shows the worker resumes.
for db in r1 r2; do
	DB=$db q "SELECT improv.recalc('lg')" >/dev/null
	eq "$(DB=$db q "$W improv_lg.w")" "a=-2,b=-3" "$db: the logical model recalcs"
done
echo "ok: a plain pg_restore and psql -f restore every sync mode; each follows writes"

# ---- 4c. a parallel restore --------------------------------------------------
# CREATE EXTENSION makes the catalog's foreign keys before any row, and
# pg_restore -j does not know the order they need (improv.restore_rows).
restore() { "$PG_BIN/pg_restore" -h "$D" -p "$P" -U improv -d "$1" "${@:2}" "$D/s.dump" 2>"$D/$1.err"; }
CATALOG=$(DB=s q "SELECT string_agg(format('SELECT %L, count(*) FROM %s', c.oid::regclass, c.oid::regclass), ' UNION ALL ')
  FROM pg_extension e, unnest(e.extconfig) t(oid) JOIN pg_class c USING (oid) WHERE e.extname = 'pg_improv' AND c.relkind = 'r'")
restored() { # database, how, whether the worker serves it
	eq "$(DB=$1 q "$CATALOG ORDER BY 1")" "$(DB=s q "$CATALOG ORDER BY 1")" "$2: every catalog row, once"
	for m in lg tg cm mn; do
		eq "$(DB=$1 q "$W improv_$m.w")" "a=-4,b=-3" "$2: $m's restored results"
		DB=$1 q "UPDATE public.f_$m SET v = 3 WHERE k = 'a'"
	done
	DB=$1 q "SELECT improv.recalc('mn')" >/dev/null
	if [ -z "${3:-}" ]; then
		DB=$1 q "SELECT improv.recalc('lg')" >/dev/null
	else
		for _ in $(seq 200); do [ "$(DB=$1 q "$W improv_lg.w")" = "a=-2,b=-3" ] && break; sleep 0.05; done
	fi
	for m in lg tg cm mn; do eq "$(DB=$1 q "$W improv_$m.w")" "a=-2,b=-3" "$2: $m follows a write"; done
	DB=$1 q "SET client_min_messages = error; SELECT improv.create_model('fresh')" >/dev/null # ids keep minting
}
SCRIPT="SET check_function_bodies = false; SELECT pg_catalog.set_config('search_path', '', false)"
# First the orders that did harm, one at a time; then whatever -j makes of it.
#
# The bound tables' rows come while the catalog has the bindings and not yet
# the items, and, after --schema-only, with the sync triggers there. No model
# may fail that COMMIT (the table would lose its rows) or mint items itself.
FIRST="model category category_binding measure binding"
# shellcheck disable=SC2046,SC2086
{ "$PG_BIN/pg_restore" -a -n improv $(printf -- '-t %s ' $FIRST) -f - "$D/s.dump"; echo "SELECT pg_catalog.pg_sleep(3);"; } >"$D/half.sql"
"$PG_BIN/pg_restore" -l "$D/s.dump" | grep -vE "TABLE DATA improv (${FIRST// /|}) " >"$D/rest.list"
for schema in --section=pre-data --schema-only; do
	"$PG_BIN/createdb" -h "$D" -p "$P" -U improv half
	restore half $schema || fail "$schema: $(cat "$D/half.err")"
	"$PG_BIN/psql" -h "$D" -p "$P" -U improv -d half -qAtX -v ON_ERROR_STOP=1 -f "$D/half.sql" >/dev/null &
	sleep 1
	restore half -a -N improv -j 2 || fail "$schema: the tables beside a half loaded catalog: $(cat "$D/half.err")"
	eq "$(DB=half q "SELECT count(*) FROM improv.item")" 0 "$schema: no item is minted beside a restore"
	wait
	restore half -a -n improv -L "$D/rest.list" || fail "$schema: the rest of the catalog: $(cat "$D/half.err")"
	[ $schema = --schema-only ] || restore half --section=post-data || fail "post-data: $(cat "$D/half.err")"
	restored half "$schema, the tables before the catalog's items"
	"$PG_BIN/dropdb" -h "$D" -p "$P" -U improv --force half
done
# The schema, the tables, and only then the catalog, as --data-only loads them
# when a bound table's schema sorts before improv: the triggers on the tables
# and on a result table with access policies are there, and no model is.
"$PG_BIN/createdb" -h "$D" -p "$P" -U improv late
restore late --schema-only || fail "--schema-only: $(cat "$D/late.err")"
restore late -a -N improv || fail "the tables before the catalog: $(cat "$D/late.err")"
restore late -a -n improv || fail "the catalog after the tables: $(cat "$D/late.err")"
restored late "the tables before the catalog"
# Two tables of one model commit side by side, each truncated first, as
# pg_restore -j does. A recompute at either COMMIT locks the model and reads
# the other table: a deadlock, which cost one of the tables its rows.
DB=late q "CREATE TABLE public.kept AS SELECT * FROM improv.binding; DELETE FROM improv.binding"
"$PG_BIN/psql" -h "$D" -p "$P" -U improv -d late -qAtX -v ON_ERROR_STOP=1 -c "$SCRIPT" -c "INSERT INTO improv.binding SELECT * FROM public.kept" -c "SELECT pg_sleep(5)" >/dev/null &
sleep 0.5
for m in cm tg; do
	load() { # table, its rows, seconds before its COMMIT
		PGAPPNAME=pg_restore "$PG_BIN/psql" -h "$D" -p "$P" -U improv -d late -qAtX -v ON_ERROR_STOP=1 -c "$SCRIPT" \
			-c "BEGIN; TRUNCATE TABLE ONLY public.$1; INSERT INTO public.$1 VALUES $2; SELECT pg_sleep($3); COMMIT" >/dev/null 2>"$D/$1.err"
	}
	load "g_$m" "('a', 5), ('b', 5)" 1.5 &
	sleep 0.4
	load "f_$m" "('a', 3), ('b', 2)" 0 || true
	wait $! || true
	eq "$(grep -h ERROR "$D/f_$m.err" "$D/g_$m.err" || true)" "" "$m: two bound tables restored side by side"
	eq "$(DB=late q "SELECT (SELECT count(*) FROM public.f_$m) + (SELECT count(*) FROM public.g_$m)")" 4 "$m: their rows"
done
wait
for m in cm tg; do
	DB=late q "UPDATE public.f_$m SET v = 4 WHERE k = 'a'"
	eq "$(DB=late q "$W improv_$m.w")" "a=-1,b=-3" "$m follows a write afterwards"
done
echo "ok: in every order, a restored table keeps its rows, whatever mode the model that binds it is in"
for round in 1 2 3; do
	for j in 2 4 8; do
		for how in "" --exit-on-error; do
			"$PG_BIN/createdb" -h "$D" -p "$P" -U improv par
			restore par -j $j $how || fail "pg_restore -j $j $how, round $round: $(grep ERROR "$D/par.err")"
			restored par "pg_restore -j $j $how, round $round"
			"$PG_BIN/dropdb" -h "$D" -p "$P" -U improv --force par
		done
	done
done
serve() { # the worker's database, without the slot of the one before
	start "shared_preload_libraries = 'pg_improv'
		wal_level = logical
		improv.database = '$1'
		improv.poll_ms = 50"
	for _ in $(seq 200); do
		q "SELECT pg_drop_replication_slot(slot_name) FROM pg_replication_slots WHERE database <> '$1'" >/dev/null 2>&1 && break
		sleep 0.05
	done
}
for j in 1 2 4 8; do
	"$PG_BIN/createdb" -h "$D" -p "$P" -U improv "served$j"
	serve "served$j"
	restore "served$j" -j $j || fail "pg_restore -j $j beside the worker: $(grep ERROR "$D/served$j.err")"
	restored "served$j" "pg_restore -j $j beside the worker" served
done
echo "ok: pg_restore -j 2, 4 and 8 keep every model, in every sync mode, also beside the sync worker"

# A session that loaded a dump and stays open holds the worker, and says so.
{ sed -n '/^SET\|^SELECT pg_catalog.set_config/p' "$D/s.sql"; echo "INSERT INTO improv.view SELECT id, 1, 'v', '{}' FROM improv.model WHERE name = 'lg';"
  echo "SELECT pg_catalog.pg_sleep(3);"; } >"$D/open.sql"
"$PG_BIN/psql" -h "$D" -p "$P" -U improv -d served8 -qAtX -v ON_ERROR_STOP=1 -f "$D/open.sql" >/dev/null &
sleep 1
eq "$(DB=served8 q "SELECT last_error LIKE 'the sync worker waits for session %' FROM improv.status('lg')")" t "status names the session that restores"
wait
eq "$(DB=served8 q "SELECT last_error IS NULL FROM improv.status('lg')")" t "and no longer once it ended"

# What the keys keep, in a restored database.
DB=served8 q "CREATE ROLE loader LOGIN BYPASSRLS; GRANT USAGE ON SCHEMA improv TO loader; GRANT INSERT ON improv.meta TO loader"
# (Any role may take the lock a restore holds: only one that may load a dump
# past the keys makes the worker wait.)
"$PG_BIN/psql" -h "$D" -p "$P" -U loader -d served8 -qAtX -c "SELECT pg_advisory_lock_shared(hashtext('improv.restore'))" -c "SELECT pg_sleep(3)" >/dev/null &
sleep 0.5
DB=served8 q "UPDATE public.f_lg SET v = 7 WHERE k = 'a'"
for _ in $(seq 40); do [ "$(DB=served8 q "$W improv_lg.w")" = "a=2,b=-3" ] && break; sleep 0.05; done
eq "$(DB=served8 q "$W improv_lg.w")" "a=2,b=-3" "the worker beside an ordinary role that holds the lock"
wait
ORPHAN="INSERT INTO improv.meta VALUES (999, '{}')"
for who in "improv SELECT 1" "loader $SCRIPT"; do
	err=$("$PG_BIN/psql" -h "$D" -p "$P" -U "${who%% *}" -d served8 -qAtX -v ON_ERROR_STOP=1 -c "${who#* }" -c "$ORPHAN" 2>&1) && fail "a row without its model, by $who"
	case $err in *'violates foreign key constraint "meta_model_id_fkey"'*) ;; *) fail "a row without its model, by $who: $err" ;; esac
done
eq "$("$PG_BIN/psql" -h "$D" -p "$P" -U improv -d served8 -qAtX -v ON_ERROR_STOP=1 -c "$SCRIPT" \
	-c "BEGIN; $ORPHAN; SHOW session_replication_role; ROLLBACK" | tail -1)" origin "the role is the session's own again after the statement"
"$PG_BIN/psql" -h "$D" -p "$P" -U improv -d served8 -qAtX -c "BEGIN; DELETE FROM improv.model WHERE name = 'fresh'; SELECT pg_sleep(1); COMMIT" >/dev/null &
sleep 0.4
err=$(DB=served8 q "INSERT INTO improv.view SELECT id, 1, 'v', '{}' FROM improv.model WHERE name = 'fresh'" 2>&1) && fail "a row for a model that is being deleted"
case $err in *"violates foreign key"*) ;; *) fail "a row for a model that is being deleted: $err" ;; esac
wait
DB=served8 q "DELETE FROM improv.category c USING improv.model m WHERE m.id = c.model_id AND m.name = 'tg'"
eq "$(DB=served8 q "SELECT count(*) FROM improv.category_binding b JOIN improv.model m ON m.id = b.model_id WHERE m.name = 'tg'")" 0 "a category's bindings go with it"
# By the model's owner, with no right on any other table.
mn=$(DB=served8 q "SELECT id FROM improv.model WHERE name = 'mn'")
DB=served8 q "CREATE ROLE ann LOGIN; GRANT USAGE ON SCHEMA improv TO ann; GRANT SELECT, DELETE ON improv.model TO ann; UPDATE improv.model SET owner = 'ann' WHERE id = $mn"
ROWS=$(DB=served8 q "SELECT string_agg(format('SELECT %L FROM %s WHERE model_id = $mn', a.attrelid::regclass, a.attrelid::regclass), ' UNION ')
  FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid WHERE c.relnamespace = 'improv'::regnamespace AND c.relkind = 'r' AND a.attname = 'model_id'
  AND c.relname <> 'policy_audit'")
eq "$(DB=served8 q "SELECT count(*) > 7 FROM ($ROWS) x")" t "the model has rows in the other tables"
"$PG_BIN/psql" -h "$D" -p "$P" -U ann -d served8 -qAtX -v ON_ERROR_STOP=1 -c "DELETE FROM improv.model WHERE name = 'mn'"
eq "$(DB=served8 q "$ROWS")" "" "a deleted model's rows go with it"
echo "ok: the catalog's keys hold outside a restore, and a deleted model takes its rows along"

# A restore that stopped before the models and the id sequence were in: a new
# model must not take over the rows of the one whose id it gets, whoever
# makes it (row-level security hides those rows from ann).
"$PG_BIN/createdb" -h "$D" -p "$P" -U improv stopped
restore stopped --section=pre-data || fail "pre-data: $(cat "$D/stopped.err")"
"$PG_BIN/pg_restore" -l "$D/s.dump" | grep "TABLE DATA improv " | grep -vE "TABLE DATA improv (model|model_version) " >"$D/orphans.list"
restore stopped -a -L "$D/orphans.list" || fail "the rows without their models: $(cat "$D/stopped.err")"
DB=stopped q "GRANT improv_user TO ann"
for who in ann improv ann improv; do # ids 1 to 4, the four models'
	err=$("$PG_BIN/psql" -h "$D" -p "$P" -U $who -d stopped -qAtX -v ON_ERROR_STOP=1 -c "SELECT improv.create_model('new')" 2>&1) && fail "$who's new model took over a lost model's rows"
	case $err in *"has rows of another model"*) ;; *) fail "$who's new model beside a lost model's rows: $err" ;; esac
done
DB=stopped q "SET client_min_messages = error; SELECT improv.create_model('new')" >/dev/null
eq "$(DB=stopped q "SELECT count(*) FROM improv.measure s JOIN improv.model m ON m.id = s.model_id")" 0 "a model with a free id starts empty"
DB=stopped q "SET client_min_messages = warning; TRUNCATE improv.model, improv.policy_audit CASCADE"
restore stopped --section=data || fail "loading it again: $(cat "$D/stopped.err")"
restore stopped --section=post-data || fail "post-data: $(cat "$D/stopped.err")"
restored stopped "a stopped restore, emptied and loaded again"
echo "ok: a new model never takes over the rows a stopped restore left, and the catalog can be loaded again"

# A superuser can load rows past the keys outside a restore as well. A model
# that cannot be read then is an error, in a call and in the worker, which
# goes on with the others.
worker() { q "SELECT pid FROM pg_stat_activity WHERE backend_type = 'pg_improv sync'"; }
pid=$(worker)
"$PG_BIN/psql" -h "$D" -p "$P" -U improv -d served8 -qAtX -v ON_ERROR_STOP=1 -c "$SCRIPT" \
	-c "INSERT INTO improv.item SELECT id, 900, 77, 'ghost' FROM improv.model WHERE name = 'lg'" -c "INSERT INTO improv.item VALUES (999, 1, 1, 'ghost')" >/dev/null
DB=served8 q "UPDATE improv.model_version SET tx = tx + 1"
err=$(DB=served8 q "SELECT improv.recalc('lg')" 2>&1) && fail "recalc of a model with an item of no category"
case $err in *"item 900 references unknown category 77"*) ;; *) fail "recalc of a model with an item of no category: $err" ;; esac
ERR="SELECT coalesce(last_error, '') LIKE '%unknown category 77%' FROM improv.status('lg')"
for _ in $(seq 100); do [ "$(DB=served8 q "$ERR")" = t ] && break; sleep 0.05; done
eq "$(DB=served8 q "$ERR")" t "the worker's error for it"
DB=served8 q "DELETE FROM improv.item WHERE name = 'ghost'; UPDATE public.f_lg SET v = 9 WHERE k = 'a'"
for _ in $(seq 400); do [ "$(DB=served8 q "$W improv_lg.w")" = "a=4,b=-3" ] && break; sleep 0.05; done
eq "$(DB=served8 q "$W improv_lg.w")" "a=4,b=-3" "the model follows again without it"
eq "$(worker)" "$pid" "the worker that had the error is still the same one"
echo "ok: rows that a superuser loaded past the keys give an error and no crash"

# The runbook's repair of what pg_restore -j made before 0.15.2, in the
# database the worker serves, whose slot is there: the dump's position in
# another server's WAL must not have the worker skip what is written here.
# (A poll between the two commands would drop the slot and hide that.)
serve served4
for _ in $(seq 200); do
	[ "$(DB=served4 q "SELECT count(*) FROM pg_replication_slots WHERE database = 'served4' AND NOT active")" = 1 ] && break
	sleep 0.05
done
DB=served4 q "ALTER SYSTEM SET improv.poll_ms = 3000"
DB=served4 q "SELECT pg_reload_conf()" >/dev/null
DB=served4 q "DELETE FROM improv.item; DELETE FROM improv.measure; DELETE FROM improv.binding; DELETE FROM improv.category_binding"
sleep 0.5
DB=served4 q "SET client_min_messages = warning; TRUNCATE improv.model, improv.policy_audit CASCADE"
eq "$(DB=served4 q "$ROWS")" "" "TRUNCATE ... CASCADE empties the catalog"
restore served4 -a -n improv || fail "the runbook's repair: $(cat "$D/served4.err")"
DB=served4 q "ALTER SYSTEM SET improv.poll_ms = 50"
DB=served4 q "SELECT pg_reload_conf()" >/dev/null
eq "$(DB=served4 q "$CATALOG ORDER BY 1")" "$(DB=s q "$CATALOG ORDER BY 1")" "the repair: every catalog row, once"
for m in lg tg cm mn; do DB=served4 q "UPDATE public.f_$m SET v = 4 WHERE k = 'a'"; done
DB=served4 q "SELECT improv.recalc('mn')" >/dev/null
for _ in $(seq 200); do [ "$(DB=served4 q "$W improv_lg.w")" = "a=-1,b=-3" ] && break; sleep 0.05; done
for m in lg tg cm mn; do eq "$(DB=served4 q "$W improv_$m.w")" "a=-1,b=-3" "the repair: $m follows a write"; done
# A session that was open all along (it has cached which tables commit mode
# follows) sees the bindings that were loaded meanwhile.
DB=served4 q "CREATE TABLE public.other (x int); CREATE TABLE public.kept AS SELECT b.* FROM improv.binding b JOIN improv.model m ON m.id = b.model_id WHERE m.name = 'cm'"
DB=served4 q "DELETE FROM improv.binding b USING public.kept k WHERE b.model_id = k.model_id"
"$PG_BIN/psql" -h "$D" -p "$P" -U improv -d served4 -qAtX -v ON_ERROR_STOP=1 -c "INSERT INTO public.other VALUES (1)" \
	-c "SELECT pg_sleep(1.5)" -c "UPDATE public.f_cm SET v = 5 WHERE k = 'a'" >/dev/null &
sleep 0.5
"$PG_BIN/psql" -h "$D" -p "$P" -U improv -d served4 -qAtX -v ON_ERROR_STOP=1 -c "$SCRIPT" -c "INSERT INTO improv.binding SELECT * FROM public.kept" >/dev/null
wait
eq "$(DB=served4 q "$W improv_cm.w")" "a=0,b=-3" "the repair: a session open all along follows the restored bindings"
echo "ok: the runbook's repair of an earlier pg_restore -j brings every model back"
serve t

# ---- 5. changing a model in use -----------------------------------------------
# Three writers update a row each of one bound table while its models change.
# (A mode change locked the model and then the table; a writer has its table
# first and then waits for the model.)
q "ALTER SYSTEM SET deadlock_timeout = '200ms'"
q "SELECT pg_reload_conf()" >/dev/null
q "CREATE TABLE hot (k text PRIMARY KEY, v float8, u float8)"
q "INSERT INTO hot SELECT 'k' || g, 0, 0 FROM generate_series(1, 3) g"
model5() { # name, mode
	for s in "create_model('$1')" "set_sync_mode('$1','manual')" "bind_category('$1','K','hot','k')" \
		"bind_measure('$1','V','hot','v')" "define('$1','W = V * 2')" "set_sync_mode('$1','$2')"; do q "SELECT improv.$s"; done
}
model5 hotm manual >/dev/null
for mode in trigger commit logical; do
	q "SELECT improv.set_sync_mode('hotm','$mode')"
	rm -f "$D/stop5"
	: >"$D/out5"
	writers=()
	for w in 1 2 3; do
		(while [ ! -f "$D/stop5" ]; do q "UPDATE hot SET v = v + 1 WHERE k = 'k$w'" >>"$D/out5" 2>&1 || true; done) &
		writers+=($!)
	done
	for i in $(seq 8); do
		{
			q "SELECT improv.set_sync_mode('hotm','$mode')"
			q "SELECT improv.bind_measure('hotm','U$i','hot','u')"
			q "SELECT improv.drop_measure('hotm','U$i')"
			model5 "hot$i" "$mode"
			q "SELECT improv.drop_model('hot$i')"
		} >>"$D/out5" 2>&1 || true
	done
	touch "$D/stop5"
	wait "${writers[@]}"
	errors=$(grep "ERROR" "$D/out5" | sort | uniq -c | head -5 || true)
	[ -z "$errors" ] || fail "$mode mode: changing a model beside its writers: $errors"
	for _ in $(seq 200); do
		bad=$(q "SELECT count(*) FROM hot FULL JOIN improv_hotm.w USING (k) WHERE v * 2 IS DISTINCT FROM value")
		[ "$bad" = 0 ] && break
		sleep 0.05
	done
	eq "$bad" 0 "$mode mode: wrong results after changing the model beside its writers"
done
echo "ok: set_sync_mode, bind_measure, drop_measure, create_model and drop_model beside three writers: no statement fails, in trigger, commit and logical mode"
echo PASS
