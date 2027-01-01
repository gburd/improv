#!/usr/bin/env python3
"""Concurrency test for the improv DuckDB extension: client threads, each with
its own cursor on ONE database, call improv_calc (the shared formula cache)
and improv(...) (the connection pool) at once.

Every thread checks its own results, so a cross-thread mix-up in the cache or
a pooled connection shows up as a wrong value, not just a crash.

Then what else needs more than one connection or one database: see each
test's own comment.

Usage: python3 test/concurrency.py build/release/improv.duckdb_extension
(needs the duckdb Python package: 1.5.6, or a 2.0 dev build)."""
import collections
import os
import subprocess
import sys
import tempfile
import threading

import duckdb

EXT = sys.argv[1]
THREADS, ROUNDS = 16, 25
TMP = tempfile.mkdtemp()


def connect(name):
    c = duckdb.connect(os.path.join(TMP, name), config={"allow_unsigned_extensions": "true"})
    c.load_extension(EXT)
    return c


con = connect("conc.duckdb")
con.execute("CREATE TABLE f AS SELECT i % 7 AS k, i AS v FROM range(700) t(i)")
MODEL = "category K = k\ninput V = v sum\nW = V * {m}\n"
# sum(v) for k: v = 7j + k, j = 0..99
want_k = {k: sum(7 * j + k for j in range(100)) for k in range(7)}

errors, lock = [], threading.Lock()


def worker(t):
    cur = con.cursor()
    try:
        for r in range(ROUNDS):
            # Shared formula, per-thread inputs: one cache entry, many evals.
            got = cur.execute(
                "SELECT sum(improv_calc('x * 2 + t', json_object('x', i, 't', ?))) FROM range(200) s(i)",
                [t]).fetchone()[0]
            if got != sum(i * 2 + t for i in range(200)):
                raise AssertionError(f"improv_calc: {got}")
            # Per-thread formula text: distinct cache entries.
            got = cur.execute(f"SELECT improv_calc('{t} * 1000 + {r}')").fetchone()[0]
            if got != t * 1000 + r:
                raise AssertionError(f"improv_calc literal: {got}")
            # improv(...) reads the table on a pooled connection.
            rows = cur.execute("SELECT \"K\", value FROM improv('f', ?) ORDER BY 1",
                               [MODEL.format(m=t + 1)]).fetchall()
            if rows != [(str(k), float(want_k[k] * (t + 1))) for k in range(7)]:
                raise AssertionError(f"improv: {rows[:2]}...")
    except Exception as e:  # noqa: BLE001
        with lock:
            errors.append(f"thread {t}: {e}")


ts = [threading.Thread(target=worker, args=(t,)) for t in range(THREADS)]
for t in ts:
    t.start()
for t in ts:
    t.join()


def check(name, got, want):
    if got != want:
        errors.append(f"{name}: got {got}, want {want}")


# improv() reads the database it is called in, not the first one that loaded
# the extension.
other = connect("other.duckdb")
other.execute("CREATE TABLE f AS SELECT 0 AS k, 222 AS v")
one = MODEL.format(m=1)
check("second database", other.execute("SELECT value FROM improv('f', ?)", [one]).fetchall(), [(222.0,)])
check("first database", len(con.execute("SELECT value FROM improv('f', ?)", [one]).fetchall()), 7)

# All of improv()'s reads see one version of the table. A writer keeps a = b,
# and keeps adding items, so a Diff other than 0 mixes two versions and an
# item in one read but not in another is an error.
con.execute("CREATE TABLE w AS SELECT i AS k, 0::DOUBLE AS a, 0::DOUBLE AS b FROM range(2000) t(i)")
done, commits = threading.Event(), 0


def write():
    global commits
    cur = con.cursor()
    while not done.is_set():
        n = commits + 1
        cur.execute(f"BEGIN; UPDATE w SET a = {n}, b = {n}; INSERT INTO w VALUES ({2000 + n}, {n}, {n}); COMMIT")
        commits = n


writer = threading.Thread(target=write)
writer.start()
seen = collections.Counter()
for _ in range(50):
    try:
        wrong = con.execute("""SELECT count(*) FROM improv('w', 'category K = k
input A = a
input B = b
Diff = A - B') WHERE value <> 0""").fetchone()[0]
        seen["mixed versions" if wrong else "one version"] += 1
    except duckdb.Error as e:
        seen[str(e)[:60]] += 1
