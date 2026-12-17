//! A merge commit is judged on what its result differs from every parent in.

use std::os::unix::fs::PermissionsExt;

use potluck::secret_check::git::{Entry, Git, GitCmdError, RefUpdate, Sha};
use potluck::secret_check::scan::{HookEnv, Rejection, scan, scan_with};

use crate::common::scratch::Scratch;
use crate::test_rules::{Act, rules};

const ZERO: &str = "0000000000000000000000000000000000000000";
const B1: &str = "1111111111111111111111111111111111111111";
const B2: &str = "2222222222222222222222222222222222222222";
const B3: &str = "3333333333333333333333333333333333333333";
const B4: &str = "4444444444444444444444444444444444444444";
const C1: &str = "cccccccccccccccccccccccccccccccccccccccc";
const AWS: &[u8] = include_bytes!("fixtures/secret-check/bad/aws-access-key.txt");

fn git_for(s: &Scratch) -> Git {
    Git::new(s.isolated_git(), Some(s.bare.clone()))
}

fn moved(old: &str, new: &str, name: &str) -> RefUpdate {
    RefUpdate::parse_line(format!("{old} {new} {name}").as_bytes()).unwrap()
}

/// `"<ref> <path> <code> <rule>"` per rejection, sorted.
fn rows(r: &[Rejection]) -> Vec<String> {
    let mut v: Vec<String> = r
        .iter()
        .map(|x| {
            format!(
                "{} {} {} {}",
                String::from_utf8_lossy(x.ref_name()),
                String::from_utf8_lossy(x.path()),
                x.finding().code().as_str(),
                x.finding().rule()
            )
        })
        .collect();
    v.sort_unstable();
    v
}

/// The generic rules alone, as a writer.
fn generic(s: &Scratch, update: RefUpdate) -> Vec<String> {
    let env = HookEnv::new(None, false, None);
    rows(&scan(&env, &[update], &git_for(s)).unwrap())
}

/// The test kind with `Act::Plain`, which reports every path its check is shown, as a writer.
fn with_kind(s: &Scratch, update: RefUpdate) -> Vec<String> {
    let env = HookEnv::new(Some("test"), false, None);
    let rules = rules(Act::Plain);
    rows(&scan_with(&env, Some(&rules), &[update], &git_for(s)).unwrap())
}

#[test]
fn an_evil_merge_that_adds_an_env_file_is_refused() {
    let s = Scratch::new();
    let seed = merge_in_progress(&s);
    s.write(".env", b"KEY=fixture\n");
    let tip = s.stage_commit("evil merge");
    assert_eq!(
        generic(&s, moved(&seed, &tip, "refs/heads/main")),
        ["refs/heads/main .env secret_env_file env_file"]
    );
}

#[test]
fn an_evil_merge_that_changes_and_adds_kind_files_is_refused() {
    let s = Scratch::new();
    let seed = merge_in_progress(&s);
    s.write("a.t", b"neither parent\n");
    s.write("b.t", b"neither parent\n");
    s.commit("evil merge");
    // The later removal keeps the merge's b.t out of every other listing and the tip diff.
    s.remove("b.t");
    let tip = s.stage_commit("drop b.t");
    assert_eq!(
        with_kind(&s, moved(&seed, &tip, "refs/heads/main")),
        [
            "refs/heads/main a.t secret_value plain",
            "refs/heads/main b.t secret_value plain",
            "refs/heads/main feat.txt secret_value plain",
            "refs/heads/main main.txt secret_value plain",
        ]
    );
}

#[test]
fn a_merge_taking_an_env_file_from_an_unpublished_parent_is_refused() {
    let s = Scratch::new();
    s.write("README", b"seed\n");
    let seed = s.commit("seed");
    s.publish("main");
    s.branch("feat");
    s.write(".env", b"KEY=fixture\n");
    s.commit("feat adds env");
    s.checkout("main");
    s.write("main.txt", b"m\n");
    s.commit("main");
    s.merge("feat");
    let tip = s.stage("main");
    assert_eq!(
        generic(&s, moved(&seed, &tip, "refs/heads/main")),
        ["refs/heads/main .env secret_env_file env_file"]
    );
}

#[test]
fn an_evil_octopus_merge_is_refused() {
    let s = Scratch::new();
    s.write("README", b"seed\n");
    let seed = s.commit("seed");
    s.publish("main");
    for b in ["b1", "b2", "b3"] {
        s.checkout("main");
        s.branch(b);
        s.write(&format!("{b}.txt"), b.as_bytes());
        s.commit(b);
    }
    s.checkout("main");
    s.git(
        Some(&s.work),
        &["merge", "-q", "--no-ff", "--no-commit", "b1", "b2", "b3"],
    );
    s.write("creds.txt", AWS);
    let tip = s.stage_commit("evil octopus");
    assert_eq!(
        s.work_git(&["rev-list", "--parents", "-n", "1", &tip])
            .split(' ')
            .count(),
        5,
        "the merge has four parents"
    );
    assert_eq!(
        generic(&s, moved(&seed, &tip, "refs/heads/main")),
        ["refs/heads/main creds.txt secret_pattern aws"]
    );
}

