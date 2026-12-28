//! The shape of release.yml that the generic workflow invariants do not pin.

use std::fs;

use crate::common::{jobs, repo_root};

const REGISTRY_IMAGE: &str = "docker.io/library/registry:3.1.4@sha256:41d26afe8fcc6a4207477775043700b6a3af939268b9d5b44b8af9bd6aeef2c0";

pub fn release() -> Vec<(String, String)> {
    jobs(&fs::read_to_string(repo_root().join(".github/workflows/release.yml")).unwrap())
}

/// The steps of `job`, each from its `- ` line up to the next step.
fn steps(job: &str) -> Vec<String> {
    let mut steps: Vec<String> = Vec::new();
    let mut in_steps = false;
    for line in job.lines() {
        if line == "    steps:" {
            in_steps = true;
            continue;
        }
        if !in_steps {
            continue;
        }
        if line.starts_with("      - ") {
            steps.push(String::new());
        }
        if let Some(step) = steps.last_mut() {
            step.push_str(line);
            step.push('\n');
        }
    }
    steps
}

/// The one step of `job` that contains `needle`.
fn step(job: &str, needle: &str) -> String {
    let mut found: Vec<String> = steps(job)
        .into_iter()
        .filter(|s| s.contains(needle))
        .collect();
    assert_eq!(found.len(), 1, "steps holding {needle:?}: {found:?}");
    found.remove(0)
}

pub fn job<'a>(jobs: &'a [(String, String)], name: &str) -> &'a str {
    &jobs
        .iter()
        .find(|(n, _)| n == name)
        .unwrap_or_else(|| panic!("no job {name}"))
        .1
}

#[test]
fn runs_on_version_tags_with_a_dry_run_dispatch() {
    let text = fs::read_to_string(repo_root().join(".github/workflows/release.yml")).unwrap();
    assert!(text.contains("tags: [\"v*\"]"), "{text}");
    assert!(text.contains("dry_run:"), "{text}");
    assert!(text.contains("cancel-in-progress: false"), "{text}");
}

#[test]
fn build_runs_natively_on_both_architectures_smokes_and_pushes_by_digest() {
    let jobs = release();
    let build = job(&jobs, "build");
    for needle in [
        "runner: ubuntu-26.04 }",
        "runner: ubuntu-26.04-arm }",
        "name=${{ steps.meta.outputs.registry }},push-by-digest=true",
        "sbom: true",
        "provenance: mode=max",
        "packages: write",
        "if-no-files-found: error",
        "docker pull --platform \"linux/$ARCH\" \"$REG@$DIGEST\"",
        "docker image inspect \"$REG@$DIGEST\"",
        "ENGINE=docker IMAGE=\"$REG@$DIGEST\" scripts/container-smoke.sh smoke",
        ".Config.Healthcheck.Test",
        ".Config.User == \"65532:65532\"",
    ] {
        assert!(build.contains(needle), "build lacks {needle:?}");
    }
}

#[test]
fn build_builds_once_and_smoke_tests_the_image_it_pushed() {
    let jobs = release();
    let build = job(&jobs, "build");
    assert_eq!(
        build.matches("docker/build-push-action@").count(),
        1,
        "build builds twice"
    );
    assert!(!build.contains("load: true"), "build loads a local copy");
    let push = step(build, "docker/build-push-action@");
    assert!(push.contains("id: push\n"), "{push}");
    assert!(!push.contains("if:"), "the build is conditional: {push}");
    let smoke = step(build, "scripts/container-smoke.sh smoke");
    for needle in [
        "DIGEST: ${{ steps.push.outputs.digest }}",
        "REG: ${{ steps.meta.outputs.registry }}",
        "ARCH: ${{ matrix.arch }}",
    ] {
        assert!(
            smoke.contains(needle),
            "the smoke step lacks {needle:?}: {smoke}"
        );
    }
    assert!(
        !smoke.contains("if:"),
        "the smoke test is conditional: {smoke}"
    );
    let run = &smoke[smoke.find("run: |").expect("no run block")..];
    assert!(
        !run.contains("${{"),
        "the smoke step interpolates an expression: {run}"
    );
    assert!(run.find("docker pull").unwrap() < run.find("container-smoke.sh").unwrap());
    assert!(build.find("id: push").unwrap() < build.find("container-smoke.sh smoke").unwrap());
    assert!(step(build, "actions/upload-artifact@").contains("if: env.PUBLISH == 'true'"));
}

