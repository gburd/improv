#!/usr/bin/env bash
# A CycloneDX SBOM for each binary and extension in a release, written next
# to the archives. release.yml's `sboms` job runs it, apart from the job that
# signs and publishes, because cargo-cyclonedx is third-party code compiled on
# the spot.
#
# Usage: ci/release-sboms.sh TAG DIST
#   TAG   the release tag (vX.Y.Z) the archives are named for
#   DIST  the directory of release archives
# Needs cargo-cyclonedx.
set -euo pipefail
export LC_ALL=C

usage="usage: ci/release-sboms.sh TAG DIST"
tag=${1:?$usage}
dist=$(cd "${2:?$usage}" && pwd)
ver=${tag#v}
root=$(cd "$(dirname "$0")/.." && pwd)
linux=x86_64-unknown-linux-gnu
# The SBOMs' timestamp is the commit's, so a rerun writes the same files.
SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(git -C "$root" log -1 --format=%ct)}
export SOURCE_DATE_EPOCH

die() {
	echo "release-sboms: $*" >&2
	exit 1
}

# cdx DIR TARGET [ARGS]: SBOMs for DIR's binaries and cdylibs, written by
# cargo cyclonedx into each crate's directory as <name>_<kind>_<TARGET>.cdx.json.
cdx() {
	local dir=$1 target=$2
	shift 2
	cargo cyclonedx -q --manifest-path "$root/$dir/Cargo.toml" --describe binaries \
		--format json --spec-version 1.5 --target "$target" --target-in-filename "$@"
}

# take FILE NAME: move one generated SBOM into DIST as NAME.
take() {
	[[ -f $1 ]] || die "cargo cyclonedx wrote no ${1#"$root"/}"
	mv "$1" "$dist/$2"
}

# Drop the SBOMs cargo cyclonedx wrote that do not ship (build helpers).
tidy() {
	find "$root/crates" -maxdepth 2 -name "*_$1.cdx.json" -delete
}

shopt -s nullglob
n=0
for f in "$dist"/*; do
	name=${f##*/}
	case $name in
	SHA256SUMS* | *.cdx.json) continue ;; # left by an earlier run
	"improv-$ver-duckdb-linux_amd64.tar.gz")
		cdx crates/duckdb_improv $linux
		take "$root/crates/duckdb_improv/duckdb_improv_cdylib_$linux.cdx.json" "${name%.tar.gz}.cdx.json"
		;;
	"pg_improv-$ver-pg"*-x86_64-linux.tar.gz)
		pg=${name#"pg_improv-$ver-pg"}
		pg=${pg%%-*}
		cdx crates/pg_improv $linux --no-default-features --features "pg$pg"
		take "$root/crates/pg_improv/pg_improv_cdylib_$linux.cdx.json" "${name%.tar.gz}.cdx.json"
		;;
	"improv-$tag-"*.tar.gz | "improv-$tag-"*.zip)
		target=${name#"improv-$tag-"}
		target=${target%.tar.gz}
		target=${target%.zip}
		cdx . "$target"
		for crate_bin in cli:improv tui:improv-tui server:improv-server gui:improv-gui; do
			bin=${crate_bin#*:}
			take "$root/crates/${crate_bin%%:*}/${bin}_bin_$target.cdx.json" "$bin-$tag-$target.cdx.json"
		done
		;;
	# The .deb and .rpm repackage a tarball above (ci/packages.sh), and each
	# .msi a zip (ci/windows-msi.ps1): the same binaries, so the archive's
	# SBOMs describe them; SHA256SUMS covers them.
	"improv_${ver}-1_amd64.deb" | "improv-${ver}-1.x86_64.rpm")
		[ -e "$dist/improv-$tag-$linux.tar.gz" ] || die "$name without improv-$tag-$linux.tar.gz"
		continue
		;;
	"improv-$ver-x64.msi")
		[ -e "$dist/improv-$tag-x86_64-pc-windows-msvc.zip" ] || die "$name without its zip"
		continue
		;;
	"improv-$ver-arm64.msi")
		[ -e "$dist/improv-$tag-aarch64-pc-windows-msvc.zip" ] || die "$name without its zip"
		continue
		;;
	postgresql-*-improv_"${ver}"-1_amd64.deb | postgresql*-improv-"${ver}"-1.x86_64.rpm)
		pg=${name#postgresql}
		pg=${pg#-}
		pg=${pg%%-*}
		[ -e "$dist/pg_improv-$ver-pg$pg-x86_64-linux.tar.gz" ] || die "$name without its pg_improv tarball"
		continue
		;;
	*) die "$name: not a release artifact this script knows (add an SBOM rule)" ;;
	esac
	tidy "${target:-$linux}"
	unset target
	n=$((n + 1))
done
((n)) || die "no release artifacts in $dist"
echo "release-sboms: $n artifacts"