fn sha(s: &str) -> Sha {
    Sha::parse(s).unwrap()
}

fn pairs(entries: &[Entry]) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = entries
        .iter()
        .map(|e| (e.path_lossy(), e.sha().as_str().to_owned()))
        .collect();
    v.sort_unstable();
    v
}

/// A git stand-in that drains stdin and prints `records`, each NUL-terminated, as
/// `diff-tree -z` would.
fn fake_diff(s: &Scratch, name: &str, records: &[&str]) -> Git {
    let body: String = records.iter().map(|r| format!("{r}\\000")).collect();
    Git::new(
        s.script(name, &format!("cat >/dev/null\nprintf '{body}'\n")),
        None,
    )
}

fn diff_error(s: &Scratch, name: &str, records: &[&str]) -> GitCmdError {
    fake_diff(s, name, records)
        .changed_entries(&[sha(C1)])
        .unwrap_err()
}

#[test]
fn records_for_one_two_and_three_parents_yield_the_result_side() {
    let s = Scratch::new();
    let git = fake_diff(
        &s,
        "combined",
        &[
            C1,
            &format!(":000000 100644 {ZERO} {B1} A"),
            "one.txt",
            &format!("::100644 100644 100644 {B1} {B2} {B3} MM"),
            "two.txt",
            &format!(":::000000 000000 000000 100755 {ZERO} {ZERO} {ZERO} {B4} AAA"),
            "three.txt",
        ],
    );
    assert_eq!(
        pairs(&git.changed_entries(&[sha(C1)]).unwrap()),
        [
            ("one.txt".to_owned(), B1.to_owned()),
            ("three.txt".to_owned(), B4.to_owned()),
            ("two.txt".to_owned(), B3.to_owned()),
        ]
    );
}

#[test]
fn a_result_that_is_absent_or_a_gitlink_is_skipped_whatever_the_letters() {
    let s = Scratch::new();
    let git = fake_diff(
        &s,
        "skips",
        &[
            C1,
            &format!(":100644 000000 {B1} {ZERO} D"),
            "gone-one.txt",
            &format!("::100644 100644 000000 {B1} {B2} {ZERO} DD"),
            "gone-two.txt",
            &format!("::160000 160000 160000 {B1} {B2} {B3} MM"),
            "sub",
            &format!(":100644 160000 {B1} {B2} T"),
            "became-sub",
            &format!("::160000 100644 100644 {B1} {B2} {B3} TM"),
            "was-sub.txt",
        ],
    );
    assert_eq!(
        pairs(&git.changed_entries(&[sha(C1)]).unwrap()),
        [("was-sub.txt".to_owned(), B3.to_owned())]
    );
}

#[test]
fn a_record_whose_fields_do_not_match_its_colons_fails_closed() {
    let s = Scratch::new();
    let cases: [(&str, String); 5] = [
        ("too-few", format!("::100644 100644 {B1} {B2} MM")),
        (
            "short-status",
            format!("::100644 100644 100644 {B1} {B2} {B3} M"),
        ),
        (
            "one-colon-merge",
            format!(":100644 100644 100644 {B1} {B2} {B3} MM"),
        ),
        (
            "bad-sha",
            format!("::100644 100644 100644 {B1} {B2} nothex MM"),
        ),
        ("long-status", format!(":100644 100644 {B1} {B2} MM")),
    ];
    for (name, record) in cases {
        let err = diff_error(&s, name, &[C1, &record, "p.txt"]);
        assert!(
            matches!(
                err,
                GitCmdError::Output {
                    subcommand: "diff-tree",
                    ..
                }
            ),
            "{name}: {err:?}"
        );
    }
    assert!(matches!(
        diff_error(
            &s,
            "no-path",
            &[C1, &format!("::100644 100644 100644 {B1} {B2} {B3} MM")]
        ),
        GitCmdError::Output {
            subcommand: "diff-tree",
            ..
        }
    ));
}

#[test]
fn a_combined_record_routes_to_the_list_of_the_commit_before_it() {
    let s = Scratch::new();
    let other = "dddddddddddddddddddddddddddddddddddddddd";
    let git = fake_diff(
        &s,
        "routed",
        &[
            C1,
            &format!(":000000 100644 {ZERO} {B1} A"),
            "first.txt",
            other,
            &format!("::100644 100644 100644 {B1} {B2} {B3} MM"),
            "second.txt",
        ],
    );
    let each = git
        .changed_entries_each(&[vec![sha(C1)], vec![sha(other)]])
        .unwrap();
    assert_eq!(pairs(&each[0]), [("first.txt".to_owned(), B1.to_owned())]);
    assert_eq!(pairs(&each[1]), [("second.txt".to_owned(), B3.to_owned())]);
}

