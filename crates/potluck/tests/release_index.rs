//! `scripts/release.sh push-index` and `tag-index` against a stub `docker` that keeps a
//! registry of index blobs and tags in a scratch directory.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use crate::common::{repo_root, write_script};

const IMAGE: &str = "ghcr.io/phongguy/potluck";
const AMD64: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const ARM64: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";

/// Stands in for `docker buildx imagetools`: create builds an index from its annotations and
/// sources (a lone unannotated source keeps its bytes), stores it under its sha256 and points
/// each `-t name:tag` at it; `inspect --raw` prints the bytes back without a newline.
const STUB: &str = r#"#!/usr/bin/env bash
set -euo pipefail
reg=$STUB_REGISTRY
printf '%s\n' "$*" >> "$reg/calls"
[[ ${1:-} == buildx && ${2:-} == imagetools ]] || { echo "stub: unexpected docker $*" >&2; exit 99; }
case ${3:-} in
  inspect)
    [[ ${4:-} == --raw ]] || { echo "stub: inspect without --raw" >&2; exit 99; }
    ref=$5
    if [[ -n ${STUB_INSPECT_FAIL:-} ]]; then echo "ERROR: dial tcp: connection refused" >&2; exit 1; fi
    if [[ -n ${STUB_INSPECT_OTHER_NOT_FOUND:-} ]]; then echo "ERROR: blob sha256:abc: not found" >&2; exit 1; fi
    if [[ $ref == *@sha256:* ]]; then
      hex=${ref##*@sha256:}
    else
      tag=${ref##*:}
      [[ -f $reg/tags/$tag ]] || { echo "ERROR: $ref: not found" >&2; exit 1; }
      hex=$(<"$reg/tags/$tag")
    fi
    [[ -f $reg/blobs/$hex ]] || { echo "ERROR: $ref: not found" >&2; exit 1; }
    cat "$reg/blobs/$hex"
    ;;
  create)
    shift 3
    dry=false targets=() anns=() sources=()
    while (($#)); do
      case $1 in
        --dry-run) dry=true; shift ;;
        -t) targets+=("$2"); shift 2 ;;
        --annotation) anns+=("$2"); shift 2 ;;
        -*) echo "stub: unknown flag $1" >&2; exit 99 ;;
        *) sources+=("$1"); shift ;;
      esac
    done
    if ((${#sources[@]} == 1 && ${#anns[@]} == 0)); then
      hex=${sources[0]##*@sha256:}
      [[ -f $reg/blobs/$hex ]] || { echo "ERROR: ${sources[0]}: not found" >&2; exit 1; }
      bytes=$(<"$reg/blobs/$hex")
    else
      ann='{}'
      for a in "${anns[@]}"; do
        kv=${a#index:}
        ann=$(jq -c --arg k "${kv%%=*}" --arg v "${kv#*=}" '. + {($k): $v}' <<< "$ann")
      done
      if [[ $dry == false && -n ${STUB_DRIFT:-} ]]; then ann=$(jq -c '. + {drift: "1"}' <<< "$ann"); fi
      bytes=$(printf '%s\n' "${sources[@]}" | jq -cRn --argjson a "$ann" \
        '{schemaVersion: 2, mediaType: "application/vnd.oci.image.index.v1+json", manifests: [inputs], annotations: $a}')
    fi
    if [[ $dry == true ]]; then printf '%s\n' "$bytes"; exit 0; fi
    ((${#targets[@]})) || { echo "stub: push with no -t" >&2; exit 99; }
    hex=$(printf '%s' "$bytes" | sha256sum | cut -c1-64)
    printf '%s' "$bytes" > "$reg/blobs/$hex"
    for t in "${targets[@]}"; do
      [[ $t == *@sha256:* ]] || printf '%s' "$hex" > "$reg/tags/${t##*:}"
    done
    ;;
  *) echo "stub: unexpected imagetools ${3:-}" >&2; exit 99 ;;
esac
"#;

struct Registry {
    dir: tempfile::TempDir,
}

impl Registry {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["bin", "reg/blobs", "reg/tags"] {
            fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        fs::write(dir.path().join("reg/calls"), "").unwrap();
        write_script(&dir.path().join("bin/docker"), STUB);
        Registry { dir }
    }

    fn reg(&self) -> PathBuf {
        self.dir.path().join("reg")
    }

    /// `release.sh args` with the stub first on PATH and `env` on top.
    fn release(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let path = format!(
            "{}:{}",
            self.dir.path().join("bin").display(),
            std::env::var("PATH").unwrap()
        );
        let mut cmd = Command::new(repo_root().join("scripts/release.sh"));
        cmd.args(args)
            .env("PATH", path)
            .env("STUB_REGISTRY", self.reg())
            .env("GITHUB_REPOSITORY", "PhongGuy/potluck")
            .env("GITHUB_SHA", "0123abc")
            .env_remove("STUB_DRIFT")
            .env_remove("STUB_INSPECT_FAIL")
            .env_remove("STUB_INSPECT_OTHER_NOT_FOUND");
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }

    /// An index an earlier release left at `tag`, written through the stub; returns its digest.
    fn seed(&self, tag: &str, version: Option<&str>) -> String {
        let mut args = vec![
            "buildx".to_string(),
            "imagetools".into(),
            "create".into(),
            "-t".into(),
            format!("{IMAGE}:{tag}"),
            "--annotation".into(),
            format!("index:seed={tag}"),
        ];
        if let Some(v) = version {
            args.push("--annotation".into());
            args.push(format!("index:org.opencontainers.image.version={v}"));
        }
        args.push(format!("{IMAGE}@{AMD64}"));
        let out = Command::new(self.dir.path().join("bin/docker"))
            .args(&args)
            .env("STUB_REGISTRY", self.reg())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        self.tag(tag).unwrap()
    }

    /// `push-index` of the two architecture digests as `tag`; returns the printed digest.
    fn push(&self, tag: &str) -> String {
        let out = self.release(&["push-index", IMAGE, tag, AMD64, ARM64], &[]);
        assert!(
            out.status.success(),
            "push-index {tag}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .unwrap()
            .trim_end()
            .to_string()
    }

    fn tag(&self, tag: &str) -> Option<String> {
        fs::read_to_string(self.reg().join("tags").join(tag))
            .ok()
            .map(|hex| format!("sha256:{hex}"))
    }

    fn tags(&self) -> Vec<String> {
        let mut tags: Vec<String> = fs::read_dir(self.reg().join("tags"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        tags.sort();
        tags
    }

    fn blob(&self, digest: &str) -> PathBuf {
        self.reg()
            .join("blobs")
            .join(digest.trim_start_matches("sha256:"))
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.reg().join("calls")).unwrap()
    }

    fn clear_calls(&self) {
        fs::write(self.reg().join("calls"), "").unwrap();
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn push_index_pushes_the_annotated_index_by_digest_only_and_prints_its_digest() {
    let r = Registry::new();
    let digest = r.push("v1.2.3");
    assert!(
        digest.starts_with("sha256:") && digest.len() == 71,
        "{digest:?}"
    );
    let sum = Command::new("sha256sum")
        .arg(r.blob(&digest))
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&sum.stdout)[..64], digest[7..]);
    assert!(r.tags().is_empty(), "push-index tagged {:?}", r.tags());
    let index: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(r.blob(&digest)).unwrap()).unwrap();
    let ann = &index["annotations"];
    assert_eq!(ann["org.opencontainers.image.version"], "v1.2.3");
    assert_eq!(ann["org.opencontainers.image.revision"], "0123abc");
    assert_eq!(
        ann["org.opencontainers.image.source"],
        "https://github.com/PhongGuy/potluck"
    );
    assert_eq!(
        ann["org.opencontainers.image.licenses"],
        "MIT OR Apache-2.0"
    );
    assert_eq!(
        index["manifests"],
        serde_json::json!([format!("{IMAGE}@{AMD64}"), format!("{IMAGE}@{ARM64}")])
    );
    let calls = r.calls();
    let pushes: Vec<&str> = calls
        .lines()
        .filter(|l| l.contains(" create ") && !l.contains("--dry-run"))
        .collect();
    assert_eq!(pushes.len(), 1, "{calls}");
    assert!(
        pushes[0].contains(&format!("-t {IMAGE}@{digest} ")),
        "{}",
        pushes[0]
    );
}

#[test]
fn push_index_refuses_a_version_that_is_already_tagged() {
    let r = Registry::new();
    let before = r.seed("v1.2.3", Some("v1.2.3"));
    r.clear_calls();
    let out = r.release(&["push-index", IMAGE, "v1.2.3", AMD64, ARM64], &[]);
    assert!(!out.status.success(), "pushed over an existing tag");
    assert!(stderr(&out).contains("already exists"), "{}", stderr(&out));
    assert!(out.stdout.is_empty());
    assert!(!r.calls().contains(" create "), "{}", r.calls());
    assert_eq!(r.tag("v1.2.3"), Some(before));
}

#[test]
fn push_index_fails_closed_when_the_pushed_index_is_not_the_planned_one() {
    let r = Registry::new();
    let out = r.release(
        &["push-index", IMAGE, "v1.2.3", AMD64, ARM64],
        &[("STUB_DRIFT", "1")],
    );
    assert!(!out.status.success(), "accepted an index it did not plan");
    assert!(
        out.stdout.is_empty(),
        "printed {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        r.calls()
            .lines()
            .any(|l| l.contains(" create -t ") && !l.contains("--dry-run")),
        "never pushed: {}",
        r.calls()
    );
    assert!(
        stderr(&out).contains("differs from the planned"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn push_index_refuses_a_bad_tag_a_bad_digest_or_no_digest() {
    let r = Registry::new();
    for args in [
        vec!["push-index", IMAGE, "1.2.3", AMD64, ARM64],
        vec!["push-index", IMAGE, "v1.2.3", "sha256:xyz", ARM64],
    ] {
        let out = r.release(&args, &[]);
        assert!(!out.status.success(), "{args:?} succeeded");
        assert!(
            stderr(&out).contains("is not a"),
            "{args:?}: {}",
            stderr(&out)
        );
    }
    assert!(
        !r.release(&["push-index", IMAGE, "v1.2.3"], &[])
            .status
            .success()
    );
    assert!(r.calls().is_empty(), "{}", r.calls());
}

#[test]
fn tag_index_tags_the_version_and_latest_on_the_first_final_release() {
    let r = Registry::new();
    let digest = r.push("v1.2.3");
    let out = r.release(&["tag-index", IMAGE, "v1.2.3", &digest], &[]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(r.tags(), ["latest", "v1.2.3"]);
    assert_eq!(r.tag("v1.2.3").as_deref(), Some(digest.as_str()));
    assert_eq!(r.tag("latest").as_deref(), Some(digest.as_str()));
}

#[test]
fn tag_index_again_is_a_no_op_when_the_tags_already_name_the_digest() {
    let r = Registry::new();
    let digest = r.push("v1.2.3");
    assert!(
        r.release(&["tag-index", IMAGE, "v1.2.3", &digest], &[])
            .status
            .success()
    );
    r.clear_calls();
    let out = r.release(&["tag-index", IMAGE, "v1.2.3", &digest], &[]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!r.calls().contains(" create "), "re-tagged: {}", r.calls());
    assert_eq!(r.tag("v1.2.3").as_deref(), Some(digest.as_str()));
}

#[test]
fn tag_index_refuses_a_version_tag_that_names_another_digest() {
    let r = Registry::new();
    let other = r.seed("v1.2.3", Some("v1.2.3"));
    let digest = r.push("v1.2.4");
    let out = r.release(&["tag-index", IMAGE, "v1.2.3", &digest], &[]);
    assert!(!out.status.success(), "moved a version tag");
    assert_eq!(r.tag("v1.2.3"), Some(other));
    assert_eq!(r.tag("latest"), None);
}

#[test]
fn tag_index_moves_latest_only_to_a_newer_final_release() {
    let r = Registry::new();
    let current = r.seed("latest", Some("v1.9.0"));
    for tag in ["v1.8.5", "v1.10.0-rc.1", "v1.9.0"] {
        let digest = r.push(tag);
        let out = r.release(&["tag-index", IMAGE, tag, &digest], &[]);
        assert!(out.status.success(), "{tag}: {}", stderr(&out));
        assert_eq!(r.tag(tag).as_deref(), Some(digest.as_str()), "{tag}");
        assert_eq!(
            r.tag("latest").as_deref(),
            Some(current.as_str()),
            "{tag} moved latest"
        );
    }
    // 1.10.0 is newer than 1.9.0 as a version, though not as text.
    let newer = r.push("v1.10.0");
    let out = r.release(&["tag-index", IMAGE, "v1.10.0", &newer], &[]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(r.tag("latest").as_deref(), Some(newer.as_str()));
}

#[test]
fn tag_index_leaves_a_latest_without_a_version_and_fails() {
    let r = Registry::new();
    let current = r.seed("latest", None);
    let digest = r.push("v2.0.0");
    let out = r.release(&["tag-index", IMAGE, "v2.0.0", &digest], &[]);
    assert!(
        !out.status.success(),
        "moved latest past an index of unknown version"
    );
    assert_eq!(r.tag("v2.0.0").as_deref(), Some(digest.as_str()));
    assert_eq!(r.tag("latest"), Some(current));
}

#[test]
fn tag_index_treats_a_registry_error_as_a_failure_not_a_missing_tag() {
    let r = Registry::new();
    let digest = r.push("v1.2.3");
    r.clear_calls();
    let fail = [("STUB_INSPECT_FAIL", "1")];
    assert!(
        !r.release(&["tag-index", IMAGE, "v1.2.3", &digest], &fail)
            .status
            .success()
    );
    assert!(
        !r.release(&["push-index", IMAGE, "v1.2.4", AMD64, ARM64], &fail)
            .status
            .success()
    );
    assert!(!r.calls().contains(" create "), "{}", r.calls());
    assert!(r.tags().is_empty(), "{:?}", r.tags());
}

#[test]
fn tag_index_treats_not_found_about_another_object_as_a_failure() {
    let r = Registry::new();
    let digest = r.push("v1.2.3");
    r.clear_calls();
    let other = [("STUB_INSPECT_OTHER_NOT_FOUND", "1")];
    assert!(
        !r.release(&["tag-index", IMAGE, "v1.2.3", &digest], &other)
            .status
            .success()
    );
    assert!(
        !r.release(&["push-index", IMAGE, "v1.2.4", AMD64, ARM64], &other)
            .status
            .success()
    );
    assert!(!r.calls().contains(" create "), "{}", r.calls());
    assert!(r.tags().is_empty(), "{:?}", r.tags());
}

#[test]
fn tag_index_refuses_a_bad_tag_or_digest() {
    let r = Registry::new();
    for args in [
        vec!["tag-index", IMAGE, "1.2.3", AMD64],
        vec!["tag-index", IMAGE, "v1.2.3", "sha256:xyz"],
    ] {
        let out = r.release(&args, &[]);
        assert!(!out.status.success(), "{args:?} succeeded");
        assert!(
            stderr(&out).contains("is not a"),
            "{args:?}: {}",
            stderr(&out)
        );
    }
    assert!(
        !r.release(&["tag-index", IMAGE, "v1.2.3"], &[])
            .status
            .success()
    );
    assert!(r.calls().is_empty(), "{}", r.calls());
}