#[test]
fn a_dry_run_pushes_to_a_pinned_registry_on_the_runner() {
    let jobs = release();
    let build = job(&jobs, "build");
    let meta = step(build, "id: meta");
    for needle in [
        "if [[ $PUBLISH == true ]]; then reg=$IMAGE; else reg=localhost:5000/potluck; fi",
        "echo \"registry=$reg\" >> \"$GITHUB_OUTPUT\"",
    ] {
        assert!(meta.contains(needle), "meta lacks {needle:?}: {meta}");
    }
    let registry = step(build, REGISTRY_IMAGE);
    assert!(registry.contains("if: env.PUBLISH != 'true'"), "{registry}");
    assert!(registry.contains("-p 127.0.0.1:5000:5000"), "{registry}");
    assert!(
        registry.contains("curl -fsS http://localhost:5000/v2/"),
        "no wait for the registry: {registry}"
    );
    let buildx = step(build, "docker/setup-buildx-action@");
    for needle in [
        "version: v0.39.1",
        "cache-binary: false",
        "driver-opts: |\n",
        "            network=host\n",
        "            image=moby/buildkit:v0.35.2@sha256:",
        "[registry.\"localhost:5000\"]",
        "http = true",
    ] {
        assert!(
            buildx.contains(needle),
            "setup-buildx lacks {needle:?}: {buildx}"
        );
    }
    assert!(step(build, "docker/login-action@").contains("if: env.PUBLISH == 'true'"));
    assert!(build.find(REGISTRY_IMAGE).unwrap() < build.find("id: push").unwrap());
}

#[test]
fn merge_pushes_the_index_by_digest_only_through_the_script() {
    let jobs = release();
    let merge = job(&jobs, "merge");
    for needle in [
        "persist-credentials: false",
        "packages: write",
        "version: v0.39.1",
        "set -euo pipefail",
        "digest=$(scripts/release.sh push-index \"$IMAGE\" \"$REF_NAME\" \"${sources[@]}\")",
        "[[ $digest =~ ^sha256:[0-9a-f]{64}$ ]]",
        "echo \"digest=$digest\" >> \"$GITHUB_OUTPUT\"",
        "digest: ${{ steps.index.outputs.digest }}",
    ] {
        assert!(merge.contains(needle), "merge lacks {needle:?}");
    }
    for forbidden in [
        ":latest",
        "$IMAGE:$REF_NAME",
        "tags=(",
        "imagetools create",
        "Healthcheck",
    ] {
        assert!(
            !merge.contains(forbidden),
            "merge tags or checks after pushing: {forbidden:?}"
        );
    }
}

#[test]
fn the_seven_jobs_run_in_order_and_sign_is_the_release_job() {
    let jobs = release();
    let names: Vec<&str> = jobs.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        [
            "notes", "build", "merge", "manifest", "sign", "tag", "draft"
        ]
    );
    let sign = job(&jobs, "sign");
    for needle in [
        "needs: [merge, manifest, notes]",
        "if: ${{ startsWith(github.ref, 'refs/tags/v') && !inputs.dry_run }}",
        "environment: release",
        "id-token: write",
        "attestations: write",
        "artifact-metadata: write",
        "packages: write",
        "subject-name: ${{ env.IMAGE }}",
        "subject-digest: ${{ needs.merge.outputs.digest }}",
        "actions/attest@1e69f48acb82d1966a394da916b4c1698aa569d6 # v4.2.2",
        "minisign=0.12-1build1",
        "name: manifest-unsigned",
        "name: manifest-signed",
    ] {
        assert!(sign.contains(needle), "sign lacks {needle:?}");
    }
    for forbidden in ["actions/checkout", "scripts/"] {
        assert!(!sign.contains(forbidden), "sign runs {forbidden:?}");
    }
    assert_eq!(
        jobs.iter()
            .filter(|(_, b)| b.contains("environment: release"))
            .count(),
        1
    );
}