#[test]
fn a_merge_that_brings_in_an_admitted_file_is_accepted() {
    let s = Scratch::new();
    s.write("README", b"seed\n");
    s.commit("seed");
    s.publish("main");
    s.branch("feat");
    s.write("feat.txt", b"f\n");
    let old = s.commit("feat work");
    s.publish("feat");
    s.checkout("main");
    s.write(".env", b"KEY=fixture\n");
    s.write("creds.txt", AWS);
    s.commit("admitted under an override");
    s.publish("main");
    s.checkout("feat");
    s.merge("main");
    let tip = s.stage("feat");
    assert_eq!(
        generic(&s, moved(&old, &tip, "refs/heads/feat")),
        Vec::<String>::new(),
        "the merge changes nothing against main, which already holds both files"
    );
}

/// Seed (README, format.t "1", a.t "x") published as main; feat adds feat.txt, main adds
/// main.txt; both unpublished. Leaves the work tree on main, the merge of feat staged.
fn merge_in_progress(s: &Scratch) -> String {
    s.write("README", b"seed\n");
    s.write("format.t", b"1\n");
    s.write("a.t", b"x\n");
    let seed = s.commit("seed");
    s.publish("main");
    s.branch("feat");
    s.write("feat.txt", b"f\n");
    s.commit("feat");
    s.checkout("main");
    s.write("main.txt", b"m\n");
    s.commit("main");
    s.merge_no_commit("feat");
    seed
}

#[test]
fn a_mode_only_change_in_a_merge_is_listed() {
    let s = Scratch::new();
    merge_in_progress(&s);
    let readme = s.work.join("README");
    std::fs::set_permissions(&readme, std::fs::Permissions::from_mode(0o755)).unwrap();
    let tip = s.stage_commit("merge and chmod");
    let listed = git_for(&s).changed_entries(&[sha(&tip)]).unwrap();
    assert_eq!(
        pairs(&listed),
        [("README".to_owned(), s.blob(&tip, "README"))]
    );
}

#[test]
fn a_parents_env_blob_copied_to_a_new_path_in_a_merge_is_refused() {
    let s = Scratch::new();
    s.write("README", b"seed\n");
    s.commit("seed");
    s.publish("main");
    s.branch("feat");
    s.write("feat.txt", b"f\n");
    let old = s.commit("feat work");
    s.publish("feat");
    s.checkout("main");
    s.write(".env", b"KEY=fixture\n");
    s.commit("admitted under an override");
    s.publish("main");
    s.checkout("feat");
    s.merge_no_commit("main");
    s.write("config/.env", b"KEY=fixture\n");
    s.commit("merge and copy");
    let tip = s.stage("feat");
    assert_eq!(
        generic(&s, moved(&old, &tip, "refs/heads/feat")),
        ["refs/heads/feat config/.env secret_env_file env_file"]
    );
}

#[test]
fn a_merge_of_two_new_roots_scans_both_roots() {
    let s = Scratch::new();
    s.write("README", b"seed\n");
    s.commit("seed");
    s.publish("main");
    s.git(Some(&s.work), &["checkout", "-q", "--orphan", "r1"]);
    s.git(Some(&s.work), &["rm", "-rfq", "."]);
    s.write(".env", b"KEY=fixture\n");
    s.commit("first root");
    s.git(Some(&s.work), &["checkout", "-q", "--orphan", "r2"]);
    s.git(Some(&s.work), &["rm", "-rfq", "."]);
    s.write("creds.txt", AWS);
    s.commit("second root");
    s.git(
        Some(&s.work),
        &[
            "merge",
            "-q",
            "--no-ff",
            "--allow-unrelated-histories",
            "-m",
            "join",
            "r1",
        ],
    );
    let tip = s.stage("r2");
    assert_eq!(
        generic(&s, moved(ZERO, &tip, "refs/heads/joined")),
        [
            "refs/heads/joined .env secret_env_file env_file",
            "refs/heads/joined creds.txt secret_pattern aws",
        ]
    );
}

#[test]
fn a_criss_cross_merge_with_a_secret_on_one_side_is_refused() {
    let s = Scratch::new();
    s.write("README", b"seed\n");
    s.commit("seed");
    s.publish("main");
    s.branch("b1");
    s.write("x.txt", b"x\n");
    let x = s.commit("x");
    s.checkout("main");
    s.branch("b2");
    s.write("creds.txt", AWS);
    let y = s.commit("secret");
    s.checkout("b1");
    s.merge(&y);
    s.checkout("b2");
    s.merge(&x);
    s.checkout("b1");
    s.merge("b2");
    let tip = s.stage("b1");
    assert_eq!(
        s.work_git(&["merge-base", "--all", "b1~1", "b2"])
            .lines()
            .count(),
        2,
        "the last merge is a criss-cross"
    );
    assert_eq!(
        generic(&s, moved(ZERO, &tip, "refs/heads/b1")),
        ["refs/heads/b1 creds.txt secret_pattern aws"]
    );
}
