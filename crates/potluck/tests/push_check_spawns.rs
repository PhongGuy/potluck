//! Whole-push bounds on the git children the push check starts.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use potluck::role::Role;
use potluck::secret_check::git::{Git, RefUpdate};
use potluck::secret_check::scan::{HookEnv, scan, scan_with};

use crate::common::APINATA_FORMAT;
use crate::common::scratch::Scratch;
use crate::test_rules::{Act, rules};

const ZERO: &str = "0000000000000000000000000000000000000000";

/// An isolated git that appends one line per spawn to `log`.
fn counting_git(s: &Scratch, log: &Path) -> Git {
    let iso = s.isolated_git();
    let script = s.script(
        "counting-git",
        &format!(
            "printf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
            log.display(),
            iso.display()
        ),
    );
    Git::new(script, Some(s.bare.clone()))
}

fn spawns(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .map(|t| t.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

/// Runs the isolated git in `cwd` with `input` on stdin; panics on failure, returns stdout.
fn git_with_input(s: &Scratch, cwd: &Path, args: &[&str], input: &[u8]) -> String {
    let mut child = Command::new(s.isolated_git())
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// Copies every work-tree branch and tag to the server under no ref, then lists them as
/// created updates in `refs` order.
fn stage_all(s: &Scratch, refs: &[String]) -> Vec<RefUpdate> {
    let work = s.work.to_str().unwrap().to_owned();
    s.bare_git(&[
        "fetch",
        "-q",
        "--no-tags",
        &work,
        "+refs/heads/*:refs/staged/heads/*",
        "+refs/tags/*:refs/staged/tags/*",
    ]);
    let staged = s.bare_git(&["for-each-ref", "--format=delete %(refname)", "refs/staged"]);
    git_with_input(
        s,
        &s.bare,
        &["update-ref", "--stdin"],
        format!("{staged}\n").as_bytes(),
    );
    refs.iter()
        .map(|name| {
            let tip = s.work_git(&["rev-parse", name]);
            RefUpdate::parse_line(format!("{ZERO} {tip} {name}").as_bytes()).unwrap()
        })
        .collect()
}

/// One new commit (README, the Apinata format file) with `annotated` annotated and `light`
/// lightweight tags and `branches` branches (main among them) on it, via one fast-import.
fn many_refs_on_one_commit(
    s: &Scratch,
    annotated: usize,
    light: usize,
    branches: usize,
) -> Vec<RefUpdate> {
    let format = String::from_utf8_lossy(APINATA_FORMAT);
    let mut stream = format!(
        "commit refs/heads/main\nmark :1\ncommitter Test <test@example.invalid> 0 +0000\ndata 2\nc\nM 644 inline README\ndata 2\nr\nM 644 inline opencollection.yml\ndata {}\n{format}\n",
        format.len()
    );
    for i in 0..annotated {
        let msg = format!("t{i}");
        stream.push_str(&format!(
            "tag a{i}\nfrom :1\ntagger Test <test@example.invalid> 0 +0000\ndata {}\n{msg}\n",
            msg.len()
        ));
    }
    git_with_input(s, &s.work, &["fast-import", "--quiet"], stream.as_bytes());
    let tip = s.work_git(&["rev-parse", "main"]);
    let mut lines = String::new();
    let mut refs = vec!["refs/heads/main".to_owned()];
    for i in 1..branches {
        lines.push_str(&format!("create refs/heads/b{i} {tip}\n"));
        refs.push(format!("refs/heads/b{i}"));
    }
    refs.extend((0..annotated).map(|i| format!("refs/tags/a{i}")));
    for i in 0..light {
        lines.push_str(&format!("create refs/tags/l{i} {tip}\n"));
        refs.push(format!("refs/tags/l{i}"));
    }
    git_with_input(s, &s.work, &["update-ref", "--stdin"], lines.as_bytes());
    stage_all(s, &refs)
}

#[test]
fn six_hundred_and_fifty_refs_on_one_commit_start_at_most_twelve_git_children() {
    let s = Scratch::new();
    let updates = many_refs_on_one_commit(&s, 300, 300, 50);
    assert_eq!(updates.len(), 650);
    let env = HookEnv::new(Some("apinata"), false, None)
        .with_role(Role::Write)
        .with_default_branch("main");
    let log = s.dir.path().join("spawns.log");
    let found = scan(&env, &updates, &counting_git(&s, &log)).unwrap();
    assert!(found.is_empty(), "{found:?}");
    let n = spawns(&log).len();
    assert!(n <= 12, "{n} spawns: {:?}", spawns(&log));
}

#[test]
fn tags_on_three_hundred_new_commits_start_at_most_two_per_ref_and_twelve() {
    let s = Scratch::new();
    let mut stream = String::new();
    for i in 1..=300 {
        let from = if i == 1 {
            String::new()
        } else {
            format!("from :{}\n", i - 1)
        };
        stream.push_str(&format!(
            "commit refs/heads/main\nmark :{i}\ncommitter Test <test@example.invalid> {i} +0000\ndata 2\nc\n{from}M 644 inline n.txt\ndata {}\n{i}\n",
            format!("{i}").len()
        ));
    }
    for i in 1..=300 {
        stream.push_str(&format!(
            "tag t{i}\nfrom :{i}\ntagger Test <test@example.invalid> 0 +0000\ndata 2\nt\n"
        ));
    }
    git_with_input(&s, &s.work, &["fast-import", "--quiet"], stream.as_bytes());
    let refs: Vec<String> = (1..=300).map(|i| format!("refs/tags/t{i}")).collect();
    let updates = stage_all(&s, &refs);
    let log = s.dir.path().join("spawns.log");
    let found = scan(
        &HookEnv::new(None, false, None),
        &updates,
        &counting_git(&s, &log),
    )
    .unwrap();
    assert!(found.is_empty(), "{found:?}");
    let n = spawns(&log).len();
    assert!(n <= 2 * 300 + 12, "{n} spawns");
}

#[test]
fn an_import_of_three_hundred_tags_on_one_commit_starts_at_most_eight_git_children() {
    let s = Scratch::new();
    let updates = many_refs_on_one_commit(&s, 300, 0, 1);
    let env = HookEnv::new(Some("apinata"), true, None);
    let log = s.dir.path().join("spawns.log");
    assert!(
        scan(&env, &updates, &counting_git(&s, &log))
            .unwrap()
            .is_empty()
    );
    let n = spawns(&log).len();
    assert!(n <= 8, "{n} spawns: {:?}", spawns(&log));
}

fn reach_calls(log: &Path) -> usize {
    spawns(log)
        .iter()
        .filter(|l| l.as_str() == "rev-list --stdin --not --all")
        .count()
}

#[test]
fn only_a_created_tag_on_a_commit_asks_which_commits_are_reachable() {
    let s = Scratch::new();
    s.write("README", b"r\n");
    let old = s.commit("old");
    s.publish("main");
    s.write("n.txt", b"n\n");
    let new = s.stage_commit("new");
    let tree = s.work_git(&["rev-parse", "HEAD^{tree}"]);
    let tree_tag = s.tag("treetag", &tree);
    s.stage("refs/tags/treetag");
    let env = HookEnv::new(Some("test"), false, None)
        .with_role(Role::Write)
        .with_default_branch("main");
    let rules = rules(Act::Plain);
    let moved = RefUpdate::parse_line(format!("{old} {new} refs/heads/main").as_bytes()).unwrap();
    let feat = RefUpdate::parse_line(format!("{ZERO} {new} refs/heads/feat").as_bytes()).unwrap();
    let on_tree =
        RefUpdate::parse_line(format!("{ZERO} {tree_tag} refs/tags/treetag").as_bytes()).unwrap();

    // Branches and a tag on a tree: only the one history walk of the new commit.
    let log = s.dir.path().join("no-tag.log");
    scan_with(
        &env,
        Some(&rules),
        &[moved, feat, on_tree],
        &counting_git(&s, &log),
    )
    .unwrap();
    assert_eq!(reach_calls(&log), 1, "{:?}", spawns(&log));

    // A created tag on a commit: its history walk plus one reachability question.
    let light = RefUpdate::parse_line(format!("{ZERO} {old} refs/tags/light").as_bytes()).unwrap();
    let log = s.dir.path().join("tag.log");
    scan_with(&env, Some(&rules), &[light], &counting_git(&s, &log)).unwrap();
    assert_eq!(reach_calls(&log), 2, "{:?}", spawns(&log));
}

#[test]
fn fifty_branches_created_beside_an_existing_main_add_one_diff_and_one_blob_read() {
    let s = Scratch::new();
    s.write("a.t", b"strict\n");
    s.commit("strict");
    s.publish("main");
    let mut updates = Vec::new();
    for i in 0..50 {
        s.write("a.t", format!("strict {i}\n").as_bytes());
        let c = s.commit(&format!("c{i}"));
        s.work_git(&["branch", &format!("b{i}")]);
        updates
            .push(RefUpdate::parse_line(format!("{ZERO} {c} refs/heads/b{i}").as_bytes()).unwrap());
    }
    s.stage("b49");
    let env = HookEnv::new(None, false, None)
        .with_role(Role::Write)
        .with_default_branch("main");
    let log = s.dir.path().join("spawns.log");
    let found = scan_with(
        &env,
        Some(&rules(Act::Relax)),
        &updates,
        &counting_git(&s, &log),
    )
    .unwrap();
    assert!(found.is_empty(), "{found:?}");
    let lines = spawns(&log);
    let batched = lines
        .iter()
        .filter(|l| l.as_str() == "diff-tree -r -z --stdin")
        .count();
    assert_eq!(batched, 1, "{lines:?}");
    let per_ref = lines
        .iter()
        .filter(|l| l.starts_with("diff-tree -r -z ") && l.as_str() != "diff-tree -r -z --stdin")
        .count();
    assert_eq!(per_ref, 0, "{lines:?}");
    // Two per ref plus six, then the batched diff, the sizes and one blob batch.
    assert!(
        lines.len() <= 2 * 50 + 9,
        "{} spawns: {lines:?}",
        lines.len()
    );
}

#[test]
fn a_push_creating_no_branch_only_a_tag_or_by_an_admin_runs_no_created_branch_diff() {
    let s = Scratch::new();
    s.write("a.t", b"strict\n");
    let old = s.commit("strict");
    s.publish("main");
    s.branch("feat");
    s.publish("feat");
    s.write("a.t", b"strict two\n");
    let new = s.commit("tighten wording");
    s.stage("feat");
    let line = |old: &str, name: &str| {
        RefUpdate::parse_line(format!("{old} {new} {name}").as_bytes()).unwrap()
    };
    let writer = HookEnv::new(None, false, None)
        .with_role(Role::Write)
        .with_default_branch("main");
    let admin = writer.clone().with_role(Role::Admin);
    let cases = [
        (
            writer,
            vec![line(&old, "refs/heads/feat"), line(ZERO, "refs/tags/v1")],
            13,
        ),
        (admin, vec![line(ZERO, "refs/heads/b1")], 7),
    ];
    // Each total equals what the check started before created branches were judged.
    for (i, (env, push, total)) in cases.into_iter().enumerate() {
        let log = s.dir.path().join(format!("case{i}.log"));
        let found = scan_with(
            &env,
            Some(&rules(Act::Relax)),
            &push,
            &counting_git(&s, &log),
        )
        .unwrap();
        assert!(found.is_empty(), "{found:?}");
        let lines = spawns(&log);
        assert!(
            !lines
                .iter()
                .any(|l| l == "diff-tree -r -z --stdin" || l.starts_with("rev-parse")),
            "{lines:?}"
        );
        assert_eq!(lines.len(), total, "{lines:?}");
    }
}
