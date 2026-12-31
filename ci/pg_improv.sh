#!/usr/bin/env bash
# The pg_improv CI job for one Postgres major, as GitHub, Forgejo and a
# local run all execute it:
#
#   ci/pg_improv.sh <PGMAJOR>      e.g. ci/pg_improv.sh 18
#
# Run as root inside a Debian container (rust:*-trixie) or on a box that
# already has the PGDG packages. It installs Postgres <PGMAJOR> from PGDG,
# builds pg_improv for it with pgrx, and runs, in order:
#   fmt + clippy -D warnings, the #[pg_test] suite, pgspot on the generated
#   and update SQL, tests/pg-reference.py (docs/src/pg-reference.md matches
#   the installed extension), tests/txn.sh (no-preload CREATE EXTENSION, the schema
#   check, transactional semantics, dump/restore), tests/privileges.sh (a
#   model acts as its owner: RLS in every sync mode), tests/policies.sh
#   (Cedar access policies: every read path, edits, audit, freshness), tests/logical.sh (the
#   sync worker end to end), tests/tutorial-sales.sh and tests/finance.sh
#   (the guide's Postgres tutorial and family-finance example), tests/limits.sh (resource limits: worker
#   slots, wal_keep_size, disk full), tests/scale.sh at its small default size
#   (aggregated bindings under random batches), tests/failover.sh on PG 17+
#   (a streaming standby promoted, with and without failover slots),
#   tests/upgrade.sh (ALTER EXTENSION UPDATE from every earlier release that
#   builds for <PGMAJOR>; each release's build is cached in PGI_OLD_CACHE,
#   default pgi's ~/.cache/pgi-old/<version>/<major>), on PG 17 the PGXN dist
#   build, and on PG 18+ tests/pg_upgrade.sh (pg_upgrade from the previous
#   major, which it installs too).
# Steps that need a non-root user (pgrx refuses initdb as root) run as `pgi`.
set -euo pipefail
pg=${1:?usage: ci/pg_improv.sh <PGMAJOR>}
root=$(cd "$(dirname "$0")/.." && pwd)
crate="$root/crates/pg_improv"
PG_CONFIG=/usr/lib/postgresql/$pg/bin/pg_config
export DEBIAN_FRONTEND=noninteractive

step() { echo; echo "::group::$*" 2>/dev/null || true; echo "== $*"; }
end() { echo "::endgroup::" 2>/dev/null || true; }

if [ ! -x "$PG_CONFIG" ]; then
	step "install Postgres $pg (PGDG) and build deps"
	apt-get update -qq
	apt-get install -y -qq --no-install-recommends postgresql-common ca-certificates curl gnupg >/dev/null
	/usr/share/postgresql-common/pgdg/apt.postgresql.org.sh -y >/dev/null
	apt-get install -y -qq --no-install-recommends "postgresql-$pg" "postgresql-server-dev-$pg" \
		libclang-dev clang sudo zip python3 python3-venv git >/dev/null
	end
fi

step "cargo-pgrx, pgspot"
rustup component add rustfmt clippy >/dev/null 2>&1 || true
# The cargo-pgrx of the crate's pgrx pin (they must match; this replaces a
# cached older one, and is a no-op when it is already installed).
cargo install -q cargo-pgrx --version "$(sed -n 's/^pgrx = "=\{0,1\}\([0-9.]*\)"/\1/p' "$crate/Cargo.toml")" --locked
if ! command -v pgspot >/dev/null; then
	python3 -m venv /opt/pgspot && /opt/pgspot/bin/pip install -q pgspot==0.9.3
	export PATH="/opt/pgspot/bin:$PATH"
fi
id pgi >/dev/null 2>&1 || useradd -m pgi
chmod -R a+w "/usr/share/postgresql/$pg/extension" "/usr/lib/postgresql/$pg/lib"
chown -R pgi "$root" "${CARGO_HOME:-$HOME/.cargo}"
git config --global --add safe.directory "$root"
# (CARGO_BUILD_JOBS only when set: cargo rejects an empty value.)
run() { sudo -u pgi env PATH="$PATH" CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" \
	RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" ${CARGO_BUILD_JOBS:+CARGO_BUILD_JOBS="$CARGO_BUILD_JOBS"} "$@"; }
run sh -c "git config --global --add safe.directory '$root'"
run cargo pgrx init "--pg$pg" "$PG_CONFIG" >/dev/null
end

cd "$crate"
feat=(--no-default-features --features "pg$pg")
step "fmt + clippy (pg$pg)"
cargo fmt --check
run cargo clippy --locked "${feat[@]}" --all-targets -- -D warnings
end

