//! A merge commit is judged on what its result differs from every parent in.

use potluck::secret_check::git::{Entry, Git, GitCmdError, Sha};

use crate::common::scratch::Scratch;

const ZERO: &str = "0000000000000000000000000000000000000000";
const B1: &str = "1111111111111111111111111111111111111111";
const B2: &str = "2222222222222222222222222222222222222222";
const B3: &str = "3333333333333333333333333333333333333333";
const B4: &str = "4444444444444444444444444444444444444444";
const C1: &str = "cccccccccccccccccccccccccccccccccccccccc";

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
