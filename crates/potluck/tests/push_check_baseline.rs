//! The tip pass's second baseline: a branch change that relaxes nothing compared with the
//! default branch is not refused, judged by the pinned dbento rules.

use std::path::Path;

use potluck::role::Role;
use potluck::secret_check::git::{Git, RefUpdate};
use potluck::secret_check::scan::{
    HookEnv, Rejection, ScanError, accepted_relaxations, scan, scan_with,
};

use crate::common::scratch::Scratch;
use crate::test_rules::{Act, rules};

const STRICT: &str = "dbento = 1\n\n[connections.c1]\nengine = \"postgres\"\nhost = \"db1.example.com\"\ndatabase = \"app\"\nuser = \"u1\"\nread_only = true\n\n[connections.c2]\nengine = \"postgres\"\nhost = \"db2.example.com\"\ndatabase = \"app\"\nuser = \"u2\"\nread_only = true\ncolor = \"red\"\n";
const C3: &str = "\n[connections.c3]\nengine = \"sqlite\"\npath = \"c3.db\"\n";
const REFUSED: &str = "refs/heads/feat dbento.toml safety_relaxation relax_read_only";
const ZERO: &str = "0000000000000000000000000000000000000000";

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

// Pins from here on: each must stay refused.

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

/// a.t "strict" on main; feat forks with b.txt; main then takes a.t "relaxed" as an accepted
/// push; feat merges main. Returns feat's published tip, main's tip and the staged merge.
fn relaxed_main_merged() -> (Scratch, String, String, String) {
    let s = Scratch::new();
    s.write("a.t", b"strict\n");
    s.commit("strict");
    s.publish("main");
    s.branch("feat");
    s.write("b.txt", b"b\n");
    let old = s.commit("feat work");
    s.publish("feat");
    s.checkout("main");
    s.write("a.t", b"relaxed\n");
    let main = s.commit("admin relaxes");
    s.publish("main");
    s.checkout("feat");
    s.merge("main");
    let new = s.stage("feat");
    (s, old, main, new)
}

fn scan_test(
    act: Act,
    role: Role,
    git: &Git,
    updates: &[RefUpdate],
) -> Result<Vec<String>, ScanError> {
    let env = HookEnv::new(None, false, None)
        .with_role(role)
        .with_default_branch("main");
    scan_with(&env, Some(&rules(act)), updates, git).map(|r| rows(&r))
}

/// A git that logs each argv to `log`, then runs the isolated git.
fn counting_git(s: &Scratch, log: &Path) -> Git {
    let script = s.script(
        "counting-git",
        &format!(
            "printf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
            log.display(),
            s.isolated_git().display()
        ),
    );
    Git::new(script, Some(s.bare.clone()))
}

