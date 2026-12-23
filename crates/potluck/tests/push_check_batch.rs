//! The batched git questions of the push check: each answers like its per-call form, in one
//! git child per push.

use std::path::Path;

use potluck::secret_check::git::{Git, GitCmdError, RefUpdate, Sha};
use potluck::secret_check::scan::{HookEnv, scan};

use crate::common::scratch::Scratch;

const ZERO: &str = "0000000000000000000000000000000000000000";

fn sha(hex: &str) -> Sha {
    Sha::parse(hex).unwrap()
}

fn git_for(s: &Scratch) -> Git {
    Git::new(s.isolated_git(), Some(s.bare.clone()))
}

fn created(tip: &str, name: &str) -> RefUpdate {
    RefUpdate::parse_line(format!("{ZERO} {tip} {name}").as_bytes()).unwrap()
}

/// An isolated git that appends one line per spawn to `log`: its arguments, space-joined.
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

fn count(log: &Path, line: &str) -> usize {
    spawns(log).iter().filter(|l| l.as_str() == line).count()
}

#[test]
fn peel_each_answers_each_name_like_peel_in_one_call() {
    let s = Scratch::new();
    s.write("a.txt", b"a\n");
    let commit = s.commit("c");
    let tag = s.tag("t", &commit);
    let tree = s.work_git(&["rev-parse", "HEAD^{tree}"]);
    let blob = s.blob("HEAD", "a.txt");
    s.stage("main");
    s.stage("refs/tags/t");
    let log = s.dir.path().join("spawns.log");
    let git = counting_git(&s, &log);
    let names = [
        sha(&tag),
        sha(&commit),
        sha(&tree),
        sha(&blob),
        sha(&"b".repeat(40)),
    ];
    let each = git.peel_each(&names).unwrap();
    assert_eq!(spawns(&log), ["cat-file --batch-check"]);
    assert_eq!(each.len(), names.len());
    let plain = git_for(&s);
    for (name, got) in names.iter().zip(&each) {
        match (plain.peel(name), got) {
            (Ok(want), Ok(got)) => assert_eq!(&want, got, "{name}"),
            (Err(want), Err(got)) => assert_eq!(want.to_string(), got.to_string(), "{name}"),
            (want, got) => panic!("{name}: {want:?} against {got:?}"),
        }
    }
    assert!(git.peel_each(&[]).unwrap().is_empty());
    assert_eq!(spawns(&log).len(), 1, "empty input runs no git");
}

#[test]
fn peel_each_fails_closed_on_a_short_reply() {
    let s = Scratch::new();
    s.write("a.txt", b"a\n");
    let one = s.commit("one");
    s.write("a.txt", b"b\n");
    let two = s.commit("two");
    s.stage("main");
    let iso = s.isolated_git();
    let short = s.script(
        "short-git",
        &format!(
            "if [ \"$1\" = cat-file ]; then '{}' \"$@\" | head -n 1; exit 0; fi\nexec '{}' \"$@\"\n",
            iso.display(),
            iso.display()
        ),
    );
    let git = Git::new(short, Some(s.bare.clone()));
    let err = git.peel_each(&[sha(&one), sha(&two)]).unwrap_err();
    assert!(
        matches!(
            err,
            GitCmdError::Output {
                subcommand: "cat-file",
                ..
            }
        ),
        "{err:?}"
    );
}

#[test]
fn the_peels_of_a_push_are_one_cat_file_call() {
    let s = Scratch::new();
    s.write("README", b"r\n");
    let c = s.commit("c");
    s.publish("main");
    let updates: Vec<RefUpdate> = (0..20)
        .map(|i| created(&c, &format!("refs/tags/l{i}")))
        .collect();
    let log = s.dir.path().join("spawns.log");
    let found = scan(
        &HookEnv::new(None, false, None),
        &updates,
        &counting_git(&s, &log),
    )
    .unwrap();
    assert!(found.is_empty());
    assert_eq!(
        count(&log, "cat-file --batch-check"),
        1,
        "{:?}",
        spawns(&log)
    );
}

