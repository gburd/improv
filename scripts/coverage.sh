#!/usr/bin/env bash
# Coverage gate: every improv_* crate must reach >= 90% of functions AND
# >= 90% of branches (inline #[cfg(test)] modules are excluded from the
# denominator via `coverage_nightly`; see CONTRIBUTING.md).
#
# Usage: scripts/coverage.sh [--html] [MIN_PERCENT]
#   needs: rustup nightly with llvm-tools-preview, cargo-llvm-cov.
#   optional: IMPROV_TEST_PG="host=... user=... password=... dbname=..." to
#   include the live Postgres tests (storage_sql, storage_pg, store, cli, gui),
#   and IMPROV_TEST_PG_TLS for storage_pg's TLS ones (CONTRIBUTING.md).
set -euo pipefail
cd "$(dirname "$0")/.."

html=0
if [[ ${1:-} == --html ]]; then html=1; shift; fi
min=${1:-90}

mkdir -p target
cargo +nightly llvm-cov --locked --workspace --branch --no-fail-fast --summary-only \
	>target/coverage-summary.txt
if ((html)); then
	cargo +nightly llvm-cov report --branch --html --output-dir target/coverage-html
	echo "HTML report: target/coverage-html/html/index.html"
fi

# Columns of `--summary-only`: Filename Regions Missed Cover Functions Missed
# Executed Lines Missed Cover Branches Missed Cover. Aggregate per crate.
# The four binary crates share one build script, packaging/windows/resource.rs.
# llvm-cov names it relative to the paths' common base, so it shows up either
# as ../packaging/... (the base is under crates/) or packaging/... (the base
# is the repo root, once a root-level crate like improv_android_ffi widens it).
# A build script runs on the host at build time and ships in no binary, so it
# is not part of the runtime coverage gate; skip it either way.
# The same base decides whether a crate's paths start with crates/, so accept
# both, and count the crates: once every crate under crates/ was averaged into
# one row, which hides a crate below the minimum.
crates=$(cargo metadata --locked --no-deps --format-version 1 |
	python3 -c 'import json, sys; print(len(json.load(sys.stdin)["packages"]))')
awk -v min="$min" -v crates="$crates" '
	NR > 2 && $1 ~ /\.rs$/ && $1 !~ /^\.\./ && $1 !~ /^packaging\// {
		split($1, p, "/"); c = p[1] == "crates" ? p[2] : p[1]
		F[c] += $5; FM[c] += $6; B[c] += $11; BM[c] += $12
	}
	/^TOTAL/ { total = $0 }
	END {
		bad = 0; seen = 0
		printf "%-16s %8s %8s\n", "crate", "fn%", "branch%"
		for (c in F) {
			seen++
			fp = 100 * (F[c] - FM[c]) / F[c]
			bp = B[c] ? 100 * (B[c] - BM[c]) / B[c] : 100
			flag = (fp < min || bp < min) ? "  <-- below " min "%" : ""
			if (flag != "") bad = 1
			printf "%-16s %7.2f%% %7.2f%%%s\n", c, fp, bp, flag
		}
		print total
		if (seen < crates) {
			printf "coverage.sh: %d crates in the summary, %d in the workspace\n", seen, crates > "/dev/stderr"
			bad = 1
		}
		exit bad
	}' target/coverage-summary.txt | sort