#[test]
fn tag_runs_after_sign_with_only_the_package_token() {
    let jobs = release();
    let tag = job(&jobs, "tag");
    for needle in [
        "needs: [merge, sign]",
        "if: ${{ startsWith(github.ref, 'refs/tags/v') && !inputs.dry_run }}",
        "persist-credentials: false",
        "version: v0.39.1",
        "password: ${{ secrets.GITHUB_TOKEN }}",
        "REF_NAME: ${{ github.ref_name }}",
        "DIGEST: ${{ needs.merge.outputs.digest }}",
        "scripts/release.sh tag-index \"$IMAGE\" \"$REF_NAME\" \"$DIGEST\"",
    ] {
        assert!(tag.contains(needle), "tag lacks {needle:?}");
    }
    let permissions: Vec<&str> = tag
        .lines()
        .skip_while(|l| *l != "    permissions:")
        .skip(1)
        .take_while(|l| l.starts_with("      "))
        .map(|l| l.split('#').next().unwrap().trim())
        .collect();
    assert_eq!(permissions, ["contents: read", "packages: write"]);
    for forbidden in [
        "environment:",
        "id-token",
        "CARGO_PACKAGER_SIGN",
        "always()",
    ] {
        assert!(!tag.contains(forbidden), "tag has {forbidden:?}");
    }
    assert!(
        tag.lines()
            .filter(|l| l.contains("secrets."))
            .all(|l| l.contains("secrets.GITHUB_TOKEN")),
        "tag reads a secret beyond the job token"
    );
    let tagging = step(tag, "tag-index");
    let run = &tagging[tagging.find("run: ").expect("no run")..];
    assert!(
        !run.contains("${{"),
        "the tag step interpolates an expression: {run}"
    );
}

#[test]
fn notes_looks_the_changes_up_before_signing_with_only_the_tokens_it_needs() {
    let jobs = release();
    let notes = job(&jobs, "notes");
    for needle in [
        "if: ${{ startsWith(github.ref, 'refs/tags/v') && !inputs.dry_run }}",
        "fetch-depth: 0",
        "persist-credentials: false",
    ] {
        assert!(notes.contains(needle), "notes lacks {needle:?}");
    }
    // Waiting on nothing, a failed lookup shows before the images finish building.
    for forbidden in ["needs:", "environment:", "secrets.", "always()"] {
        assert!(!notes.contains(forbidden), "notes has {forbidden:?}");
    }
    let permissions: Vec<&str> = notes
        .lines()
        .skip_while(|l| *l != "    permissions:")
        .skip(1)
        .take_while(|l| l.starts_with("      "))
        .map(|l| l.split('#').next().unwrap().trim())
        .collect();
    assert_eq!(
        permissions,
        ["contents: write", "issues: read", "pull-requests: read"]
    );
    let lookup = step(notes, "scripts/release.sh changes");
    assert!(lookup.contains("GH_TOKEN: ${{ github.token }}"), "{lookup}");
    assert_eq!(notes.matches("GH_TOKEN").count(), 1, "{notes}");
    let run = &lookup[lookup.find("run: ").expect("no run")..];
    assert!(!run.contains("${{"), "{run}");
    // Strangers name issues, and a `::` line on stdout would be a workflow command.
    let summary = step(notes, "GITHUB_STEP_SUMMARY");
    assert!(
        summary.contains("cat \"$RUNNER_TEMP/changes.md\" >> \"$GITHUB_STEP_SUMMARY\""),
        "{summary}"
    );
    // Outlives both one-day manifest artifacts, so a late approval still finds it.
    let upload = step(notes, "name: release-changes");
    for needle in [
        "path: ${{ runner.temp }}/changes.md\n",
        "if-no-files-found: error",
        "retention-days: 3\n",
    ] {
        assert!(upload.contains(needle), "{upload}");
    }
}

