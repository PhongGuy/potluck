//! The tip pass's second baseline: a relaxation the default branch already holds is not
//! refused again when it reaches another branch, judged by the pinned dbento rules.

use potluck::role::Role;
use potluck::secret_check::git::{Git, RefUpdate};
use potluck::secret_check::scan::{HookEnv, Rejection, scan};

use crate::common::scratch::Scratch;

const STRICT: &str = "dbento = 1\n\n[connections.c1]\nengine = \"postgres\"\nhost = \"db1.example.com\"\ndatabase = \"app\"\nuser = \"u1\"\nread_only = true\n\n[connections.c2]\nengine = \"postgres\"\nhost = \"db2.example.com\"\ndatabase = \"app\"\nuser = \"u2\"\nread_only = true\ncolor = \"red\"\n";
const C3: &str = "\n[connections.c3]\nengine = \"sqlite\"\npath = \"c3.db\"\n";
const REFUSED: &str = "refs/heads/feat dbento.toml safety_relaxation relax_read_only";

fn git_for(s: &Scratch) -> Git {
    Git::new(s.isolated_git(), Some(s.bare.clone()))
}

fn moved(old: &str, new: &str, name: &str) -> RefUpdate {
    RefUpdate::parse_line(format!("{old} {new} {name}").as_bytes()).unwrap()
}

/// `"<ref> <path> <code> <rule>"` per rejection, in order.
fn rows(r: &[Rejection]) -> Vec<String> {
    r.iter()
        .map(|x| {
            format!(
                "{} {} {} {}",
                String::from_utf8_lossy(x.ref_name()),
                String::from_utf8_lossy(x.path()),
                x.finding().code().as_str(),
                x.finding().rule()
            )
        })
        .collect()
}

/// `text` with its one `from` replaced by `to`; panics if `from` is absent.
fn with(text: &str, from: &str, to: &str) -> String {
    assert!(text.contains(from), "{from:?} missing");
    text.replacen(from, to, 1)
}

fn c1_relaxed() -> String {
    with(
        STRICT,
        "user = \"u1\"\nread_only = true",
        "user = \"u1\"\nread_only = false",
    )
}

fn both_relaxed() -> String {
    with(
        &c1_relaxed(),
        "user = \"u2\"\nread_only = true",
        "user = \"u2\"\nread_only = false",
    )
}

/// The check for kind dbento as `role`, with `default` as the default branch (`None`: unset).
fn scan_dbento(
    s: &Scratch,
    role: Role,
    default: Option<&str>,
    updates: &[RefUpdate],
) -> Vec<String> {
    let env = HookEnv::new(Some("dbento"), false, None)
        .with_role(role)
        .with_default_branch(default.unwrap_or(""));
    rows(&scan(&env, updates, &git_for(s)).unwrap())
}

/// main holds STRICT; `feat` forks with one README commit; then main takes `main_text` as an
/// accepted push. Both are published; the work tree is left on feat. Returns feat's and
/// main's published tips.
fn forked(main_text: &str) -> (Scratch, String, String) {
    let s = Scratch::new();
    s.write("dbento.toml", STRICT.as_bytes());
    s.commit("strict");
    s.publish("main");
    s.branch("feat");
    s.write("README", b"feat\n");
    let feat = s.commit("feat work");
    s.publish("feat");
    s.checkout("main");
    s.write("dbento.toml", main_text.as_bytes());
    let main = s.commit("admin change");
    s.publish("main");
    s.checkout("feat");
    (s, feat, main)
}

#[test]
fn a_writer_merging_main_that_holds_an_admin_relaxation_is_accepted() {
    let (s, old, _) = forked(&c1_relaxed());
    s.merge("main");
    let push = [moved(&old, &s.stage("feat"), "refs/heads/feat")];
    assert_eq!(
        scan_dbento(&s, Role::Write, Some("main"), &push),
        Vec::<String>::new()
    );
}

#[test]
fn a_merge_that_also_adds_a_connection_is_accepted() {
    let (s, old, _) = forked(&c1_relaxed());
    s.write("dbento.toml", format!("{STRICT}{C3}").as_bytes());
    s.commit("add c3");
    s.merge("main");
    let push = [moved(&old, &s.stage("feat"), "refs/heads/feat")];
    assert_eq!(
        scan_dbento(&s, Role::Write, Some("main"), &push),
        Vec::<String>::new()
    );
}

