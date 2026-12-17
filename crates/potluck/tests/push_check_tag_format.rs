//! The format pass and created tags: a new tag on a commit the repository's refs already
//! reach is not format-judged; every branch and every other created tag still is.

use potluck::role::Role;
use potluck::secret_check::git::{Git, GitCmdError, RefUpdate};
use potluck::secret_check::scan::{HookEnv, ScanError, scan_with};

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