#[test]
fn draft_writes_notes_with_the_script_attaches_the_signed_manifest_and_only_drafts() {
    let jobs = release();
    let draft = job(&jobs, "draft");
    for needle in [
        "needs: [merge, notes, sign, tag]",
        "name: release-changes",
        "if: ${{ startsWith(github.ref, 'refs/tags/v') && !inputs.dry_run }}",
        "ATTESTED: ${{ needs.sign.outputs.attested }}",
        "fetch-depth: 0",
        "[[ $DIGEST =~ ^sha256:[0-9a-f]{64}$ ]]",
        "scripts/release.sh notes \"$REF_NAME\" \"$GITHUB_REPOSITORY\" \"$DIGEST\" \"$RUNNER_TEMP/release/changes.md\" release-notes.md",
        "--draft --verify-tag",
        "contents: write",
        "name: manifest-signed",
        "jq -e --arg v \"$version\" --arg d \"$DIGEST\" '.version == $v and .digest == $d' \"$RUNNER_TEMP/release/potluck-release.json\"",
        "\"$RUNNER_TEMP/release/potluck-release.json\" \"$RUNNER_TEMP/release/potluck-release.json.sig\"",
    ] {
        assert!(draft.contains(needle), "draft lacks {needle:?}");
    }
    let download = step(draft, "name: release-changes");
    assert!(
        download.contains("path: ${{ runner.temp }}/release\n"),
        "{download}"
    );
    // Without always(), a failed or skipped sign leaves no draft behind it.
    assert!(
        !draft.contains("always()"),
        "draft runs after a failed sign"
    );
}

#[test]
fn draft_marks_a_pre_release_tag_as_a_prerelease() {
    let jobs = release();
    let draft = job(&jobs, "draft");
    for needle in [
        "flags=(--draft --verify-tag)",
        "if [[ $REF_NAME == *-* ]]; then flags+=(--prerelease); fi",
        "\"${flags[@]}\"",
    ] {
        assert!(draft.contains(needle), "draft lacks {needle:?}");
    }
}

#[test]
fn build_refuses_a_bad_tag_before_it_logs_in_or_pushes() {
    let jobs = release();
    let build = job(&jobs, "build");
    let check =
        "if [[ $PUBLISH == true ]]; then scripts/release.sh version \"$REF_NAME\" > /dev/null; fi";
    let at = build
        .find(check)
        .unwrap_or_else(|| panic!("build lacks {check:?}"));
    for later in ["docker/login-action", "push-by-digest=true"] {
        assert!(
            at < build.find(later).unwrap(),
            "the tag check comes after {later}"
        );
    }
}

#[test]
fn build_checks_the_tag_against_the_workspace_version_before_it_logs_in_or_pushes() {
    let jobs = release();
    let build = job(&jobs, "build");
    let check =
        "if [[ $PUBLISH == true ]]; then scripts/release.sh check-version \"$REF_NAME\"; fi";
    let at = build
        .find(check)
        .unwrap_or_else(|| panic!("build lacks {check:?}"));
    for later in ["docker/login-action", "push-by-digest=true"] {
        assert!(
            at < build.find(later).unwrap(),
            "the version check comes after {later}"
        );
    }
}

#[test]
fn manifest_writes_the_unsigned_file_from_the_merged_digest() {
    let jobs = release();
    let manifest = job(&jobs, "manifest");
    for needle in [
        "needs: merge",
        "if: ${{ startsWith(github.ref, 'refs/tags/v') && !inputs.dry_run }}",
        "persist-credentials: false",
        "DIGEST: ${{ needs.merge.outputs.digest }}",
        "scripts/release.sh manifest \"$REF_NAME\" \"$DIGEST\" \"$RUNNER_TEMP/release/potluck-release.json\"",
        "name: manifest-unsigned",
        "if-no-files-found: error",
    ] {
        assert!(manifest.contains(needle), "manifest lacks {needle:?}");
    }
    // Line-shaped: the next job's leading comment is part of this body.
    for forbidden in ["environment:", "permissions:"] {
        assert!(
            !manifest
                .lines()
                .any(|l| l.trim_start().starts_with(forbidden)),
            "manifest declares {forbidden:?}"
        );
    }
    assert!(!manifest.contains("secrets."), "manifest reads a secret");
}

