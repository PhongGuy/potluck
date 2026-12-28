#!/usr/bin/env bash
# Checks which closed issues release-issues.sh lists under a pull request and how it writes their titles, with
# a stub gh that answers the lookup from a canned table; GitHub is never reached.
set -euo pipefail
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
SCRIPT=$ROOT/scripts/release-issues.sh
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
FAILS=0
fail() { echo "FAIL: $*" >&2; FAILS=$((FAILS + 1)); }

# The stub answers each pull request the query names from $WORK/prs, an object of number to issues, with $FAKE_BODY
# as its description.
mkdir -p "$WORK/bin"
cat >"$WORK/bin/gh" <<'STUB'
#!/usr/bin/env bash
echo "$1 $2" >>"$FAKE_GH_LOG"
[[ -z ${FAKE_GH_FAIL:-} ]] || { echo "gh: HTTP 502" >&2; exit 1; }
query=$(printf '%s\n' "$@" | sed -n 's/^query=//p')
# GitHub refuses a query that could return more than 500,000 nodes.
read -r issues labels < <(grep -oE 'first: ?[0-9]+' <<<"$query" | grep -oE '[0-9]+' | tr '\n' ' '; echo)
asked=$(grep -o 'pullRequest(number:' <<<"$query" | wc -l)
((asked * issues * (labels + 1) <= 500000)) || { echo "gh: exceeds the maximum limit of 500,000" >&2; exit 1; }
jq -n --arg q "$query" --argjson short "${FAKE_SHORT:-0}" --slurpfile prs "$FAKE_PRS" --arg body "${FAKE_BODY:-}" '
  [$q | scan("pullRequest\\(number:([0-9]+)\\)")[0]] as $asked
  | {data: {repository: ([$asked[] as $n | $prs[0][$n] as $i
      | {key: "p\($n)", value: (if $i == null then null
          else {body: $body, closingIssuesReferences: {totalCount: ($i | length + $short), nodes: $i}} end)}] | from_entries)}}'
STUB
chmod +x "$WORK/bin/gh"

# issue <number> <title> [labels,comma separated] [state] [reason] [repository] [closing pull request]
issue() {
  jq -cn --argjson n "$1" --arg t "$2" --arg l "${3:-bug}" --arg s "${4:-CLOSED}" --arg r "${5:-COMPLETED}" \
    --arg repo "${6:-PhongGuy/dbento}" --argjson by "${7:-null}" '{number: $n, title: $t, state: $s, stateReason: $r,
      repository: {nameWithOwner: $repo}, timelineItems: {nodes: [{closer: (if $by then {number: $by} else null end)}]}, labels: {nodes: ($l | split(",") | map({name: .}))}}'
}
# pr <number>: the issues on stdin become the ones that pull request closed.
prs() { echo '{}' >"$WORK/prs"; : >"$WORK/gh-log"; }
pr() { jq -s '.' >"$WORK/one"; jq --arg n "$1" --slurpfile i "$WORK/one" '.[$n] = $i[0]' "$WORK/prs" >"$WORK/new"; mv "$WORK/new" "$WORK/prs"; }
line() { echo "* $1 by @someone in https://github.com/PhongGuy/dbento/pull/$2"; }
filter() { PATH=$WORK/bin:$PATH FAKE_GH_LOG=$WORK/gh-log FAKE_PRS=$WORK/prs bash "$SCRIPT"; }

