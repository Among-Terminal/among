#!/bin/sh
# Fail when CodeRabbit has not finished reviewing a pull request, when its
# review did not succeed, or when a CodeRabbit review thread is still open.
#
# The check is deliberately separate from the CodeRabbit check run: a bot
# summary saying "pass" does not mean its inline findings were addressed. A
# thread counts as handled when GitHub marks it resolved, or when the line it
# pointed at is outdated because the code changed.
set -eu

: "${PR_NUMBER:?PR_NUMBER is required}"
: "${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is required}"

owner=${GITHUB_REPOSITORY%%/*}
repo=${GITHUB_REPOSITORY#*/}

query='
query($owner: String!, $repo: String!, $number: Int!) {
  repository(owner: $owner, name: $repo) {
    pullRequest(number: $number) {
      reviewThreads(first: 100) {
        pageInfo { hasNextPage }
        nodes {
          isResolved
          isOutdated
          comments(first: 50) {
            nodes {
              author { login }
              path
              line
              body
            }
          }
        }
      }
      statusCheckRollup {
        contexts(first: 100) {
          nodes {
            __typename
            ... on CheckRun { name status conclusion }
          }
        }
      }
    }
  }
}'

data=$(gh api graphql -f query="$query" -F owner="$owner" -F repo="$repo" -F number="$PR_NUMBER")

check=$(printf '%s' "$data" | jq -r '
  .data.repository.pullRequest.statusCheckRollup.contexts.nodes[]
  | select(.__typename == "CheckRun" and .name == "CodeRabbit")
  | "\(.status) \(.conclusion // "")"
' | head -n 1)

if [ -z "$check" ]; then
  echo "CodeRabbit review check is missing; wait for the bot to review this pull request." >&2
  exit 1
fi

check_status=${check%% *}
check_conclusion=${check#* }

if [ "$check_status" != "COMPLETED" ]; then
  echo "CodeRabbit review is $check_status; wait for it to finish." >&2
  exit 1
fi

case "$check_conclusion" in
  SKIPPED|NEUTRAL)
    echo "CodeRabbit skipped the review ($check_conclusion); there are no findings to enforce."
    exit 0
    ;;
  SUCCESS)
    ;;
  *)
    echo "CodeRabbit review concluded $check_conclusion; resolve the review before merging." >&2
    exit 1
    ;;
esac

if [ "$(printf '%s' "$data" | jq -r '.data.repository.pullRequest.reviewThreads.pageInfo.hasNextPage')" = "true" ]; then
  echo "CodeRabbit has more than 100 review threads; paginate this gate before merging." >&2
  exit 1
fi

unresolved=$(printf '%s' "$data" | jq -r '
  .data.repository.pullRequest.reviewThreads.nodes[]
  | select(.isResolved == false and .isOutdated == false)
  | [.comments.nodes[] | select((.author.login // "") | test("coderabbit"; "i"))]
  | select(length > 0)
  | .[0]
  | "\(.path):\(.line // "?") \(.body | split("\n")[0] | .[0:240])"
')

if [ -n "$unresolved" ]; then
  echo "Unresolved CodeRabbit review threads:" >&2
  printf '%s\n' "$unresolved" >&2
  exit 1
fi

echo "CodeRabbit review is complete and every review thread is resolved."
