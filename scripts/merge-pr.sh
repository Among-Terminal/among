#!/bin/sh
# Merge a pull request only after its CodeRabbit review has finished and every
# review thread is resolved.
#
# This is the local counterpart of the required Review gate check. Use it
# instead of a bare `gh pr merge`; the script refuses to merge when the review
# is pending, failed, or still has open threads.
set -eu

usage() {
  echo "usage: $0 <pr-number> [gh pr merge options...]" >&2
  exit 2
}

pr_number=${1:-}
[ -n "$pr_number" ] || usage
shift

if [ -z "${GITHUB_REPOSITORY:-}" ]; then
  GITHUB_REPOSITORY=$(gh repo view --json nameWithOwner -q .nameWithOwner)
fi
export GITHUB_REPOSITORY
export PR_NUMBER="$pr_number"

sh "$(dirname "$0")/check-review-threads.sh"

exec gh pr merge "$pr_number" "$@"
