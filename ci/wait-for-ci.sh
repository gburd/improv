#!/usr/bin/env bash
# Wait until ci.yml has passed on a commit.  A release publishes only what CI
# has finished checking: PGXN never takes a version back.
#
#   ci/wait-for-ci.sh SHA      (needs gh, and a token with `actions: read`)
#
# Fails at once when CI failed or was cancelled, after 15 minutes when it has
# no run on SHA, and after 3 hours in any case (CI takes 1.5 to 2.5).
set -euo pipefail
sha=${1:?usage: ci/wait-for-ci.sh SHA}
fail() { echo "::error::$*. Get CI to pass on this commit, then re-run the failed jobs." >&2; exit 1; }
seen=""
for minute in $(seq 0 180); do
	# A failed API call is a run not seen yet: ask again.
	run=$(gh run list --workflow ci.yml --event push --commit "$sha" --limit 1 \
		--json status,conclusion,url --jq '.[] | "\(.status) \(.conclusion) \(.url)"') || run=""
	case $run in
	"completed success "*) echo "CI passed on $sha: ${run##* }"; exit 0 ;;
	"completed "*) fail "CI did not pass on $sha: ${run#completed }" ;;
	?*) seen=1 ;;
	esac
	[ -n "$seen" ] || [ "$minute" -lt 15 ] || fail "CI has no run on $sha"
	echo "minute $minute: ${run:-no CI run on $sha yet}"
	sleep 60
done
fail "CI has not finished on $sha after 3 hours"