#[test]
fn sign_reads_contents_and_buildx_downloads_no_cached_binary() {
    let jobs = release();
    assert!(
        job(&jobs, "sign").contains("contents: read"),
        "sign lacks contents: read"
    );
    let text = fs::read_to_string(repo_root().join(".github/workflows/release.yml")).unwrap();
    assert_eq!(
        text.matches("docker/setup-buildx-action@").count(),
        text.matches("cache-binary: false").count(),
        "every setup-buildx sets cache-binary: false"
    );
}

#[test]
fn sign_attests_only_a_public_repository_but_always_signs() {
    let jobs = release();
    let sign = job(&jobs, "sign");
    let public = "if: ${{ !github.event.repository.private }}";
    assert!(
        !sign
            .lines()
            .any(|l| l.starts_with("    if:") && l.contains("private")),
        "a private repository would skip signing"
    );
    for uses in ["docker/login-action@", "subject-digest:", "subject-path:"] {
        assert!(
            step(sign, uses).contains(public),
            "{uses} runs in a private repository"
        );
    }
    for unconditional in [
        "minisign=0.12-1build1",
        "minisign -S",
        "name: manifest-signed",
    ] {
        assert!(
            !step(sign, unconditional).contains("if:"),
            "{unconditional} is conditional"
        );
    }
    assert!(step(sign, "subject-digest:").contains("id: attest\n"));
    assert!(sign.contains(
        "attested: ${{ steps.attest.outcome == 'success' && steps.attest-files.outcome == 'success' }}"
    ));
}

#[test]
fn sign_attests_the_signed_manifest_files_in_a_public_repository() {
    let jobs = release();
    let sign = job(&jobs, "sign");
    let files = step(sign, "id: attest-files");
    for needle in [
        "if: ${{ !github.event.repository.private }}",
        "actions/attest@1e69f48acb82d1966a394da916b4c1698aa569d6 # v4.2.2",
        "subject-path: |\n",
        "            ${{ runner.temp }}/release/potluck-release.json\n",
        "            ${{ runner.temp }}/release/potluck-release.json.sig\n",
    ] {
        assert!(
            files.contains(needle),
            "the file attestation lacks {needle:?}: {files}"
        );
    }
    // Only after the .sig exists, so the attestation covers what the draft attaches.
    let signed = sign
        .find("base64 -w0 potluck-release.json.minisig")
        .unwrap();
    assert!(
        signed < sign.find("id: attest-files").unwrap(),
        "attests before signing"
    );
    assert_eq!(sign.matches("actions/attest@").count(), 2);
}