#[test]
fn new_tag_set_and_targets_match_new_tags_per_tip() {
    let s = Scratch::new();
    s.write("a.txt", b"a\n");
    let c = s.commit("c");
    s.publish("main");
    let known = s.tag("known", &c);
    s.bare_git(&[
        "fetch",
        "-q",
        "--no-tags",
        s.work.to_str().unwrap(),
        "+refs/tags/known:refs/tags/known",
    ]);
    let on_known = s.tag("onknown", &known);
    let inner = s.tag("inner", &c);
    let outer = s.tag("outer", &inner);
    // An over-cap message cannot travel in argv, so it goes through a file.
    let body = s.dir.path().join("big-tag-message");
    std::fs::write(&body, "m".repeat(1024 * 1024 + 10)).unwrap();
    s.git(
        Some(&s.work),
        &["tag", "-a", "-F", body.to_str().unwrap(), "big", &c],
    );
    let big = s.work_git(&["rev-parse", "refs/tags/big"]);
    let blob_tag = s.tag("blobtag", &s.blob("HEAD", "a.txt"));
    for t in ["onknown", "outer", "big", "blobtag"] {
        s.stage(&format!("refs/tags/{t}"));
    }
    let plain = git_for(&s);
    let tips = [
        sha(&outer),
        sha(&on_known),
        sha(&big),
        sha(&blob_tag),
        sha(&c),
    ];
    let mut union = std::collections::HashSet::new();
    for tip in &tips {
        union.extend(plain.new_tags(tip, &[]).unwrap());
    }
    let log = s.dir.path().join("spawns.log");
    let git = counting_git(&s, &log);
    let set = git.new_tag_set(&tips).unwrap();
    assert_eq!(set, union);
    assert!(
        !set.contains(&sha(&known)),
        "a tag the server has is not new"
    );
    let names: Vec<Sha> = set.iter().cloned().collect();
    let targets = git.tag_targets(&names).unwrap();
    assert_eq!(targets.get(&sha(&outer)), Some(&sha(&inner)));
    assert_eq!(targets.get(&sha(&inner)), Some(&sha(&c)));
    assert_eq!(targets.get(&sha(&on_known)), Some(&sha(&known)));
    assert_eq!(
        targets.get(&sha(&big)),
        Some(&sha(&c)),
        "an over-cap tag still names its target"
    );
    assert_eq!(spawns(&log).len(), 2, "{:?}", spawns(&log));
    assert!(git.new_tag_set(&[]).unwrap().is_empty());
    assert!(git.tag_targets(&[]).unwrap().is_empty());
    assert_eq!(spawns(&log).len(), 2, "empty input runs no git");
    let err = git.tag_targets(&[sha(&c)]).unwrap_err();
    assert!(
        matches!(
            err,
            GitCmdError::Output {
                subcommand: "cat-file",
                ..
            }
        ),
        "{err:?}"
    );
}

