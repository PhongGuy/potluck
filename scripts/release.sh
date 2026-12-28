#!/usr/bin/env bash
# Release helpers for the release workflow: the version named by a tag, the
# release manifest, the image index push and tags, and the draft release notes.
set -euo pipefail

readonly IMAGE=ghcr.io/phongguy/potluck
readonly RELEASES=https://github.com/PhongGuy/potluck/releases/tag

# Print X.Y.Z[-pre] for a tag vX.Y.Z[-pre] whose core numbers are written
# without leading zeros; any other tag is refused.
tag_version() {
  if [[ ! $1 =~ ^v((0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z.-]+)?)$ ]]; then
    echo "release.sh: '$1' is not a vX.Y.Z[-pre] tag" >&2
    return 1
  fi
  echo "${BASH_REMATCH[1]}"
}

# Refuse TAG unless its version is the [workspace.package] version in TOML, so a
# tag can never publish an image whose binaries report another version.
check_version() {
  local tag=$1 toml=$2 version workspace
  version=$(tag_version "$tag") || return 1
  # Named here, since the read below discards python3's own stderr.
  if ! command -v python3 > /dev/null; then
    echo "release.sh: check-version needs python3" >&2
    return 1
  fi
  # tomllib reads the table itself, so decoy version keys elsewhere never match.
  if ! workspace=$(python3 -I -c 'import sys, tomllib
with open(sys.argv[1], "rb") as f:
    print(tomllib.load(f)["workspace"]["package"]["version"])' "$toml" 2>/dev/null); then
    echo "release.sh: no [workspace.package] version in $toml" >&2
    return 1
  fi
  if [[ $version != "$workspace" ]]; then
    echo "release.sh: tag $tag is version $version but $toml has version $workspace" >&2
    return 1
  fi
}

# Refuse anything but a sha256:<64 hex> image digest.
check_digest() {
  if [[ ! $1 =~ ^sha256:[0-9a-f]{64}$ ]]; then
    echo "release.sh: '$1' is not a sha256 image digest" >&2
    return 1
  fi
}

# Write OUT, the release manifest for TAG whose image index is DIGEST. Both are
# checked before OUT is touched, so a refusal leaves no file behind.
release_manifest() {
  local tag=$1 digest=$2 out=$3 version
  version=$(tag_version "$tag") || return 1
  check_digest "$digest" || return 1
  jq -n --arg version "$version" --arg image "$IMAGE" --arg digest "$digest" \
    --arg published "$(date -u +%Y-%m-%dT%H:%M:%SZ)" --arg notes_url "$RELEASES/$tag" \
    '{$version, $image, $digest, $published, $notes_url}' >"$out"
}

# Print the digest of the manifest REF names (its raw bytes are left in RAW), or
# nothing when the registry says REF itself is not found. Any other failure fails,
# so a registry error or a missing blob is never read as a missing tag.
ref_digest() {
  local ref=$1 raw=${2:-$WORK/raw}
  if ! docker buildx imagetools inspect --raw "$ref" >"$raw" 2>"$WORK/err"; then
    grep -qF "$ref: not found" "$WORK/err" && return 0
    cat "$WORK/err" >&2
    echo "release.sh: could not read $ref from the registry" >&2
    return 1
  fi
  echo "sha256:$(sha256sum <"$raw" | cut -c1-64)"
}

# Point IMAGE:TAG at the index DIGEST and read it back, failing unless the
# registry now names DIGEST there.
point_tag() {
  local image=$1 tag=$2 digest=$3 got
  docker buildx imagetools create -t "$image:$tag" "$image@$digest" >&2 || return 1
  got=$(ref_digest "$image:$tag") || return 1
  if [[ $got != "$digest" ]]; then
    echo "release.sh: $image:$tag names ${got:-nothing} after tagging, not $digest" >&2
    return 1
  fi
}

# Push the annotated index of the per-architecture DIGESTs for TAG to IMAGE by
# digest only and print that digest. The digest is planned with a dry run first
# and the pushed bytes must hash to it, so what was planned is what is published.
push_index() {
  local image=$1 tag=$2 digest plan want got existing
  shift 2
  tag_version "$tag" >/dev/null || return 1
  for digest; do check_digest "$digest" || return 1; done
  if [[ -z ${GITHUB_REPOSITORY:-} || -z ${GITHUB_SHA:-} ]]; then
    echo "release.sh: push-index needs GITHUB_REPOSITORY and GITHUB_SHA" >&2
    return 1
  fi
  # One argument list for the dry run and the push, so the two cannot diverge.
  local args=(
    --annotation "index:org.opencontainers.image.source=https://github.com/$GITHUB_REPOSITORY"
    --annotation "index:org.opencontainers.image.version=$tag"
    --annotation "index:org.opencontainers.image.revision=$GITHUB_SHA"
    --annotation "index:org.opencontainers.image.licenses=MIT OR Apache-2.0"
  )
  for digest; do args+=("$image@$digest"); done
  existing=$(ref_digest "$image:$tag") || return 1
  if [[ -n $existing ]]; then
    echo "release.sh: $image:$tag already exists at $existing; a pushed version is never replaced" >&2
    return 1
  fi
  # The dry run prints the index plus one newline, which the capture drops.
  plan=$(docker buildx imagetools create --dry-run "${args[@]}") || return 1
  want=sha256:$(printf '%s' "$plan" | sha256sum | cut -c1-64)
  docker buildx imagetools create -t "$image@$want" "${args[@]}" >&2 || return 1
  got=$(ref_digest "$image@$want") || return 1
  if [[ $got != "$want" ]]; then
    echo "release.sh: the pushed index at $image@$want differs from the planned one (registry has ${got:-nothing})" >&2
    return 1
  fi
  echo "$want"
}

# Tag the signed index DIGEST as IMAGE:TAG, a no-op when the tag already names it
# and a refusal when it names another. A final vX.Y.Z also moves latest, but
# only past an older version: a back-port release leaves latest where it is.
tag_index() {
  local image=$1 tag=$2 digest=$3 current version
  tag_version "$tag" >/dev/null || return 1
  check_digest "$digest" || return 1
  current=$(ref_digest "$image:$tag") || return 1
  if [[ $current == "$digest" ]]; then
    echo "release.sh: $image:$tag already names $digest; left as is" >&2
  elif [[ -n $current ]]; then
    echo "release.sh: $image:$tag names $current, not $digest; a version tag never moves" >&2
    return 1
  else
    point_tag "$image" "$tag" "$digest" || return 1
  fi
  [[ $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || return 0
  current=$(ref_digest "$image:latest" "$WORK/latest") || return 1
  if [[ -z $current ]]; then
    point_tag "$image" latest "$digest"
    return
  fi
  [[ $current != "$digest" ]] || return 0
  if ! version=$(jq -er '.annotations["org.opencontainers.image.version"] | strings' "$WORK/latest" 2>/dev/null); then
    echo "release.sh: $image:latest has no version annotation, so it is left at $current." >&2
    echo "release.sh: if $tag is the newest release, run 'docker buildx imagetools create -t $image:latest $image@$digest' by hand, then Re-run failed jobs" >&2
    return 1
  fi
  if [[ $version == "$tag" || $(printf '%s\n' "$version" "$tag" | sort -V | tail -n 1) != "$tag" ]]; then
    echo "release.sh: $image:latest is $version, not older than $tag; left as is" >&2
    return 0
  fi
  point_tag "$image" latest "$digest"
}

# A scratch directory for registry reads, removed when the script exits.
workdir() {
  WORK=$(mktemp -d)
  trap 'rm -rf "$WORK"' EXIT
}

# Print the user-facing feat and fix subjects in RANGE, oldest first, as
# "feat|fix<TAB>description"; scopes for tests, CI, releases, builds and
# dependencies are housekeeping and left out, alone or as a comma list.
change_subjects() {
  git log --no-merges --reverse --format=%s "$1" |
    sed -nE '/^(feat|fix)\(((test|tests|ci|release|build|deps) *, *)*(test|tests|ci|release|build|deps)\)!?:/d
      s/^(feat|fix)(\([^)]*\))?!?: *(.+)$/\1	\3/p'
}

# "N noun" with an s for any N but 1.
plural() {
  if (($1 == 1)); then echo "1 $2"; else echo "$1 $2s"; fi
}

# The one-line intro for COUNTS of features and fixes; a person rewords it in the draft.
notes_intro() {
  local feats=$1 fixes=$2 first=$3 parts=()
  if [[ $first == true ]]; then
    echo "The first release of Potluck."
    return 0
  fi
  ((feats == 0)) || parts+=("adds $(plural "$feats" feature)")
  ((fixes == 0)) || parts+=("fixes $(plural "$fixes" bug)")
  case ${#parts[@]} in
    0) echo "This release has maintenance changes only." ;;
    1) echo "This release ${parts[0]}." ;;
    *) echo "This release ${parts[0]} and ${parts[1]}." ;;
  esac
}