#[test]
fn a_writer_fast_forwarding_a_branch_to_main_is_accepted() {
    let s = Scratch::new();
    s.write("dbento.toml", STRICT.as_bytes());
    let base = s.commit("strict");
    s.publish("main");
    s.branch("feat");
    s.publish("feat");
    s.checkout("main");
    s.write("dbento.toml", c1_relaxed().as_bytes());
    let main = s.commit("admin relaxes c1");
    s.publish("main");
    let push = [moved(&base, &main, "refs/heads/feat")];
    assert_eq!(
        scan_dbento(&s, Role::Write, Some("main"), &push),
        Vec::<String>::new()
    );
}

// Pins from here on: each is refused today and must stay refused.

#[test]
fn a_merge_resolution_relaxing_a_second_connection_is_refused() {
    let (s, old, _) = forked(&c1_relaxed());
    s.merge_no_commit("main");
    s.write("dbento.toml", both_relaxed().as_bytes());
    s.commit("merge main");
    let push = [moved(&old, &s.stage("feat"), "refs/heads/feat")];
    assert_eq!(scan_dbento(&s, Role::Write, Some("main"), &push), [REFUSED]);
}

#[test]
fn merging_an_old_main_commit_whose_relaxation_was_since_tightened_is_refused() {
    let (s, old, relaxed) = forked(&c1_relaxed());
    s.checkout("main");
    s.write("dbento.toml", STRICT.as_bytes());
    s.commit("admin tightens c1");
    s.publish("main");
    s.checkout("feat");
    s.merge(&relaxed);
    let push = [moved(&old, &s.stage("feat"), "refs/heads/feat")];
    assert_eq!(scan_dbento(&s, Role::Write, Some("main"), &push), [REFUSED]);
}

#[test]
fn merging_another_branch_that_holds_an_admin_relaxation_is_refused() {
    let s = Scratch::new();
    s.write("dbento.toml", STRICT.as_bytes());
    s.commit("strict");
    s.publish("main");
    s.branch("feat");
    s.write("README", b"feat\n");
    let old = s.commit("feat work");
    s.publish("feat");
    s.checkout("main");
    s.branch("other");
    s.write("dbento.toml", c1_relaxed().as_bytes());
    s.commit("admin relaxes c1 on other");
    s.publish("other");
    s.checkout("feat");
    s.merge("other");
    let push = [moved(&old, &s.stage("feat"), "refs/heads/feat")];
    assert_eq!(scan_dbento(&s, Role::Write, Some("main"), &push), [REFUSED]);
}

#[test]
fn a_merge_relaxing_another_rule_beside_mains_keeps_every_relaxation() {
    let (s, old, _) = forked(&c1_relaxed());
    s.merge_no_commit("main");
    s.write(
        "dbento.toml",
        with(&c1_relaxed(), "color = \"red\"\n", "").as_bytes(),
    );
    s.commit("merge main");
    let push = [moved(&old, &s.stage("feat"), "refs/heads/feat")];
    // Dropping red also drops its implied write prompt (as in dbento_golden's red cases).
    assert_eq!(
        scan_dbento(&s, Role::Write, Some("main"), &push),
        [
            REFUSED,
            "refs/heads/feat dbento.toml safety_relaxation relax_color",
            "refs/heads/feat dbento.toml safety_relaxation relax_confirm_writes",
        ]
    );
}

#[test]
fn with_no_default_branch_or_a_missing_one_the_refusal_stands() {
    let (s, old, _) = forked(&c1_relaxed());
    s.merge("main");
    let push = [moved(&old, &s.stage("feat"), "refs/heads/feat")];
    assert_eq!(scan_dbento(&s, Role::Write, None, &push), [REFUSED]);
    assert_eq!(
        scan_dbento(&s, Role::Write, Some("trunk"), &push),
        [
            REFUSED,
            "refs/heads/feat / safety_relaxation default_branch_missing"
        ]
    );
}

#[test]
fn one_push_moving_main_with_its_own_relaxation_and_a_branch_refuses_both() {
    let s = Scratch::new();
    s.write("dbento.toml", STRICT.as_bytes());
    let base = s.commit("strict");
    s.publish("main");
    s.branch("feat");
    s.publish("feat");
    s.checkout("main");
    s.write("dbento.toml", c1_relaxed().as_bytes());
    s.commit("writer relaxes c1");
    let new = s.stage("main");
    let push = [
        moved(&base, &new, "refs/heads/main"),
        moved(&base, &new, "refs/heads/feat"),
    ];
    assert_eq!(
        scan_dbento(&s, Role::Write, Some("main"), &push),
        [
            "refs/heads/main dbento.toml safety_relaxation relax_read_only",
            REFUSED
        ]
    );
}