step "pg_test (pg$pg)"
run cargo pgrx test --cargo=--locked "pg$pg" "${feat[@]}"
end

step "pgspot"
ver=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
run cargo pgrx schema --cargo=--locked "pg$pg" "${feat[@]}" --out "/tmp/pg_improv--$ver.sql" >/dev/null
# PS001/PS016 (unqualified operators and built-in calls in CHECK constraints and
# defaults) are noise for objects created in the extension's own schema.
pgspot --ignore PS001 --ignore PS016 "/tmp/pg_improv--$ver.sql" sql/pg_improv--*--*.sql
end

step "install, tests/txn.sh (pg$pg)"
run cargo pgrx install --cargo=--locked --release "${feat[@]}" --pg-config "$PG_CONFIG"
run env PG_BIN="/usr/lib/postgresql/$pg/bin" ./tests/txn.sh
end

step "tests/pg-reference.py: the SQL reference matches the extension (pg$pg)"
run env PG_BIN="/usr/lib/postgresql/$pg/bin" ./tests/pg-reference.py
end

step "tests/privileges.sh (pg$pg)"
# The improv CLI, to check the Postgres model store against this catalog.
(cd "$root" && run cargo build --locked -q -p improv_cli)
run env PG_BIN="/usr/lib/postgresql/$pg/bin" IMPROV="$root/target/debug/improv" ./tests/privileges.sh
end

step "tests/policies.sh: access policies (pg$pg)"
run env PG_BIN="/usr/lib/postgresql/$pg/bin" ./tests/policies.sh
end

step "tests/logical.sh (pg$pg)"
run env PG_BIN="/usr/lib/postgresql/$pg/bin" N_SINGLE=10 N_BULK=3 ./tests/logical.sh
end

step "tests/tutorial-sales.sh: the guide's Postgres tutorial (pg$pg)"
run env PG_BIN="/usr/lib/postgresql/$pg/bin" ./tests/tutorial-sales.sh
end

# The example's schema uses MERGE ... WHEN NOT MATCHED BY SOURCE (PG 17+).
if [ "$pg" -ge 17 ]; then
	step "tests/finance.sh: the guide's family-finance example (pg$pg)"
	run env PG_BIN="/usr/lib/postgresql/$pg/bin" ./tests/finance.sh
	end
fi

step "tests/limits.sh: resource limits (pg$pg)"
run env PG_BIN="/usr/lib/postgresql/$pg/bin" ./tests/limits.sh
end

step "tests/scale.sh, small (pg$pg)"
run env PG_BIN="/usr/lib/postgresql/$pg/bin" ./tests/scale.sh
end

if [ "$pg" -ge 17 ]; then
	step "tests/failover.sh: a standby promoted (pg$pg)"
	run env PG_BIN="/usr/lib/postgresql/$pg/bin" ./tests/failover.sh
	end
fi

step "tests/upgrade.sh: ALTER EXTENSION UPDATE from every release (pg$pg)"
# (Before the pg_upgrade step below, which re-runs `cargo pgrx init` for the
# previous major.)
if [ -n "${PGI_OLD_CACHE:-}" ]; then mkdir -p "$PGI_OLD_CACHE" && chown -R pgi "$PGI_OLD_CACHE"; fi
run env PG_CONFIG="$PG_CONFIG" ${PGI_OLD_CACHE:+PGI_OLD_CACHE="$PGI_OLD_CACHE"} ./tests/upgrade.sh
end

if [ "$pg" -ge 18 ]; then
	old_major=$((pg - 1))
	step "tests/pg_upgrade.sh: pg_upgrade $old_major -> $pg"
	old=/usr/lib/postgresql/$old_major/bin
	if [ ! -x "$old/pg_config" ]; then
		apt-get install -y -qq --no-install-recommends "postgresql-$old_major" "postgresql-server-dev-$old_major" >/dev/null
		chmod -R a+w "/usr/share/postgresql/$old_major/extension" "/usr/lib/postgresql/$old_major/lib"
	fi
	run cargo pgrx init "--pg$old_major" "$old/pg_config" >/dev/null
	run cargo pgrx install --cargo=--locked --release --no-default-features --features "pg$old_major" --pg-config "$old/pg_config"
	run env OLD_BIN="$old" NEW_BIN="/usr/lib/postgresql/$pg/bin" ./tests/pg_upgrade.sh
	end
fi

if [ "$pg" = 17 ]; then
	step "PGXN dist"
	run "$root/ci/pgxn-dist.sh" "pg$pg"
	end
fi
echo "pg_improv CI on PG $pg: PASS"