#[test]
fn the_signing_secrets_reach_minisign_only_through_env_and_pipes() {
    let text = fs::read_to_string(repo_root().join(".github/workflows/release.yml")).unwrap();
    let secrets: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("secrets.") && !l.contains("secrets.GITHUB_TOKEN"))
        .map(str::trim)
        .collect();
    assert_eq!(
        secrets,
        [
            "CARGO_PACKAGER_SIGN_PRIVATE_KEY: ${{ secrets.CARGO_PACKAGER_SIGN_PRIVATE_KEY }}",
            "CARGO_PACKAGER_SIGN_PRIVATE_KEY_PASSWORD: ${{ secrets.CARGO_PACKAGER_SIGN_PRIVATE_KEY_PASSWORD }}",
        ]
    );
    let jobs = release();
    for (name, body) in &jobs {
        assert!(
            name == "sign" || !body.contains("CARGO_PACKAGER_SIGN"),
            "job {name} sees the signing key"
        );
    }
    let signing = step(job(&jobs, "sign"), "minisign -S");
    assert!(
        signing.contains("CARGO_PACKAGER_SIGN_PRIVATE_KEY: ${{"),
        "{signing}"
    );
    let run = &signing[signing.find("run: |").expect("no run block")..];
    assert!(
        !run.contains("${{"),
        "the signing script interpolates an expression: {run}"
    );
    for needle in [
        "shell: bash",
        "printf '%s\\n' \"$CARGO_PACKAGER_SIGN_PRIVATE_KEY_PASSWORD\" |",
        "minisign -S -s <(printf '%s' \"$CARGO_PACKAGER_SIGN_PRIVATE_KEY\" | base64 -d)",
        "-m potluck-release.json -x potluck-release.json.minisig",
        "base64 -w0 potluck-release.json.minisig > potluck-release.json.sig",
    ] {
        assert!(
            signing.contains(needle),
            "the signing step lacks {needle:?}"
        );
    }
    // Each secret is read once, by a builtin, so neither reaches argv, a file or the log.
    assert_eq!(
        run.matches("$CARGO_PACKAGER_SIGN_PRIVATE_KEY_PASSWORD")
            .count(),
        1
    );
    assert_eq!(
        run.matches("\"$CARGO_PACKAGER_SIGN_PRIVATE_KEY\"").count(),
        1
    );
}

#[test]
fn sign_checks_the_manifest_names_this_tag_and_digest_before_signing() {
    let jobs = release();
    let sign = job(&jobs, "sign");
    let check = step(
        sign,
        "'.version == $v and .digest == $d' potluck-release.json",
    );
    for needle in [
        "REF_NAME: ${{ github.ref_name }}",
        "DIGEST: ${{ needs.merge.outputs.digest }}",
        "jq -e --arg v \"${REF_NAME#v}\" --arg d \"$DIGEST\"",
    ] {
        assert!(
            check.contains(needle),
            "the check lacks {needle:?}: {check}"
        );
    }
    assert!(!check.contains("if:"), "the check is conditional: {check}");
    assert!(
        !check.contains("CARGO_PACKAGER_SIGN"),
        "the check sees the key"
    );
    let run = &check[check.find("run: |").expect("no run block")..];
    assert!(
        !run.contains("${{"),
        "the check interpolates an expression: {run}"
    );
    let at = sign.find("'.version == $v and .digest == $d'").unwrap();
    assert!(
        at < sign.find("minisign -S").unwrap(),
        "the check comes after signing"
    );
}

#[test]
fn the_manifest_artifacts_expire_after_a_day() {
    let jobs = release();
    for (name, artifact) in [
        ("manifest", "name: manifest-unsigned"),
        ("sign", "name: manifest-signed"),
    ] {
        let upload = step(job(&jobs, name), artifact);
        assert!(upload.contains("actions/upload-artifact@"), "{upload}");
        assert!(upload.contains("retention-days: 1\n"), "{name}: {upload}");
    }
}

#[test]
fn the_dry_run_input_says_it_publishes_nothing() {
    let text = fs::read_to_string(repo_root().join(".github/workflows/release.yml")).unwrap();
    assert!(
        text.contains("description: Build, push to a registry on the runner and smoke-test only; publish, sign, attest and draft nothing\n"),
        "{text}"
    );
}

#[test]
fn the_readme_and_the_workflow_say_when_tags_appear_and_how_to_resume() {
    let readme = fs::read_to_string(repo_root().join("README.md")).unwrap();
    assert!(
        readme.contains("Tags appear only after a release is approved and signed"),
        "README does not say when tags appear"
    );
    let text = fs::read_to_string(repo_root().join(".github/workflows/release.yml")).unwrap();
    let header: String = text
        .lines()
        .take_while(|l| l.starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    for needle in ["Re-run failed jobs", "never Re-run all jobs"] {
        assert!(
            header.contains(needle),
            "release.yml header lacks {needle:?}: {header}"
        );
    }
}
