#!/usr/bin/env bash
# Usage: release-issues.sh <generated.md >with-issues.md
# Reads GitHub's generated release notes and adds, under each pull request that closed two or more issues, one
# "  - <name> #<number>" line per issue. The name is the pull request's own heading for it, "## <name> (#<number>)",
# and the issue's title where it has none. Needs gh with a token that can read the repo's issues and pull requests.
# A failed or incomplete lookup prints nothing and fails, so notes never ship with a list missing.
set -euo pipefail

# GitHub refuses a query that could return 500,000 nodes, and each pull request here counts as 10,200.
BATCH=25
body=$(cat)
# The pull request each generated bullet ends in; New Contributors names some again.
numbers=$(awk '
  /^##+ / { skip = /New Contributors/ }
  !skip && /^\* .* in https:\/\/[^ ]+\/pull\/[0-9]+$/ { sub(/.*\//, ""); print }' <<<"$body" | sort -un)

# One {key, value} line per pull request. Always a file: the descriptions overflow the size limit of an argument.
found=$(mktemp)
trap 'rm -f "$found"' EXIT
while [[ -n $numbers ]]; do
  asked=$(head -n "$BATCH" <<<"$numbers")
  numbers=$(tail -n "+$((BATCH + 1))" <<<"$numbers")
  fields=
  for n in $asked; do fields+=" p$n: pullRequest(number:$n) { ...closed }"; done
  # gh fills in {owner} and {repo}, and exits non-zero when the answer carries errors.
  # shellcheck disable=SC2016
  query='query($owner: String!, $name: String!) { repository(owner: $owner, name: $name) {'$fields' } }
    fragment closed on PullRequest { body closingIssuesReferences(first: 100) { totalCount nodes {
      number title state stateReason repository { nameWithOwner }
      timelineItems(last: 1, itemTypes: [CLOSED_EVENT]) { nodes { ... on ClosedEvent { closer { ... on PullRequest { number } } } } }
      labels(first: 100) { nodes { name } } } } }'
  answer=$(gh api graphql -F 'owner={owner}' -F 'name={repo}' -f "query=$query")
  jq -c --arg asked "$asked" '
    .data.repository as $r
    | $asked | split("\n")[] as $n | $r["p\($n)"] as $pr | $pr.closingIssuesReferences as $c
      | if $c == null or $c.totalCount != ($c.nodes | length)
        then error("release-issues: no complete issue list for pull request \($n)")
        else {key: $n, value: {body: ($pr.body // ""), issues: $c.nodes}} end' <<<"$answer" >>"$found"
done

# A name is a stranger's text: controls and line breaks go, every punctuation character outside plain `code` is
# escaped, and a word joiner keeps GitHub from reading @name, #1, GH-1, :emoji: and $math$, which a backslash alone does not.
jq -Rrs --slurpfile found "$found" '
  def safe:
    gsub("[\\p{Cc}\\p{Zl}\\p{Zp}]"; " ") | gsub("\\p{Cf}"; "") | gsub(" +"; " ") | ltrimstr(" ") | rtrimstr(" ")
    | gsub("(?<code>`[^`\\\\]+`(?!`))|(?<c>[!-/:-@\\[-`{-~])";
        .code // "\(if .c == "$" then "\u2060" else "" end)\\\(.c)\(if .c | IN("@", "#", "-", ":", "$") then "\u2060" else "" end)");
  # Whether anything shows: the listed letters and symbol are drawn as blanks.
  def visible: gsub("[\u115f\u1160\u2800\u3164\uffa0]"; "") | test("[\\p{L}\\p{N}\\p{P}\\p{S}]");
  # The headings that name one issue, in order: {number, name}. No name is as long as 500 characters, and a line
  # of endless spaces would exhaust the matcher.
  def headings: [gsub("\r"; "") | split("\n")[] | select(length < 500) | capture("^##+ +(?<name>.*[^ ]) +\\(#(?<n>[0-9]+)\\) *$") | select(.name | visible) | {number: (.n | tonumber), name}];
  # The labels .github/release.yml keeps out of the notes.
  def housekeeping: any(.labels.nodes[].name; IN("chore", "ci", "dependencies", "skip-changelog"));
  ($found | from_entries) as $closed
  | reduce (rtrimstr("\n") | split("\n")[]) as $line ({skip: false, out: []};
      if $line | test("^##+ ") then .skip = ($line | test("New Contributors")) else . end
      | .out += [$line]
      | (if .skip then null
         else $line | capture("^\\* .* in https://(?<host>[^/ ]+)/(?<repo>[^ ]+)/pull/(?<n>[0-9]+)$") // null end) as $pr
      | if $pr == null then .
        else ($closed[$pr.n].body | headings) as $names
          | $pr.n as $n | ([$closed[$pr.n].issues[] | select(.state == "CLOSED" and .stateReason == "COMPLETED"
                 and .repository.nameWithOwner == $pr.repo and (housekeeping | not)
                 # GitHub links every pull request that names the issue; one that closed it is its own.
                 and ((.timelineItems.nodes[0].closer.number // $n | tostring) == $n))
                 | .number as $i | ([$names | to_entries[] | select(.value.number == $i)][0]) as $named
                 | {number, name: ($named.value.name // .title), at: ($named.key // infinite)}]
               | sort_by(.at, .number)) as $list
          | if ($list | length) < 2 then . else .out += [$list[] | "  - \(.name | safe) #\(.number)"] end
        end)
  | .out[]' <<<"$body"