fn spawns(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .map(|t| t.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

/// A git that exits 128 when its argv matches the shell `pattern`, else runs the isolated git.
fn failing_git(s: &Scratch, pattern: &str) -> Git {
    let script = s.script(
        "failing-git",
        &format!(
            "case \"$*\" in {pattern}) echo refused >&2; exit 128;; esac\nexec '{}' \"$@\"\n",
            s.isolated_git().display()
        ),
    );
    Git::new(script, Some(s.bare.clone()))
}

/// `counting_git` that also logs each `^{commit}` line fed to `cat-file --batch-check` as
/// `lookup <line>`, right after that spawn's argv line.
fn lookup_git(s: &Scratch, log: &Path) -> Git {
    let script = s.script(
        "lookup-git",
        &format!(
            "printf '%s\\n' \"$*\" >> '{log}'\nif [ \"$*\" = 'cat-file --batch-check' ]; then\n  in='{dir}/lookup-in-'$$\n  cat >\"$in\"\n  grep '\\^{{commit}}$' \"$in\" | sed 's/^/lookup /' >> '{log}'\n  exec '{iso}' \"$@\" <\"$in\"\nfi\nexec '{iso}' \"$@\"\n",
            log = log.display(),
            dir = s.dir.path().display(),
            iso = s.isolated_git().display()
        ),
    );
    Git::new(script, Some(s.bare.clone()))
}

/// A git that asks for the tree wherever the check asks for a commit, so the lookup's reply is
/// a well-formed line of the wrong type; every other call is unchanged.
fn odd_lookup_git(s: &Scratch) -> Git {
    let iso = s.isolated_git();
    let script = s.script(
        "odd-lookup-git",
        &format!(
            "if [ \"$*\" = 'cat-file --batch-check' ]; then sed 's/\\^{{commit}}$/^{{tree}}/' | '{iso}' \"$@\"; exit $?; fi\nexec '{iso}' \"$@\"\n",
            iso = iso.display()
        ),
    );
    Git::new(script, Some(s.bare.clone()))
}

const RELAX_FEAT: &str = "refs/heads/feat a.t safety_relaxation relax_test";

#[test]
fn a_relaxation_already_on_main_is_dropped_but_another_code_at_that_path_is_kept() {
    let (s, old, _, new) = relaxed_main_merged();
    let push = [moved(&old, &new, "refs/heads/feat")];
    assert_eq!(
        scan_test(Act::PlainAndRelax, Role::Write, &git_for(&s), &push).unwrap(),
        ["refs/heads/feat a.t secret_value plain"]
    );
    assert_eq!(
        scan_test(Act::Relax, Role::Write, &git_for(&s), &push).unwrap(),
        Vec::<String>::new()
    );
}

#[test]
fn a_git_failure_in_the_baseline_diff_fails_the_check() {
    let (s, old, main, new) = relaxed_main_merged();
    let push = [moved(&old, &new, "refs/heads/feat")];
    let git = failing_git(&s, &format!("diff-tree*{main}*"));
    let got = scan_test(Act::Relax, Role::Write, &git, &push);
    assert!(matches!(got, Err(ScanError::Git(_))), "{got:?}");
}

#[test]
fn a_failing_default_branch_lookup_fails_the_check() {
    let (s, old, _, new) = relaxed_main_merged();
    let push = [moved(&old, &new, "refs/heads/feat")];
    let got = scan_test(Act::Relax, Role::Write, &odd_lookup_git(&s), &push);
    assert!(matches!(got, Err(ScanError::Git(_))), "{got:?}");
}

#[test]
fn a_default_branch_that_is_not_a_commit_keeps_the_refusal() {
    let (s, old, _, new) = relaxed_main_merged();
    let push = [moved(&old, &new, "refs/heads/feat")];
    // With main a commit the baseline drops the relaxation, so the refusal below is the tree's doing.
    assert_eq!(
        scan_test(Act::Relax, Role::Write, &git_for(&s), &push).unwrap(),
        Vec::<String>::new()
    );
    let tree = s.bare_git(&["rev-parse", "main^{tree}"]);
    std::fs::write(s.bare.join("refs/heads/main"), format!("{}\n", tree.trim())).unwrap();
    assert_eq!(
        scan_test(Act::Relax, Role::Write, &git_for(&s), &push).unwrap(),
        [RELAX_FEAT]
    );
}

#[test]
fn the_default_branch_itself_is_judged_against_its_old_tip_only() {
    let s = Scratch::new();
    s.write("a.t", b"strict\n");
    let base = s.commit("strict");
    s.publish("main");
    s.write("a.t", b"relaxed\n");
    s.commit("writer relaxes");
    let new = s.stage("main");
    let log = s.dir.path().join("spawns.log");
    let push = [moved(&base, &new, "refs/heads/main")];
    assert_eq!(
        scan_test(Act::Relax, Role::Write, &counting_git(&s, &log), &push).unwrap(),
        ["refs/heads/main a.t safety_relaxation relax_test"]
    );
    assert!(
        !spawns(&log).iter().any(|l| l.starts_with("rev-parse")),
        "{:?}",
        spawns(&log)
    );
}

#[test]
fn a_push_without_a_relaxation_finding_or_by_an_admin_starts_no_baseline_git() {
    let (s, old, _, new) = relaxed_main_merged();
    let push = [moved(&old, &new, "refs/heads/feat")];
    let log = s.dir.path().join("admin.log");
    assert_eq!(
        scan_test(Act::Relax, Role::Admin, &counting_git(&s, &log), &push).unwrap(),
        Vec::<String>::new()
    );
    assert!(
        !spawns(&log).iter().any(|l| l.starts_with("rev-parse")),
        "{:?}",
        spawns(&log)
    );
    s.write("a.t", b"strict two\n");
    s.commit("tighten wording");
    let quiet = s.stage("feat");
    let log = s.dir.path().join("quiet.log");
    let push = [moved(&old, &quiet, "refs/heads/feat")];
    let found = scan_test(Act::Relax, Role::Write, &counting_git(&s, &log), &push).unwrap();
    assert_eq!(found, Vec::<String>::new());
    assert!(
        !spawns(&log).iter().any(|l| l.starts_with("rev-parse")),
        "{:?}",
        spawns(&log)
    );
}

#[test]
fn two_branches_merging_main_look_the_default_branch_up_once() {
    let (s, old, main, new) = relaxed_main_merged();
    s.bare_git(&["update-ref", "refs/heads/feat2", &old]);
    let push = [
        moved(&old, &new, "refs/heads/feat"),
        moved(&old, &new, "refs/heads/feat2"),
    ];
    let log = s.dir.path().join("two.log");
    let found = scan_test(Act::Relax, Role::Write, &lookup_git(&s, &log), &push).unwrap();
    assert_eq!(found, Vec::<String>::new());
    let lines = spawns(&log);
    assert!(
        !lines.iter().any(|l| l.starts_with("rev-parse")),
        "{lines:?}"
    );
    // The lookup rides on the peel call, which is the scan's first git child.
    assert_eq!(lines[0], "cat-file --batch-check", "{lines:?}");
    assert_eq!(lines[1], "lookup refs/heads/main^{commit}", "{lines:?}");
    assert_eq!(
        lines.iter().filter(|l| l.starts_with("lookup ")).count(),
        1,
        "{lines:?}"
    );
    let baseline = format!("diff-tree -r -z {main} ");
    assert_eq!(
        lines.iter().filter(|l| l.starts_with(&baseline)).count(),
        2,
        "{lines:?}"
    );
}

fn created(tip: &str, name: &str) -> RefUpdate {
    moved(ZERO, tip, name)
}

/// main holds STRICT and is published; the work tree stays on main.
fn strict_main() -> (Scratch, String) {
    let s = Scratch::new();
    s.write("dbento.toml", STRICT.as_bytes());
    let base = s.commit("strict");
    s.publish("main");
    (s, base)
}

#[test]
fn a_writer_creating_a_branch_that_relaxes_a_connection_is_refused() {
    let (s, _) = strict_main();
    s.branch("feat");
    s.write("dbento.toml", c1_relaxed().as_bytes());
    s.commit("relax c1");
    let push = [created(&s.stage("feat"), "refs/heads/feat")];
    assert_eq!(scan_dbento(&s, Role::Write, Some("main"), &push), [REFUSED]);
    assert_eq!(
        scan_dbento(&s, Role::Admin, Some("main"), &push),
        Vec::<String>::new()
    );
}

#[test]
fn a_branch_created_at_another_branchs_admin_relaxed_tip_is_refused() {
    let (s, _) = strict_main();
    s.branch("other");
    s.write("dbento.toml", c1_relaxed().as_bytes());
    let other = s.commit("admin relaxes c1 on other");
    s.publish("other");
    let push = [created(&other, "refs/heads/feat")];
    assert_eq!(scan_dbento(&s, Role::Write, Some("main"), &push), [REFUSED]);
}

#[test]
fn a_branch_created_at_an_old_main_before_a_tightening_is_refused() {
    let (s, _) = strict_main();
    s.write("dbento.toml", c1_relaxed().as_bytes());
    let relaxed = s.commit("admin relaxes c1");
    s.publish("main");
    s.write("dbento.toml", STRICT.as_bytes());
    s.commit("admin tightens c1");
    s.publish("main");
    let push = [created(&relaxed, "refs/heads/feat")];
    assert_eq!(scan_dbento(&s, Role::Write, Some("main"), &push), [REFUSED]);
}

#[test]
fn one_push_moving_main_and_creating_a_branch_judges_the_branch_against_the_old_main() {
    let (s, base) = strict_main();
    s.write("dbento.toml", c1_relaxed().as_bytes());
    let new = s.stage_commit("writer relaxes c1");
    let push = [
        moved(&base, &new, "refs/heads/main"),
        created(&new, "refs/heads/feat"),
    ];
    assert_eq!(
        scan_dbento(&s, Role::Write, Some("main"), &push),
        [
            "refs/heads/main dbento.toml safety_relaxation relax_read_only",
            REFUSED
        ]
    );
}

#[test]
fn main_claimed_as_created_while_it_exists_is_read_from_the_repository() {
    let (s, _) = strict_main();
    s.write("dbento.toml", c1_relaxed().as_bytes());
    let new = s.stage_commit("relax c1");
    let push = [
        created(&new, "refs/heads/main"),
        created(&new, "refs/heads/feat"),
    ];
    assert_eq!(scan_dbento(&s, Role::Write, Some("main"), &push), [REFUSED]);
}

// Pins from here on: each passes today and must keep passing.

#[test]
fn a_branch_at_mains_tip_or_a_tag_on_a_relaxed_commit_is_accepted() {
    let (s, base) = strict_main();
    s.write("dbento.toml", c1_relaxed().as_bytes());
    let relaxed = s.stage_commit("relax c1");
    let push = [
        created(&base, "refs/heads/feat"),
        created(&relaxed, "refs/tags/v1"),
    ];
    assert_eq!(
        scan_dbento(&s, Role::Write, Some("main"), &push),
        Vec::<String>::new()
    );
}

#[test]
fn with_main_missing_a_push_creating_main_and_a_branch_is_accepted() {
    let s = Scratch::new();
    s.write("dbento.toml", c1_relaxed().as_bytes());
    let new = s.stage_commit("relaxed from the start");
    let push = [
        created(&new, "refs/heads/main"),
        created(&new, "refs/heads/feat"),
    ];
    assert_eq!(
        scan_dbento(&s, Role::Write, Some("main"), &push),
        Vec::<String>::new()
    );
}

/// a.t "strict" on main; `side` holds a.t "relaxed"; both published. Returns side's tip.
fn relaxed_side() -> (Scratch, String) {
    let s = Scratch::new();
    s.write("a.t", b"strict\n");
    s.commit("strict");
    s.publish("main");
    s.branch("side");
    s.write("a.t", b"relaxed\n");
    let side = s.commit("relaxed side");
    s.publish("side");
    (s, side)
}

#[test]
fn a_created_branch_keeps_only_the_relaxations_of_its_judgment() {
    let (s, side) = relaxed_side();
    let branch = [created(&side, "refs/heads/feat")];
    assert_eq!(
        scan_test(Act::PlainAndRelax, Role::Write, &git_for(&s), &branch).unwrap(),
        [RELAX_FEAT]
    );
    let tag = [created(&side, "refs/tags/v1")];
    assert_eq!(
        scan_test(Act::Relax, Role::Write, &git_for(&s), &tag).unwrap(),
        Vec::<String>::new()
    );
}

#[test]
fn a_git_failure_in_the_created_branch_diff_fails_the_check() {
    let (s, side) = relaxed_side();
    let push = [created(&side, "refs/heads/feat")];
    let git = failing_git(&s, "\"diff-tree -r -z --stdin\"");
    let got = scan_test(Act::Relax, Role::Write, &git, &push);
    assert!(matches!(got, Err(ScanError::Git(_))), "{got:?}");
}

#[test]
fn a_rule_panic_in_the_created_branch_judgment_fails_the_check() {
    let (s, side) = relaxed_side();
    let push = [created(&side, "refs/heads/feat")];
    let got = scan_test(Act::Panic, Role::Write, &git_for(&s), &push);
    assert!(matches!(got, Err(ScanError::Rules)), "{got:?}");
}

fn accepted(s: &Scratch, default: Option<&str>, updates: &[RefUpdate]) -> Vec<String> {
    rows(&accepted_relaxations(&rules(Act::Relax), default, updates, &git_for(s)).unwrap())
}

#[test]
fn an_admin_merging_mains_relaxation_into_a_branch_is_not_logged() {
    let (s, old, _, new) = relaxed_main_merged();
    s.bare_git(&["update-ref", "refs/heads/feat", &new]);
    let push = [moved(&old, &new, "refs/heads/feat")];
    assert_eq!(accepted(&s, Some("main"), &push), Vec::<String>::new());
    assert_eq!(accepted(&s, None, &push), [RELAX_FEAT]);
}

#[test]
fn an_admin_relaxing_a_branch_or_creating_a_relaxed_one_is_logged() {
    let s = Scratch::new();
    s.write("a.t", b"strict\n");
    let base = s.commit("strict");
    s.publish("main");
    s.branch("feat");
    s.write("a.t", b"relaxed\n");
    let relaxed = s.commit("admin relaxes");
    s.publish("feat");
    let moved_feat = [moved(&base, &relaxed, "refs/heads/feat")];
    assert_eq!(accepted(&s, Some("main"), &moved_feat), [RELAX_FEAT]);
    let created_feat = [created(&relaxed, "refs/heads/feat")];
    assert_eq!(accepted(&s, Some("main"), &created_feat), [RELAX_FEAT]);
    assert_eq!(
        accepted(&s, Some("main"), &[created(&relaxed, "refs/tags/v1")]),
        Vec::<String>::new()
    );
    let text = crate::logs::captured_logs(|| {
        potluck::secret_check::log_accepted_relaxations(
            7,
            "alice",
            None,
            &rules(Act::Relax),
            Some("main"),
            &created_feat,
            &git_for(&s),
        );
    });
    let line = text
        .lines()
        .find(|l| l.contains("safety relaxation accepted"))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(
        line.contains("refs/heads/feat") && line.contains("relax_test"),
        "{line}"
    );
}

#[test]
fn the_recheck_takes_mains_old_value_from_the_push_and_none_for_a_created_main() {
    let s = Scratch::new();
    s.write("a.t", b"strict\n");
    let base = s.commit("strict");
    s.publish("main");
    s.write("a.t", b"relaxed\n");
    let relaxed = s.commit("admin relaxes");
    s.publish("main");
    let push = [
        moved(&base, &relaxed, "refs/heads/main"),
        created(&relaxed, "refs/heads/copy"),
    ];
    assert_eq!(
        accepted(&s, Some("main"), &push),
        [
            "refs/heads/main a.t safety_relaxation relax_test",
            "refs/heads/copy a.t safety_relaxation relax_test",
        ]
    );
    let push = [
        created(&relaxed, "refs/heads/main"),
        created(&relaxed, "refs/heads/copy"),
    ];
    assert_eq!(accepted(&s, Some("main"), &push), Vec::<String>::new());
}

#[test]
fn a_main_without_a_readable_dbento_toml_is_no_baseline_so_the_writer_is_accepted() {
    for main_text in [None, Some("this is not toml [[[\n")] {
        let s = Scratch::new();
        s.write("README", b"r\n");
        if let Some(text) = main_text {
            s.write("dbento.toml", text.as_bytes());
        }
        s.commit("main");
        s.publish("main");
        s.branch("feat");
        s.write("dbento.toml", STRICT.as_bytes());
        let old = s.commit("strict on feat");
        s.publish("feat");
        s.write("dbento.toml", c1_relaxed().as_bytes());
        let new = s.commit("writer relaxes c1");
        s.stage("feat");
        let moved_feat = [moved(&old, &new, "refs/heads/feat")];
        let created_fresh = [created(&new, "refs/heads/fresh")];
        assert_eq!(
            scan_dbento(&s, Role::Write, Some("main"), &moved_feat),
            Vec::<String>::new(),
            "{main_text:?}"
        );
        assert_eq!(
            scan_dbento(&s, Role::Write, Some("main"), &created_fresh),
            Vec::<String>::new(),
            "{main_text:?}"
        );
        // Without a default branch the same move relaxes c1, so the case is a real relaxation.
        assert_eq!(
            scan_dbento(&s, Role::Write, None, &moved_feat),
            [REFUSED],
            "{main_text:?}"
        );
    }
}
