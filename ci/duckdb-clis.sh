#!/usr/bin/env bash
# Fetch the two DuckDB CLIs the improv DuckDB extension is tested against:
# the v1.5.6 release (its C API floor) and v2.0.0, the release the DuckDB
# Community Extensions registry builds against (duckdb/community-extensions
# .github/workflows/build.yml: duckdb_commit d54cbbe3).
#
#   ci/duckdb-clis.sh <dir>   ->  <dir>/v1.5.6/duckdb  <dir>/v2.0.0/duckdb
#
# Linux x86_64 only (the release asset names).
set -euo pipefail
dir=${1:?usage: ci/duckdb-clis.sh <dir>}
V156=v1.5.6
V20=v2.0.0
V20_COMMIT=d54cbbe3df17e8e5ce68312f483b4155836112aa
V156_SHA256=6e89deac1ebbc36eed0291caf8b567b030c7b86ac35998f71854e22b3c5d5e2f
V20_SHA256=c6507206baf7793c6013dbd82368469a45f20dc0e17a6f92f204602f652ed2bc
mkdir -p "$dir/$V156" "$dir/$V20"

# fetch VERSION ASSET SHA256: download a release asset, checked, to $dir/VERSION/cli.
fetch() {
	curl -fsSL "https://github.com/duckdb/duckdb/releases/download/$1/$2" -o "$dir/$1/cli"
	echo "$3  $dir/$1/cli" | sha256sum -c --quiet
}

if [ ! -x "$dir/$V156/duckdb" ]; then
	fetch $V156 duckdb_cli-linux-amd64.zip $V156_SHA256
	unzip -qo "$dir/$V156/cli" -d "$dir/$V156"
	rm -f "$dir/$V156/cli"
fi

if [ ! -x "$dir/$V20/duckdb" ]; then
	fetch $V20 duckdb-cli-linux-amd64.tar.gz $V20_SHA256
	tar -xzf "$dir/$V20/cli" -C "$dir/$V20"
	rm -f "$dir/$V20/cli"
fi

"$dir/$V156/duckdb" --version
"$dir/$V20/duckdb" --version
"$dir/$V20/duckdb" -noheader -list -c "SELECT source_id FROM pragma_version()" | grep -q "^${V20_COMMIT:0:10}$"