test_two_or_more_issues_are_listed_in_order_and_one_is_not() {
  prs
  { issue 12 'Second'; issue 9 'First'; } | pr 41
  issue 13 'Alone' | pr 42
  : | pr 43
  local out
  out=$({ echo "## What's Changed"; line many 41; line one 42; line none 43; echo; echo '**Full Changelog**: x'; } | filter) || { fail "filter failed"; return 0; }
  [[ $out == "$(printf '%s\n' "## What's Changed" "$(line many 41)" '  - First #9' '  - Second #12' "$(line one 42)" "$(line none 43)" '' '**Full Changelog**: x')" ]] \
    || fail "got:"$'\n'"$out"
}

test_the_heading_in_the_pull_request_names_the_issue() {
  prs
  { issue 7 'No heading'; issue 9 'It may break'; issue 12 'It hangs'; issue 3 'Not alone in its heading'; } | pr 41
  local body
  body=$(printf '%s\r\n' 'Closes #9' '## `COPY` never hangs (#12)' 'text (#7)' '### It works (#9)  ' '## Half of it (first half of #3)' '## Tests')
  # A line far too long to be a name is passed over, not matched for minutes.
  body+=$'\n## '$(printf '%60000s' '')
  [[ $(line x 41 | FAKE_BODY=$body filter | tail -n +2) == $'  - `COPY` never hangs #12\n  - It works #9\n  - Not alone in its heading #3\n  - No heading #7' ]] \
    || fail "named: $(line x 41 | FAKE_BODY=$body filter)"
}

test_a_heading_without_a_visible_character_names_nothing() {
  prs
  { issue 7 'Its title'; issue 9 Other; } | pr 41
  local body blank
  for blank in $'\u200b\u2060' $'\u00a0' $'\u3164' $'\u2800'; do
    body="## $blank (#7)"$'\n## Named (#9)'
    [[ $(line x 41 | FAKE_BODY=$body filter | tail -n +2) == $'  - Named #9\n  - Its title #7' ]] || fail "named: $(line x 41 | FAKE_BODY=$body filter)"
  done
}

test_only_issues_this_repository_finished_count() {
  local skip
  for skip in "$(issue 2 No bug OPEN '')" "$(issue 2 No bug CLOSED NOT_PLANNED)" "$(issue 2 No bug CLOSED COMPLETED other/repo)" \
    "$(issue 2 No bug CLOSED COMPLETED '' 40)"; do
    prs
    { issue 1 Yes; echo "$skip"; issue 3 'Yes too' bug CLOSED COMPLETED '' 41; } | pr 41
    [[ $(line x 41 | filter | tail -n +2) == $'  - Yes #1\n  - Yes too #3' ]] || fail "listed: $(line x 41 | filter)"
    # One issue left after the others are gone is no list.
    { issue 1 Yes; echo "$skip"; } | pr 41
    [[ $(line x 41 | filter) == "$(line x 41)" ]] || fail "a list of one: $(line x 41 | filter)"
  done
}

test_the_labels_release_yml_leaves_out_are_left_out() {
  local label labels
  labels=$(sed -n '/^  exclude:/,/^  categories:/s/^    labels: \[\(.*\)\]$/\1/p' "$ROOT/.github/release.yml" | tr -d ' ' | tr ',' '\n')
  [[ -n $labels ]] || { fail "no excluded labels in release.yml"; return 0; }
  while IFS= read -r label; do
    prs
    { issue 1 Yes; issue 2 No "bug,$label"; issue 3 'Yes too'; } | pr 41
    [[ $(line x 41 | filter | tail -n +2) == $'  - Yes #1\n  - Yes too #3' ]] || fail "$label is listed"
  done <<<"$labels"
}

test_a_title_cannot_mention_link_or_break_the_line() {
  prs
  { issue 1 $'a\nb\u2028c\u202e @octocat #7 <b>x</b> [l](https://e.example) ![i](u) `code @x` ` ``y` **b** \\ <!-- c GH-7 :tada: $x$'; issue 2 Plain; } | pr 41
  local out
  out=$(line x 41 | filter)
  [[ $(wc -l <<<"$out") == 3 ]] || fail "the title broke its line: $out"
  [[ $(sed -n 2p <<<"$out") == $'  - a b c \\@\u2060octocat \\#\u20607 \\<b\\>x\\<\\/b\\> \\[l\\]\\(https\\:\u2060\\/\\/e\\.example\\) \\!\\[i\\]\\(u\\) `code @x` \\` \\``y` \\*\\*b\\*\\* \\\\ \\<\\!\\-\u2060\\-\u2060 c GH\\-\u20607 \\:\u2060tada\\:\u2060 \u2060\\$\u2060x\u2060\\$\u2060 #1' ]] \
    || fail "escaped as: $(sed -n 2p <<<"$out")"
}

test_new_contributors_and_other_text_ask_nothing() {
  prs
  local body
  body=$(printf '%s\n' '## New Contributors' '* @someone made their first contribution in https://github.com/PhongGuy/dbento/pull/41' '' '**Full Changelog**: x')
  [[ $(filter <<<"$body") == "$body" ]] || fail "text changed: $(filter <<<"$body")"
  [[ ! -s $WORK/gh-log ]] || fail "asked GitHub: $(cat "$WORK/gh-log")"
}

test_many_pull_requests_with_long_descriptions_are_asked_in_batches() {
  prs
  local n body
  body=$(printf '%03000d' 0)
  jq -n '[range(1; 121) | {key: tostring, value: []}] | from_entries | .["120"] = $i' --slurpfile i <({ issue 1 A; issue 2 B; }) >"$WORK/prs"
  [[ $(for ((n = 1; n <= 120; n++)); do line x "$n"; done | FAKE_BODY=$body filter | tail -2) == $'  - A #1\n  - B #2' ]] || fail "the last batch is missing"
  [[ $(wc -l <"$WORK/gh-log") == 5 ]] || fail "$(wc -l <"$WORK/gh-log") calls"
}

test_a_lookup_that_fails_or_is_incomplete_prints_nothing() {
  local out
  prs
  { issue 1 A; issue 2 B; } | pr 41
  if out=$(line x 41 | FAKE_GH_FAIL=1 filter 2>/dev/null) || [[ -n $out ]]; then fail "a failed call printed: $out"; fi
  if out=$(line x 41 | FAKE_SHORT=1 filter 2>/dev/null) || [[ -n $out ]]; then fail "a cut list printed: $out"; fi
  if out=$(line x 99 | filter 2>/dev/null) || [[ -n $out ]]; then fail "an unknown pull request printed: $out"; fi
}

for t in $(declare -F | awk '{print $3}' | grep '^test_'); do "$t"; done
if ((FAILS > 0)); then echo "$FAILS failure(s)" >&2; exit 1; fi
echo "release issues tests passed"
