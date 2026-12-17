#!/usr/bin/env bash
# Runs release.sh push-index and tag-index against a real registry on 127.0.0.1:5000, so the
# digest planning, the digest-only push and the tag guards are proven on real buildx output.
# Needs docker with a buildx builder that reaches localhost:5000 over plain HTTP.
set -euo pipefail

readonly REGISTRY_IMAGE=docker.io/library/registry:3.1.4@sha256:41d26afe8fcc6a4207477775043700b6a3af939268b9d5b44b8af9bd6aeef2c0
readonly REPO=localhost:5000/potluck
release=$(cd "$(dirname "$0")" && pwd)/release.sh

# push-index stamps these into the index annotations; CI sets them, a local run gets stand-ins.
export GITHUB_REPOSITORY=${GITHUB_REPOSITORY:-PhongGuy/potluck}
export GITHUB_SHA=${GITHUB_SHA:-$(git rev-parse HEAD 2>/dev/null || printf '%040d' 0)}

work=$(mktemp -d)
name=potluck-release-index-$$-$RANDOM
cleanup() {
  docker rm -f "$name" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT

fail() {
  echo "release-index-check: $*" >&2
  exit 1
}

# Build a one-file image for ARCH and push it by digest only; the marker holds the arch, so
# the two images differ. Nothing runs inside the image, so no emulation is needed.
build() {
  local arch=$1 dir=$work/$1
  mkdir -p "$dir"
  printf '%s\n' "$arch" >"$dir/marker"
  printf 'FROM scratch\nCOPY marker /marker\n' >"$dir/Containerfile"
  docker buildx build --platform "linux/$arch" --provenance=false --sbom=false \
    --metadata-file "$dir/metadata.json" -f "$dir/Containerfile" \
    -o "type=image,name=$REPO,push-by-digest=true,name-canonical=true,push=true" "$dir" >&2 || return 1
  jq -er '."containerimage.digest"' "$dir/metadata.json"
}

# The repository's tags, sorted; a repository holding only untagged manifests may answer
# NAME_UNKNOWN, which means no tags. Any other error fails.
tags() {
  curl -sS http://localhost:5000/v2/potluck/tags/list |
    jq -ce 'if .errors then (if all(.errors[]; .code == "NAME_UNKNOWN") then [] else error("\(.)") end) else ((.tags // []) | sort) end'
}

# The sha256 of the manifest bytes REF names, as the registry serves them.
digest_of() {
  local raw
  raw=$(docker buildx imagetools inspect --raw "$1" | sha256sum) || return 1
  echo "sha256:${raw:0:64}"
}

expect_tags() {
  local got
  got=$(tags) || fail "the tags list could not be read"
  [[ $got == "$1" ]] || fail "$2: tags are $got, not $1"
}

expect_digest() {
  local got
  got=$(digest_of "$1") || fail "could not read $1"
  [[ $got == "$2" ]] || fail "$3: $1 is $got, not $2"
}

# A release.sh call that must be refused; its output is kept only when it is not.
expect_refused() {
  local what=$1
  shift
  if "$release" "$@" >"$work/out" 2>&1; then
    cat "$work/out" >&2
    fail "$what was not refused"
  fi
}

docker run -d --name "$name" -p 127.0.0.1:5000:5000 "$REGISTRY_IMAGE" >/dev/null ||
  fail "the registry did not start"
for _ in $(seq 30); do
  curl -fsS http://localhost:5000/v2/ >/dev/null 2>&1 && break
  sleep 1
done
curl -fsS http://localhost:5000/v2/ >/dev/null || fail "the registry did not answer within 30 s"

amd64=$(build amd64) || fail "the amd64 build did not push"
arm64=$(build arm64) || fail "the arm64 build did not push"
[[ $amd64 != "$arm64" ]] || fail "both architectures built to $amd64"
expect_tags '[]' "a digest-only build"

index=$("$release" push-index "$REPO" v1.2.3 "$amd64" "$arm64") || fail "push-index v1.2.3 failed"
expect_tags '[]' "push-index v1.2.3"
expect_digest "$REPO@$index" "$index" "push-index v1.2.3"

"$release" tag-index "$REPO" v1.2.3 "$index" || fail "tag-index v1.2.3 failed"
expect_tags '["latest","v1.2.3"]' "tag-index v1.2.3"
expect_digest "$REPO:v1.2.3" "$index" "tag-index v1.2.3"
expect_digest "$REPO:latest" "$index" "tag-index v1.2.3"

"$release" tag-index "$REPO" v1.2.3 "$index" || fail "a repeated tag-index v1.2.3 failed"
expect_refused "a second push-index v1.2.3" push-index "$REPO" v1.2.3 "$amd64" "$arm64"

older=$("$release" push-index "$REPO" v1.2.2 "$amd64" "$arm64") || fail "push-index v1.2.2 failed"
[[ $older != "$index" ]] || fail "push-index v1.2.2 planned the v1.2.3 index"
expect_refused "tag-index v1.2.3 to another index" tag-index "$REPO" v1.2.3 "$older"
expect_digest "$REPO:v1.2.3" "$index" "a refused tag-index"

"$release" tag-index "$REPO" v1.2.2 "$older" || fail "tag-index v1.2.2 failed"
expect_tags '["latest","v1.2.2","v1.2.3"]' "tag-index v1.2.2"
expect_digest "$REPO:v1.2.2" "$older" "tag-index v1.2.2"
expect_digest "$REPO:latest" "$index" "a back-port tag-index v1.2.2"

newer=$("$release" push-index "$REPO" v1.2.4 "$amd64" "$arm64") || fail "push-index v1.2.4 failed"
"$release" tag-index "$REPO" v1.2.4 "$newer" || fail "tag-index v1.2.4 failed"
expect_tags '["latest","v1.2.2","v1.2.3","v1.2.4"]' "tag-index v1.2.4"
expect_digest "$REPO:latest" "$newer" "a newer tag-index v1.2.4"

echo "release-index-check: ok"
