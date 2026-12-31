#!/usr/bin/env bash
# Report a failed scheduled run as a GitHub issue: comment on the open issue
# with this title, or open one.  Nobody watches the Actions tab for a job
# that no push started.
#
#   ci/report-failure.sh TITLE      (in a job with `issues: write`)
#
# Needs gh with GH_TOKEN, and the GITHUB_* variables Actions sets.
set -euo pipefail
export TITLE=${1:?usage: ci/report-failure.sh TITLE}
export GH_REPO=$GITHUB_REPOSITORY
body="Failed on $(date -u +%F) at $GITHUB_SHA: $GITHUB_SERVER_URL/$GITHUB_REPOSITORY/actions/runs/$GITHUB_RUN_ID"
n=$(gh issue list --state open --limit 1000 --json number,title \
	--jq 'map(select(.title == env.TITLE))[0].number // empty')
if [ -n "$n" ]; then
	gh issue comment "$n" --body "$body"
else
	gh issue create --title "$TITLE" --body "$body

Later failures are added here as comments.  Close this once a run passes."
fi
