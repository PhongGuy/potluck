//! The format pass and created tags: a new tag on a commit the repository's refs already
//! reach is not format-judged; every branch and every other created tag still is.

use potluck::role::Role;
use potluck::secret_check::git::{Git, GitCmdError, RefUpdate};
use potluck::secret_check::scan::{HookEnv, Rejection, ScanError, scan_with};

use crate::common::scratch::Scratch;
use crate::test_rules::{Act, rules};

const ZERO: &str = "0000000000000000000000000000000000000000";

fn created(tip: &str, name: &str) -> RefUpdate {
    RefUpdate::parse_line(format!("{ZERO} {tip} {name}").as_bytes()).unwrap()
}

fn env(role: Role) -> HookEnv {
    HookEnv::new(Some("test"), false, None)
        .with_role(role)
        .with_default_branch("main")
}

/// A git that exits 2 for a `rev-list --stdin --not --all` whose stdin names both `a` and `b`
/// with no exclusion; every other call reaches the isolated git unchanged.
fn failing_reachability_git(s: &Scratch, a: &str, b: &str) -> Git {
    let iso = s.isolated_git();
    let dir = s.dir.path().display();
    let script = s.script(
        "fail-reach",
        &format!(
            "if [ \"$*\" = 'rev-list --stdin --not --all' ]; then\n  in='{dir}/reach-in-'$$\n  cat >\"$in\"\n  if grep -qx '{a}' \"$in\" && grep -qx '{b}' \"$in\" && ! grep -q '^\\^' \"$in\"; then echo broken >&2; exit 2; fi\n  exec '{iso}' \"$@\" <\"$in\"\nfi\nexec '{iso}' \"$@\"\n",
            iso = iso.display()
        ),
    );
    Git::new(script, Some(s.bare.clone()))
}

#[test]
fn a_failing_reachability_question_refuses_the_push() {
    let s = Scratch::new();
    s.write("README", b"one\n");
    let first = s.commit("first");
    s.write("README", b"two\n");
    let second = s.commit("second");
    s.publish("main");
    let updates = [
        created(&first, "refs/tags/a"),
        created(&second, "refs/tags/b"),
    ];
    let git = failing_reachability_git(&s, &first, &second);
    let err = scan_with(&env(Role::Write), Some(&rules(Act::Plain)), &updates, &git).unwrap_err();
    assert!(
        matches!(
            &err,
            ScanError::Git(GitCmdError::Failed {
                subcommand: "rev-list",
                ..
            })
        ),
        "{err:?}"
    );
}

const PLK: &[u8] = include_bytes!("fixtures/secret-check/bad/potluck-token.txt");
const NO_FORMAT: &str = "format.t format_unsupported format_unsupported -";

fn git_for(s: &Scratch) -> Git {
    Git::new(s.isolated_git(), Some(s.bare.clone()))
}

/// `"<ref> <path> <code> <rule> <detail or ->"` per rejection, in order.
fn rows(found: &[Rejection]) -> Vec<String> {
    found
        .iter()
        .map(|r| {
            format!(
                "{} {} {} {} {}",
                String::from_utf8_lossy(r.ref_name()),
                String::from_utf8_lossy(r.path()),
                r.finding().code().as_str(),
                r.finding().rule(),
                r.finding().detail().unwrap_or("-")
            )
        })
        .collect()
}

fn check(s: &Scratch, role: Role, updates: &[RefUpdate]) -> Vec<String> {
    let found = scan_with(&env(role), Some(&rules(Act::Relax)), updates, &git_for(s));
    rows(&found.unwrap())
}

/// Publishes main with one commit that has no format file; returns that commit.
fn old_commit_without_format(s: &Scratch) -> String {
    s.write("README", b"old\n");
    let old = s.commit("old");
    s.publish("main");
    old
}

