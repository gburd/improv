#!/usr/bin/env bash
# cargo-deny (advisories, licences, bans, sources) over every Cargo.lock in
# the repository: the root workspace's, and those of the crates that are
# their own workspace (gui_cosmic, pg_improv, duckdb_improv, fuzz).
#
#   ci/deny.sh
#
# Checks them all before it fails, so one run names everything to fix.  Each
# uses the deny.toml nearest its manifest: crates/gui_cosmic has its own, the
# others share the root's.  Needs cargo-deny and git.
set -euo pipefail
cd "$(dirname "$0")/.."
locks=$(git ls-files '*Cargo.lock')
failed=()
for lock in $locks; do
	echo "== $lock"
	cargo deny --locked --all-features --manifest-path "${lock%.lock}.toml" check || failed+=("$lock")
done
[ ${#failed[@]} -eq 0 ] || { echo "deny.sh: cargo-deny failed for ${failed[*]}" >&2; exit 1; }