#[test]
fn the_new_tags_of_a_push_are_one_rev_list_call_and_keep_their_order() {
    let s = Scratch::new();
    s.write("README", b"r\n");
    let c = s.commit("c");
    s.publish("main");
    let aws = String::from_utf8_lossy(include_bytes!(
        "fixtures/secret-check/bad/aws-access-key.txt"
    ))
    .trim()
    .to_owned();
    let plk = String::from_utf8_lossy(include_bytes!(
        "fixtures/secret-check/bad/potluck-token.txt"
    ))
    .trim()
    .to_owned();
    let inner = s.tag_message("inner", &c, &format!("inner\n\n{plk}"));
    let outer = s.tag_message("outer", &inner, &format!("outer\n\n{aws}"));
    let mut updates = vec![
        created(&outer, "refs/tags/outer"),
        created(&inner, "refs/tags/inner"),
    ];
    s.stage("refs/tags/outer");
    for i in 0..10 {
        let name = format!("a{i}");
        let t = s.tag(&name, &c);
        s.stage(&format!("refs/tags/{name}"));
        updates.push(created(&t, &format!("refs/tags/{name}")));
        updates.push(created(&c, &format!("refs/tags/l{i}")));
    }
    let log = s.dir.path().join("spawns.log");
    let found = scan(
        &HookEnv::new(None, false, None),
        &updates,
        &counting_git(&s, &log),
    )
    .unwrap();
    let rows: Vec<String> = found
        .iter()
        .map(|r| {
            format!(
                "{} {} {}",
                String::from_utf8_lossy(r.ref_name()),
                String::from_utf8_lossy(r.path()),
                r.finding().rule()
            )
        })
        .collect();
    assert_eq!(
        rows,
        ["refs/tags/outer / aws", "refs/tags/outer / potluck"],
        "the chain's order, under the first ref"
    );
    let tag_walks = spawns(&log)
        .iter()
        .filter(|l| l.contains("--filter=object:type=tag"))
        .count();
    assert_eq!(tag_walks, 1, "{:?}", spawns(&log));
}

#[test]
fn branches_on_one_new_commit_walk_its_history_once() {
    let s = Scratch::new();
    s.write("README", b"seed\n");
    s.commit("seed");
    s.publish("main");
    s.write(
        "creds.txt",
        include_bytes!("fixtures/secret-check/bad/aws-access-key.txt"),
    );
    let tip = s.stage_commit("creds");
    let updates: Vec<RefUpdate> = (0..30)
        .map(|i| created(&tip, &format!("refs/heads/b{i}")))
        .collect();
    let log = s.dir.path().join("spawns.log");
    let found = scan(
        &HookEnv::new(None, false, None),
        &updates,
        &counting_git(&s, &log),
    )
    .unwrap();
    let rows: Vec<String> = found
        .iter()
        .map(|r| {
            format!(
                "{} {} {}",
                String::from_utf8_lossy(r.ref_name()),
                String::from_utf8_lossy(r.path()),
                r.finding().rule()
            )
        })
        .collect();
    assert_eq!(rows, ["refs/heads/b0 creds.txt aws"]);
    let walks = spawns(&log)
        .iter()
        .filter(|l| l.starts_with("rev-list"))
        .count();
    assert_eq!(
        walks,
        2,
        "one new_commits and one new_objects: {:?}",
        spawns(&log)
    );
}

#[test]
fn rev_list_takes_its_object_names_on_stdin() {
    let s = Scratch::new();
    s.write("README", b"seed\n");
    let root = s.commit("seed");
    s.publish("main");
    let mut updates = Vec::new();
    for i in 0..5 {
        s.write("n.txt", format!("{i}\n").as_bytes());
        let c = s.commit(&format!("c{i}"));
        s.git(Some(&s.work), &["branch", &format!("b{i}")]);
        s.stage(&format!("b{i}"));
        updates.push(created(&c, &format!("refs/heads/b{i}")));
    }
    let log = s.dir.path().join("spawns.log");
    assert!(
        scan(
            &HookEnv::new(None, false, None),
            &updates,
            &counting_git(&s, &log)
        )
        .unwrap()
        .is_empty()
    );
    let hex =
        |t: &str| (t.len() == 40 || t.len() == 64) && t.bytes().all(|b| b.is_ascii_hexdigit());
    for line in spawns(&log).iter().filter(|l| l.starts_with("rev-list")) {
        assert!(!line.split(' ').any(hex), "an object name in argv: {line}");
    }
    // An exclusion list far past ARG_MAX still runs, with the same answer.
    let git = git_for(&s);
    let tip = sha(&s.work_git(&["rev-parse", "HEAD"]));
    let many = vec![sha(&root); 100_000];
    assert_eq!(
        git.new_commits(&tip, &many).unwrap(),
        git.new_commits(&tip, &[sha(&root)]).unwrap()
    );
}