# GitHub's list of the pull requests merged into TAG in REPO since PREV (or since
# the start, when PREV is empty), without the heading and changelog link the
# notes add themselves, and with the issues listed under a pull request that closed
# several. A failed or empty reply fails, so no draft loses its list.
generated_changes() {
  local tag=$1 repo=$2 prev=$3 body
  local args=(api "repos/$repo/releases/generate-notes" -f "tag_name=$tag")
  [[ -z $prev ]] || args+=(-f "previous_tag_name=$prev")
  if ! body=$(gh "${args[@]}" --jq .body) || [[ -z $body ]]; then
    echo "release.sh: gh api generate-notes gave no release notes for $tag in $repo" >&2
    return 1
  fi
  # Before the sed: the script reads the headings to tell New Contributors apart.
  body=$(GH_REPO=$repo "$(dirname "$0")/release-issues.sh" <<<"$body") || return 1
  printf '%s\n' "$body" |
    sed -e '/^<!-- Release notes generated /d' -e "/^## What's Changed\$/d" -e '/^\*\*Full Changelog\*\*/d' |
    awk 'NF { for (; blank > 0; blank--) print ""; print; seen = 1; next } seen { blank++ }'
}

# Print the vX.Y.Z tag before TAG, or nothing for a first release. A pre-release
# tag (v1.0.0-rc.1) is never the base of a release. Missing history fails, since
# it would make any release look like the first.
previous_tag() {
  local parent tags
  if ! git rev-parse -q --verify "$1^{commit}" >/dev/null ||
    [[ $(git rev-parse --is-shallow-repository) != false ]]; then
    echo "release.sh: finding the release before $1 needs that tag and the full history" >&2
    return 1
  fi
  parent=$(git rev-parse -q --verify "$1^") || return 0
  tags=$(git tag --list 'v*' --merged "$parent") || return 1
  grep -q '^v[^-]*$' <<<"$tags" || return 0
  git describe --tags --abbrev=0 --match 'v*' --exclude 'v*-*' "$parent"
}