done.set()
writer.join()
check("improv() while another session writes", dict(seen), {"one version": 50})
if commits < 10:
    errors.append(f"the writer committed only {commits} times")

# Sessions with a TEMP table f, and sessions without one, share the extension's
# connections. The first always get the error, the others always their numbers.
seen = collections.Counter()


def session(t):
    cur = con.cursor()
    temp = t % 2 == 0
    if temp:
        cur.execute("CREATE TEMP TABLE f AS SELECT 0 AS k, -1 AS v")
    for _ in range(ROUNDS):
        try:
            got = sorted(v for (v,) in cur.execute("SELECT value FROM improv('f', ?)", [one]).fetchall())
            got = "right" if got == sorted(map(float, want_k.values())) else str(got)
        except duckdb.Error as e:
            got = "named" if '"f" is a TEMP table or view' in str(e) else str(e)
        with lock:
            seen["TEMP" if temp else "no TEMP", got] += 1


ts = [threading.Thread(target=session, args=(t,)) for t in range(THREADS)]
for t in ts:
    t.start()
for t in ts:
    t.join()
half = THREADS // 2 * ROUNDS
check("TEMP tables of some sessions", dict(seen), {("TEMP", "named"): half, ("no TEMP", "right"): half})

# improv() over a view that uses improv(): the outer call holds a connection
# while the inner one needs another. With 2 connections and more callers than
# that, a call works or says what to change; it never waits for good (the
# job's time limit is the check). A pool of 1 has none for the inner call.
VIEW = "CREATE VIEW stacked AS SELECT \"K\", value FROM improv('f', 'category K = k\ninput V = v\nW = V')"
OVER = "SELECT value FROM improv('stacked', 'category K = K\ninput V = value\nX = V * 2')"
FULL = "set the environment variable IMPROV_DUCKDB_POOL to a larger number"


def stacked(pool, threads, rounds):
    os.environ["IMPROV_DUCKDB_POOL"] = str(pool)
    db = connect(f"stacked{pool}.duckdb")
    db.execute("CREATE TABLE f AS SELECT 1 AS k, 21 AS v")
    seen = collections.Counter()
    try:
        db.execute(VIEW)
    except duckdb.Error as e:
        return {str(e): 1}

    def call():
        cur = db.cursor()
        for _ in range(rounds):
            try:
                got = str(cur.execute(OVER).fetchall())
            except duckdb.Error as e:
                got = FULL if FULL in str(e) else str(e)
            with lock:
                seen[got] += 1

    callers = [threading.Thread(target=call, daemon=True) for _ in range(threads)]
    for t in callers:
        t.start()
    for t in callers:
        t.join(timeout=60)
        if t.is_alive():
            seen["waits for good"] += 1
            break
    return seen


check("a stacked model, one connection", dict(stacked(1, 1, 1)), {FULL: 1})
check("a stacked model, one caller", dict(stacked(2, 1, 5)), {"[(42.0,)]": 5})
seen = stacked(3, 8, 40)
if set(seen) - {"[(42.0,)]", FULL} or not seen["[(42.0,)]"]:
    errors.append(f"stacked models, 8 callers: {dict(seen)}")
print("stacked models, 8 callers, 3 connections:", dict(seen))

# Without its connections the extension does not keep a closed file open, and
# improv_calc does not need them.
os.environ["IMPROV_DUCKDB_POOL"] = "0"
off = connect("off.duckdb")
check("improv_calc without connections", off.execute("SELECT improv_calc('1 + 1')").fetchall(), [(2.0,)])
try:
    off.execute("SELECT * FROM improv('FROM range(3) t(k)', 'category K = k\nW = POSITION(K)')").fetchall()
    errors.append("improv() without connections: no error")
except duckdb.Error as e:
    if "IMPROV_DUCKDB_POOL is 0" not in str(e):
        errors.append(f"improv() without connections: {e}")
off.close()
reopen = "import duckdb, sys; duckdb.connect(sys.argv[1])"
r = subprocess.run([sys.executable, "-c", reopen, os.path.join(TMP, "off.duckdb")], capture_output=True, text=True, timeout=60)
check("another process opens the closed file", r.stderr[-300:], "")

print("\n".join(errors) or f"concurrency OK: {THREADS} threads x {ROUNDS} rounds (duckdb {duckdb.__version__})")
sys.stdout.flush()
os._exit(1 if errors else 0)  # not waiting for a caller that hangs