#[test]
fn an_import_lists_a_shared_tip_tree_once() {
    let s = Scratch::new();
    s.write(
        "creds.txt",
        include_bytes!("fixtures/secret-check/bad/aws-access-key.txt"),
    );
    let tip = s.stage_commit("creds");
    let updates: Vec<RefUpdate> = (0..20)
        .map(|i| created(&tip, &format!("refs/heads/b{i}")))
        .collect();
    let log = s.dir.path().join("spawns.log");
    let found = scan(
        &HookEnv::new(None, true, None),
        &updates,
        &counting_git(&s, &log),
    )
    .unwrap();
    assert_eq!(found.len(), 1, "reported once, under b0");
    assert_eq!(
        String::from_utf8_lossy(found[0].ref_name()),
        "refs/heads/b0"
    );
    let lists = spawns(&log)
        .iter()
        .filter(|l| l.starts_with("ls-tree"))
        .count();
    assert_eq!(lists, 1, "{:?}", spawns(&log));
}

#[test]
fn an_import_lists_each_target_tree_by_its_own_name() {
    let s = Scratch::new();
    s.write("README", b"seed\n");
    let clean = s.stage_commit("clean");
    s.write(
        "creds.txt",
        include_bytes!("fixtures/secret-check/bad/aws-access-key.txt"),
    );
    let dirty = s.stage_commit("creds");
    let updates = [
        created(&clean, "refs/heads/a"),
        created(&dirty, "refs/heads/b"),
    ];
    let found = scan(&HookEnv::new(None, true, None), &updates, &git_for(&s)).unwrap();
    let rows: Vec<String> = found
        .iter()
        .map(|r| {
            format!(
                "{} {} {}",
                String::from_utf8_lossy(r.ref_name()),
                String::from_utf8_lossy(r.path()),
                r.finding().rule()
            )
        })
        .collect();
    assert_eq!(rows, ["refs/heads/b creds.txt aws"]);
}

#[test]
fn changed_entries_each_matches_changed_entries_per_list() {
    let s = Scratch::new();
    let h = crate::common::scratch::staged_history(&s);
    let plain = git_for(&s);
    let after_merge = plain.new_commits(&sha(&h.tip), &[sha(&h.merge)]).unwrap();
    let to_merge = plain.new_commits(&sha(&h.merge), &[]).unwrap();
    s.git(
        Some(&s.work),
        &["commit", "-q", "--allow-empty", "-m", "empty"],
    );
    let empty = vec![sha(&s.stage("main"))];
    let lists = vec![
        after_merge.clone(),
        Vec::new(),
        to_merge.clone(),
        empty.clone(),
    ];
    let log = s.dir.path().join("spawns.log");
    let git = counting_git(&s, &log);
    let each = git.changed_entries_each(&lists).unwrap();
    assert_eq!(spawns(&log).len(), 1);
    let want: Vec<_> = lists
        .iter()
        .map(|l| plain.changed_entries(l).unwrap())
        .collect();
    assert_eq!(each, want);
    assert!(
        each[2].iter().any(|e| e.path() == b"environments/dev.yml"),
        "the merge's side"
    );
    assert!(each[3].is_empty(), "an empty commit has no entries");
    assert_eq!(
        git.changed_entries_each(&[Vec::new(), Vec::new()]).unwrap(),
        vec![Vec::new(), Vec::new()]
    );
    assert_eq!(spawns(&log).len(), 1, "all lists empty runs no git");
}