#[test]
fn a_lightweight_and_an_annotated_tag_on_an_old_commit_are_accepted() {
    let s = Scratch::new();
    let old = old_commit_without_format(&s);
    let annotated = s.tag("annotated", &old);
    s.stage("refs/tags/annotated");
    let updates = [
        created(&old, "refs/tags/light"),
        created(&annotated, "refs/tags/annotated"),
    ];
    assert_eq!(check(&s, Role::Write, &updates), Vec::<String>::new());
}

#[test]
fn a_secret_in_a_new_tag_message_on_an_old_commit_is_still_refused() {
    let s = Scratch::new();
    let old = old_commit_without_format(&s);
    let body = format!("leaky\n\n{}", String::from_utf8_lossy(PLK).trim());
    let tag = s.tag_message("leaky", &old, &body);
    s.stage("refs/tags/leaky");
    assert_eq!(
        check(&s, Role::Write, &[created(&tag, "refs/tags/leaky")]),
        vec!["refs/tags/leaky / secret_pattern potluck -".to_owned()]
    );
}

#[test]
fn a_tag_on_a_commit_new_in_the_push_is_refused() {
    let s = Scratch::new();
    old_commit_without_format(&s);
    s.write("next.txt", b"n\n");
    let new = s.stage_commit("next");
    let tag = s.tag("fresh", &new);
    s.stage("refs/tags/fresh");
    let updates = [
        created(&new, "refs/tags/light"),
        created(&tag, "refs/tags/fresh"),
    ];
    assert_eq!(
        check(&s, Role::Write, &updates),
        vec![
            format!("refs/tags/light {NO_FORMAT}"),
            format!("refs/tags/fresh {NO_FORMAT}"),
        ]
    );
}

#[test]
fn a_tag_on_a_held_but_unreachable_commit_is_refused() {
    let s = Scratch::new();
    old_commit_without_format(&s);
    s.branch("gone");
    s.write("gone.txt", b"g\n");
    let gone = s.commit("gone");
    s.publish("gone");
    s.bare_git(&["update-ref", "-d", "refs/heads/gone"]);
    assert_eq!(
        check(&s, Role::Write, &[created(&gone, "refs/tags/late")]),
        vec![format!("refs/tags/late {NO_FORMAT}")]
    );
}

#[test]
fn a_branch_created_at_an_old_commit_is_refused() {
    let s = Scratch::new();
    let old = old_commit_without_format(&s);
    assert_eq!(
        check(&s, Role::Write, &[created(&old, "refs/heads/feat")]),
        vec![format!("refs/heads/feat {NO_FORMAT}")]
    );
    // The default branch, recreated by an admin at the same old commit, is judged too.
    s.branch("keep");
    s.publish("keep");
    s.bare_git(&["update-ref", "-d", "refs/heads/main"]);
    assert_eq!(
        check(&s, Role::Admin, &[created(&old, "refs/heads/main")]),
        vec![format!("refs/heads/main {NO_FORMAT}")]
    );
}

#[test]
fn a_new_branch_and_a_tag_on_one_new_commit_are_both_refused() {
    let s = Scratch::new();
    old_commit_without_format(&s);
    s.write("x.txt", b"x\n");
    let x = s.stage_commit("x");
    let updates = [created(&x, "refs/heads/feat"), created(&x, "refs/tags/x")];
    assert_eq!(
        check(&s, Role::Write, &updates),
        vec![
            format!("refs/heads/feat {NO_FORMAT}"),
            format!("refs/tags/x {NO_FORMAT}"),
        ]
    );
}

#[test]
fn a_tag_on_a_commit_reached_only_from_another_tag_is_accepted() {
    let s = Scratch::new();
    old_commit_without_format(&s);
    s.branch("side");
    s.write("side.txt", b"s\n");
    let side = s.commit("side");
    s.stage("side");
    s.bare_git(&["update-ref", "refs/tags/t0", &side]);
    assert_eq!(
        check(&s, Role::Write, &[created(&side, "refs/tags/t1")]),
        Vec::<String>::new()
    );
}