# Write OUT, the change list for TAG in REPO (owner/name) that release_notes takes;
# empty when every pull request is housekeeping. A failed lookup writes nothing.
release_changes() {
  local tag=$1 repo=$2 out=$3 prev changes
  tag_version "$tag" >/dev/null || return 1
  prev=$(previous_tag "$tag") || return 1
  changes=$(generated_changes "$tag" "$repo" "$prev") || return 1
  if [[ -n $changes ]]; then printf '%s\n' "$changes"; fi >"$out"
}

# Write OUT, the draft notes for TAG in REPO (owner/name) whose image index is
# DIGEST: the intro, the change list in the file CHANGES, the image to pull, and
# the install and update notes. Runs in the repository, which needs full history
# and tags. The attestation checks are named only when ATTESTED=true.
release_notes() {
  local tag=$1 repo=$2 digest=$3 changes_file=$4 out=$5
  local prev range=$tag first=true subjects changes feats fixes
  tag_version "$tag" >/dev/null || return 1
  if [[ ! -f $changes_file ]]; then
    echo "release.sh: no change list at $changes_file" >&2
    return 1
  fi
  changes=$(<"$changes_file") || return 1
  prev=$(previous_tag "$tag") || return 1
  if [[ -n $prev ]]; then
    range=$prev..$tag
    first=false
  fi
  subjects=$(change_subjects "$range") || return 1
  feats=$(printf '%s\n' "$subjects" | grep -c '^feat	' || true)
  fixes=$(printf '%s\n' "$subjects" | grep -c '^fix	' || true)
  {
    notes_intro "$feats" "$fixes" "$first"
    echo
    echo "## What's Changed"
    echo
    if [[ -n $changes ]]; then
      printf '%s\n' "$changes"
    else
      echo "- Maintenance only."
    fi
    if [[ $first == false ]]; then
      echo
      echo "**Full Changelog**: https://github.com/$repo/compare/$prev...$tag"
    fi
    cat <<NOTES

## Downloads

| Platform | Image |
| --- | --- |
| Linux x86_64 and arm64 | \`$IMAGE:$tag\` |

Pinned: \`$IMAGE@$digest\`

The signed release manifest, \`potluck-release.json\` with its minisign signature \`potluck-release.json.sig\`, is attached below; servers verify the signature before they announce a release.

NOTES
    # latest moves only on a final vX.Y.Z, as the release workflow's tag job tags it.
    local pull="Pull with \`podman pull $IMAGE:$tag\` or \`docker pull $IMAGE:$tag\`"
    if [[ $tag == *-* ]]; then
      echo "$pull."
    else
      echo "$pull; the image is also tagged \`latest\`."
    fi
    if [[ ${ATTESTED:-} == true ]]; then
      echo "Check that this project's release workflow built it with \`gh attestation verify oci://$IMAGE:$tag --repo $repo\`."
      echo "Check the signed release manifest the same way with \`gh attestation verify potluck-release.json --repo $repo\` and \`gh attestation verify potluck-release.json.sig --repo $repo\`."
    fi
    cat <<'NOTES'

## Before you install

- Put a reverse proxy with TLS in front of the server, and set `POTLUCK_PUBLIC_URL` to the public address it serves.
- The `/data` volume holds all of the server's state; keep it on persistent storage.
- The README's run section shows how to start the container with compose or Quadlet.

## Updates

To update, pull the new tag and restart the container; Quadlet users can enable `podman auto-update` to do this for them. Back up the `/data` volume first.
NOTES
  } >"$out"
}

usage() {
  echo "usage: release.sh version TAG | check-version TAG [CARGO_TOML] | manifest TAG DIGEST OUT | push-index IMAGE TAG DIGEST... | tag-index IMAGE TAG DIGEST | changes TAG REPO OUT | notes TAG REPO DIGEST CHANGES OUT" >&2
  exit 2
}

main() {
  case ${1:-} in
    version)
      (($# == 2)) || usage
      tag_version "$2" || exit 1
      ;;
    check-version)
      (($# == 2 || $# == 3)) || usage
      check_version "$2" "${3:-$(dirname "$0")/../Cargo.toml}" || exit 1
      ;;
    manifest)
      (($# == 4)) || usage
      release_manifest "$2" "$3" "$4" || exit 1
      ;;
    push-index)
      (($# >= 4)) || usage
      workdir
      push_index "${@:2}" || exit 1
      ;;
    tag-index)
      (($# == 4)) || usage
      workdir
      tag_index "$2" "$3" "$4" || exit 1
      ;;
    changes)
      (($# == 4)) || usage
      release_changes "$2" "$3" "$4" || exit 1
      ;;
    notes)
      (($# == 6)) || usage
      release_notes "${@:2}" || exit 1
      ;;
    *) usage ;;
  esac
}

main "$@"