#[test]
fn the_entries_of_a_push_are_one_diff_tree_call() {
    let s = Scratch::new();
    s.write("README", b"seed\n");
    s.commit("seed");
    s.publish("main");
    let mut updates = Vec::new();
    for i in 0..3 {
        s.write(&format!("d{i}/.env"), b"K=v\n");
        let c = s.commit(&format!("c{i}"));
        s.git(Some(&s.work), &["branch", &format!("b{i}")]);
        s.stage(&format!("b{i}"));
        updates.push(created(&c, &format!("refs/heads/b{i}")));
    }
    let log = s.dir.path().join("spawns.log");
    let found = scan(
        &HookEnv::new(None, false, None),
        &updates,
        &counting_git(&s, &log),
    )
    .unwrap();
    let rows: Vec<String> = found
        .iter()
        .map(|r| {
            format!(
                "{} {} {}",
                String::from_utf8_lossy(r.ref_name()),
                String::from_utf8_lossy(r.path()),
                r.finding().rule()
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            "refs/heads/b0 d0/.env env_file",
            "refs/heads/b1 d1/.env env_file",
            "refs/heads/b2 d2/.env env_file"
        ]
    );
    let diffs = spawns(&log)
        .iter()
        .filter(|l| l.starts_with("diff-tree"))
        .count();
    assert_eq!(diffs, 1, "{:?}", spawns(&log));
}

#[test]
fn blobs_at_matches_blob_at_and_blob_sizes() {
    let s = Scratch::new();
    s.write("d d/f g", b"spaced\n");
    s.write("f.t", b"1\n");
    let present = s.commit("present");
    s.remove("f.t");
    let absent = s.commit("absent");
    s.write("f.t/inner", b"1\n");
    let dir = s.commit("dir");
    std::fs::remove_dir_all(s.work.join("f.t")).unwrap();
    s.write("f.t", &vec![b'1'; 1024 * 1024 + 1]);
    let big = s.commit("big");
    s.stage("main");
    let plain = git_for(&s);
    let revs = [sha(&present), sha(&absent), sha(&dir), sha(&big)];
    let log = s.dir.path().join("spawns.log");
    let git = counting_git(&s, &log);
    for path in ["f.t", "d d/f g"] {
        let got = git.blobs_at(&revs, path).unwrap();
        let want: Vec<Option<(Sha, u64)>> = revs
            .iter()
            .map(|rev| {
                plain.blob_at(rev, path).unwrap().map(|blob| {
                    let size = plain.blob_sizes(std::slice::from_ref(&blob)).unwrap()[&blob];
                    (blob, size)
                })
            })
            .collect();
        assert_eq!(got, want, "{path}");
    }
    assert_eq!(spawns(&log).len(), 2, "one call per path");
    let err = git.blobs_at(&revs, "a\nb").unwrap_err();
    assert!(
        matches!(
            err,
            GitCmdError::Output {
                subcommand: "cat-file",
                ..
            }
        ),
        "{err:?}"
    );
    assert!(git.blobs_at(&[], "f.t").unwrap().is_empty());
    assert_eq!(
        spawns(&log).len(),
        2,
        "no git for a newline path or empty input"
    );
}

#[test]
fn blobs_at_fails_closed_on_a_short_reply() {
    let s = Scratch::new();
    s.write("f.t", b"1\n");
    let one = s.commit("one");
    s.write("f.t", b"2\n");
    let two = s.commit("two");
    s.stage("main");
    let iso = s.isolated_git();
    let short = s.script(
        "short-git",
        &format!(
            "if [ \"$1\" = cat-file ]; then '{}' \"$@\" | head -n 1; exit 0; fi\nexec '{}' \"$@\"\n",
            iso.display(),
            iso.display()
        ),
    );
    let git = Git::new(short, Some(s.bare.clone()));
    let err = git.blobs_at(&[sha(&one), sha(&two)], "f.t").unwrap_err();
    assert!(
        matches!(
            err,
            GitCmdError::Output {
                subcommand: "cat-file",
                ..
            }
        ),
        "{err:?}"
    );
}

#[test]
fn the_format_files_of_a_push_are_two_cat_file_calls() {
    use crate::test_rules::{Act, rules};
    use potluck::secret_check::scan::scan_with;
    let s = Scratch::new();
    s.write("README", b"seed\n");
    s.commit("seed");
    s.publish("main");
    let mut updates = Vec::new();
    for i in 0..10 {
        s.write("format.t", if i == 9 { b"2\n" } else { b"1\n" });
        s.write(&format!("f{i}.txt"), b"x\n");
        let c = s.commit(&format!("c{i}"));
        s.git(Some(&s.work), &["branch", &format!("b{i}")]);
        s.stage(&format!("b{i}"));
        updates.push(created(&c, &format!("refs/heads/b{i}")));
    }
    let log = s.dir.path().join("spawns.log");
    let env = HookEnv::new(Some("test"), false, None);
    let found = scan_with(
        &env,
        Some(&rules(Act::Relax)),
        &updates,
        &counting_git(&s, &log),
    )
    .unwrap();
    let rows: Vec<String> = found
        .iter()
        .map(|r| {
            format!(
                "{} {} {}",
                String::from_utf8_lossy(r.ref_name()),
                String::from_utf8_lossy(r.path()),
                r.finding().rule()
            )
        })
        .collect();
    assert_eq!(rows, ["refs/heads/b9 format.t format_unsupported"]);
    // Peel, content sizes, format lookup; content read, messages, format read.
    assert_eq!(
        count(&log, "cat-file --batch-check"),
        3,
        "{:?}",
        spawns(&log)
    );
    assert_eq!(count(&log, "cat-file --batch"), 3, "{:?}", spawns(&log));
}

#[test]
fn a_format_blob_the_read_does_not_return_fails_closed() {
    use crate::test_rules::{Act, rules};
    use potluck::secret_check::scan::{ScanError, scan_with};
    let s = Scratch::new();
    s.write("README", b"seed\n");
    s.commit("seed");
    s.publish("main");
    s.write("format.t", b"1\n");
    s.write("x.txt", b"x\n");
    let c = s.commit("c");
    s.git(Some(&s.work), &["branch", "b"]);
    s.stage("b");
    let blob = s.blob(&c, "format.t");
    let loose = s.bare.join("objects").join(&blob[..2]).join(&blob[2..]);
    assert!(
        loose.is_file(),
        "the format blob must be loose: {}",
        loose.display()
    );
    let updates = [created(&c, "refs/heads/b")];
    let env = HookEnv::new(Some("test"), false, None);
    let found = scan_with(&env, Some(&rules(Act::Relax)), &updates, &git_for(&s)).unwrap();
    assert!(found.is_empty(), "a listed format passes: {}", found.len());
    // The format read alone asks for exactly the format blob; the blob vanishes just before it.
    let iso = s.isolated_git();
    let vanish = s.script(
        "vanish-git",
        &format!(
            "if [ \"$1\" = cat-file ] && [ \"$2\" = --batch ]; then\n\
             input=$(cat)\n\
             if [ \"$input\" = '{blob}' ]; then rm -f '{}'; fi\n\
             printf '%s\\n' \"$input\" | '{}' \"$@\"\n\
             exit $?\n\
             fi\n\
             exec '{}' \"$@\"\n",
            loose.display(),
            iso.display(),
            iso.display()
        ),
    );
    let git = Git::new(vanish, Some(s.bare.clone()));
    let got = scan_with(&env, Some(&rules(Act::Relax)), &updates, &git);
    assert!(
        matches!(got, Err(ScanError::Git(_))),
        "{:?}",
        got.map(|r| r.len())
    );
    assert!(!loose.exists(), "the format read ran");
}

#[test]
fn new_commit_set_lists_the_named_commits_no_ref_reaches_in_one_call() {
    let s = Scratch::new();
    s.write("README", b"r\n");
    let old = s.commit("old");
    s.publish("main");
    s.write("n.txt", b"n\n");
    let new = s.stage_commit("new");
    let set = git_for(&s).new_commit_set(&[sha(&old), sha(&new)]).unwrap();
    assert!(set.contains(&sha(&new)), "{set:?}");
    assert!(!set.contains(&sha(&old)), "{set:?}");

    let log = s.dir.path().join("spawns.log");
    assert!(
        counting_git(&s, &log)
            .new_commit_set(&[])
            .unwrap()
            .is_empty()
    );
    assert!(spawns(&log).is_empty(), "{:?}", spawns(&log));
    counting_git(&s, &log)
        .new_commit_set(&[sha(&old), sha(&new)])
        .unwrap();
    assert_eq!(
        spawns(&log),
        vec!["rev-list --stdin --not --all".to_owned()]
    );
}

#[test]
fn peel_each_and_commit_adds_the_commit_a_revision_names_to_the_same_call() {
    let s = Scratch::new();
    s.write("a.txt", b"a\n");
    let c = s.commit("c");
    s.publish("main");
    let tree = s.work_git(&["rev-parse", "HEAD^{tree}"]);
    // update-ref refuses a non-commit under refs/heads, so the ref file is written directly.
    std::fs::write(s.bare.join("refs/heads/tree"), format!("{}\n", tree.trim())).unwrap();
    std::fs::write(
        s.bare.join("refs/heads/dangling"),
        format!("{}\n", "1".repeat(40)),
    )
    .unwrap();
    let log = s.dir.path().join("spawns.log");
    let git = counting_git(&s, &log);
    let names = [sha(&c), sha(&"b".repeat(40))];
    let plain = format!("{:?}", git_for(&s).peel_each(&names).unwrap());
    for (rev, want) in [
        ("refs/heads/main", Some(sha(&c))),
        ("refs/heads/absent", None),
        ("refs/heads/tree", None),
        ("refs/heads/dangling", None),
        (c.as_str(), Some(sha(&c))),
    ] {
        let (peels, commit) = git.peel_each_and_commit(&names, rev).unwrap();
        assert_eq!(format!("{peels:?}"), plain, "{rev}");
        assert_eq!(commit.unwrap(), want, "{rev}");
    }
    assert_eq!(
        count(&log, "cat-file --batch-check"),
        5,
        "{:?}",
        spawns(&log)
    );
    assert_eq!(spawns(&log).len(), 5, "{:?}", spawns(&log));
}

#[test]
fn peel_each_and_commit_never_asks_a_revision_with_a_space_or_newline() {
    let s = Scratch::new();
    s.write("a.txt", b"a\n");
    let c = s.commit("c");
    s.publish("main");
    for rev in ["refs/heads/a b", "refs/heads/main\nrefs/heads/main"] {
        let (peels, commit) = git_for(&s).peel_each_and_commit(&[sha(&c)], rev).unwrap();
        assert_eq!(peels.len(), 1);
        assert!(peels[0].is_ok(), "{rev:?}: {peels:?}");
        assert!(
            matches!(
                commit,
                Err(GitCmdError::Output {
                    subcommand: "cat-file",
                    ..
                })
            ),
            "{rev:?}: {commit:?}"
        );
    }
}

#[test]
fn peel_each_and_commit_fails_closed_on_an_odd_or_short_reply() {
    let s = Scratch::new();
    s.write("a.txt", b"a\n");
    let c = s.commit("c");
    s.publish("main");
    let iso = s.isolated_git();
    // Asks for the tree instead, so git answers a well-formed line of another type.
    let odd = s.script(
        "odd-git",
        &format!(
            "if [ \"$1\" = cat-file ]; then sed 's/\\^{{commit}}$/^{{tree}}/' | '{iso}' \"$@\"; exit $?; fi\nexec '{iso}' \"$@\"\n",
            iso = iso.display()
        ),
    );
    let (peels, commit) = Git::new(odd, Some(s.bare.clone()))
        .peel_each_and_commit(&[sha(&c)], "refs/heads/main")
        .unwrap();
    assert!(peels[0].is_ok(), "{peels:?}");
    assert!(
        matches!(
            commit,
            Err(GitCmdError::Output {
                subcommand: "cat-file",
                ..
            })
        ),
        "{commit:?}"
    );
    let short = s.script(
        "short-git",
        &format!(
            "if [ \"$1\" = cat-file ]; then '{iso}' \"$@\" | head -n 1; exit 0; fi\nexec '{iso}' \"$@\"\n",
            iso = iso.display()
        ),
    );
    let err = Git::new(short, Some(s.bare.clone()))
        .peel_each_and_commit(&[sha(&c)], "refs/heads/main")
        .unwrap_err();
    assert!(
        matches!(
            err,
            GitCmdError::Output {
                subcommand: "cat-file",
                ..
            }
        ),
        "{err:?}"
    );
}

#[test]
fn tip_diffs_answers_each_tip_like_tip_diff_in_one_call() {
    let s = Scratch::new();
    s.write("a.t", b"a\n");
    s.write("b.t", b"b\n");
    let base = s.commit("base");
    s.publish("main");
    s.branch("feat");
    s.write("a.t", b"changed\n");
    s.write("c t.t", b"spaced\n");
    let feat = s.commit("feat");
    s.checkout("main");
    s.write("d.t", b"d\n");
    s.commit("main moves");
    let merge = s.merge("feat");
    s.stage("main");
    s.git(Some(&s.work), &["checkout", "-q", "--orphan", "lone"]);
    s.git(Some(&s.work), &["rm", "-q", "-r", "-f", "."]);
    s.write("o.t", b"o\n");
    let lone = s.commit("lone");
    s.stage("lone");
    let log = s.dir.path().join("spawns.log");
    let git = counting_git(&s, &log);
    let tips = [sha(&feat), sha(&merge), sha(&lone), sha(&base), sha(&feat)];
    let each = git.tip_diffs(&sha(&base), &tips).unwrap();
    assert_eq!(spawns(&log), ["diff-tree -r -z --stdin"]);
    assert_eq!(each.len(), tips.len());
    let plain = git_for(&s);
    for (tip, got) in tips.iter().zip(&each) {
        assert_eq!(got, &plain.tip_diff(&sha(&base), tip).unwrap(), "{tip}");
    }
    assert!(each[3].is_empty(), "the base itself has no difference");
    assert!(!each[0].is_empty() && !each[2].is_empty());
    assert!(git.tip_diffs(&sha(&base), &[]).unwrap().is_empty());
    assert_eq!(spawns(&log).len(), 1, "empty input runs no git");
}

#[test]
fn tip_diffs_fails_closed_on_a_header_it_did_not_feed_or_a_failing_git() {
    let s = Scratch::new();
    s.write("a.t", b"a\n");
    let base = s.commit("base");
    s.publish("main");
    s.write("a.t", b"b\n");
    let tip = s.stage_commit("tip");
    let iso = s.isolated_git();
    let stray = s.script(
        "stray-git",
        &format!(
            "if [ \"$1\" = diff-tree ]; then printf '%s\\0' '{}'; '{iso}' \"$@\"; exit $?; fi\nexec '{iso}' \"$@\"\n",
            "c".repeat(40),
            iso = iso.display()
        ),
    );
    let err = Git::new(stray, Some(s.bare.clone()))
        .tip_diffs(&sha(&base), &[sha(&tip)])
        .unwrap_err();
    assert!(
        matches!(
            err,
            GitCmdError::Output {
                subcommand: "diff-tree",
                ..
            }
        ),
        "{err:?}"
    );
    let broken = s.script("broken-git", "cat >/dev/null\necho boom >&2\nexit 128\n");
    let err = Git::new(broken, Some(s.bare.clone()))
        .tip_diffs(&sha(&base), &[sha(&tip)])
        .unwrap_err();
    assert!(matches!(err, GitCmdError::Failed { .. }), "{err:?}");
}
