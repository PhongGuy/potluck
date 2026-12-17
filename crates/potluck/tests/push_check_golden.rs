//! The push check's verdicts over a corpus of mixed pushes: every row in order, its detail and
//! the printed report, plus the fail-closed outcomes. The batched check must reproduce them.

use potluck::role::Role;
use potluck::secret_check::git::{Git, GitCmdError, RefUpdate};
use potluck::secret_check::quiet_rule_panics;
use potluck::secret_check::scan::{HookEnv, Rejection, ScanError, report, scan, scan_with};

use crate::common::scratch::Scratch;
use crate::test_rules::{Act, rules};

const ZERO: &str = "0000000000000000000000000000000000000000";
const AWS: &[u8] = include_bytes!("fixtures/secret-check/bad/aws-access-key.txt");
const PLK: &[u8] = include_bytes!("fixtures/secret-check/bad/potluck-token.txt");
const OVER_CAP: usize = 1024 * 1024 + 1;

fn git_for(s: &Scratch) -> Git {
    Git::new(s.isolated_git(), Some(s.bare.clone()))
}

fn created(tip: &str, name: &str) -> RefUpdate {
    RefUpdate::parse_line(format!("{ZERO} {tip} {name}").as_bytes()).unwrap()
}

fn moved(old: &str, new: &str, name: &str) -> RefUpdate {
    RefUpdate::parse_line(format!("{old} {new} {name}").as_bytes()).unwrap()
}

fn deleted(old: &str, name: &str) -> RefUpdate {
    RefUpdate::parse_line(format!("{old} {ZERO} {name}").as_bytes()).unwrap()
}

/// `"<ref> <path> <code> <rule> <detail or ->"` per rejection, then the report as printed.
fn golden(found: &[Rejection]) -> Vec<String> {
    let mut lines: Vec<String> = found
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
        .collect();
    let mut printed = Vec::new();
    report(found, &mut printed).unwrap();
    lines.push(format!("report {:?}", String::from_utf8(printed).unwrap()));
    lines
}

/// A commit message whose body is `fixture`, trimmed.
fn message(subject: &str, fixture: &[u8]) -> String {
    format!("{subject}\n\n{}", String::from_utf8_lossy(fixture).trim())
}

struct Tags {
    tip: String,
    outer: String,
    inner: String,
    tree_tag: String,
    blob_tag: String,
}

/// Server has `seed`. Staged: `creds` (AWS key in creds.txt, a `.env`) and `notes` (a token in its
/// message) on main and feat; `inner` (token message) on the tip, `outer` on `inner`, a
/// lightweight `light` on the tip, `treetag` on the tip's tree, `blobtag` on the AWS blob.
fn tag_corpus(s: &Scratch) -> Tags {
    s.write("README", b"seed\n");
    s.commit("seed");
    s.publish("main");
    s.write("creds.txt", AWS);
    s.write(".env", b"K=v\n");
    s.commit("creds");
    s.write("notes.txt", b"n\n");
    s.git(Some(&s.work), &["add", "-A"]);
    s.git(
        Some(&s.work),
        &["commit", "-q", "-m", &message("notes", PLK)],
    );
    let tip = s.work_git(&["rev-parse", "HEAD"]);
    s.branch("feat");
    let inner = s.tag_message("inner", &tip, &message("inner", PLK));
    let outer = s.tag("outer", &inner);
    s.git(Some(&s.work), &["tag", "light", &tip]);
    let tree = s.work_git(&["rev-parse", "HEAD^{tree}"]);
    let tree_tag = s.tag("treetag", &tree);
    let blob_tag = s.tag("blobtag", &s.blob("HEAD", "creds.txt"));
    for rev in [
        "main",
        "feat",
        "refs/tags/inner",
        "refs/tags/outer",
        "refs/tags/light",
        "refs/tags/treetag",
        "refs/tags/blobtag",
    ] {
        s.stage(rev);
    }
    Tags {
        tip,
        outer,
        inner,
        tree_tag,
        blob_tag,
    }
}

/// A tag first, then branches and tags sharing its commits.
fn tags_first(t: &Tags) -> Vec<RefUpdate> {
    vec![
        created(&t.outer, "refs/tags/outer"),
        created(&t.tip, "refs/heads/feat"),
        created(&t.tip, "refs/tags/light"),
        created(&t.tip, "refs/heads/main"),
        created(&t.inner, "refs/tags/inner"),
        created(&t.tree_tag, "refs/tags/treetag"),
        created(&t.blob_tag, "refs/tags/blobtag"),
    ]
}

/// The branch first, then the inner tag before the outer one.
fn branch_first(t: &Tags) -> Vec<RefUpdate> {
    vec![
        created(&t.tip, "refs/heads/main"),
        created(&t.inner, "refs/tags/inner"),
        created(&t.outer, "refs/tags/outer"),
        created(&t.tip, "refs/tags/light"),
        created(&t.tip, "refs/heads/feat"),
        created(&t.blob_tag, "refs/tags/blobtag"),
        created(&t.tree_tag, "refs/tags/treetag"),
    ]
}

// CAPTURE
const TAGS_FIRST: &[&str] = &[
    "refs/tags/outer .env secret_env_file env_file -",
    "refs/tags/outer creds.txt secret_pattern aws -",
    "refs/tags/outer / secret_pattern potluck -",
    "refs/tags/outer / secret_pattern potluck -",
    "refs/tags/treetag .env secret_env_file env_file -",
    "refs/tags/blobtag / secret_pattern aws -",
];

// CAPTURE
const BRANCH_FIRST: &[&str] = &[
    "refs/heads/main .env secret_env_file env_file -",
    "refs/heads/main creds.txt secret_pattern aws -",
    "refs/heads/main / secret_pattern potluck -",
    "refs/tags/inner / secret_pattern potluck -",
    "refs/tags/blobtag / secret_pattern aws -",
    "refs/tags/treetag .env secret_env_file env_file -",
];

// CAPTURE
const IMPORTED: &[&str] = &[
    "refs/tags/outer .env secret_env_file env_file -",
    "refs/tags/outer creds.txt secret_pattern aws -",
    "refs/heads/feat .env secret_env_file env_file -",
    "refs/tags/light .env secret_env_file env_file -",
    "refs/heads/main .env secret_env_file env_file -",
    "refs/tags/inner .env secret_env_file env_file -",
    "refs/tags/treetag .env secret_env_file env_file -",
    "refs/tags/blobtag / secret_pattern aws -",
];

/// Every array above is the rows only; the report line is checked against the rows' count.
fn assert_rows(found: &[Rejection], rows: &[&str], what: &str) {
    let got = golden(found);
    let (report_line, got_rows) = got.split_last().unwrap();
    assert_eq!(got_rows, rows, "{what}");
    assert!(report_line.starts_with("report "), "{what}: {report_line}");
    REPORTS.with(|r| r.borrow_mut().push(format!("{what}: {report_line}")));
}

thread_local! {
    static REPORTS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The printed reports of one test, in the order its scans ran.
fn reports() -> Vec<String> {
    REPORTS.with(|r| r.borrow_mut().drain(..).collect())
}

#[test]
fn tags_and_branches_sharing_commits_report_under_the_first_ref_that_brings_them() {
    let s = Scratch::new();
    let t = tag_corpus(&s);
    for role in [Role::Write, Role::Admin] {
        let env = HookEnv::new(None, false, None).with_role(role);
        let found = scan(&env, &tags_first(&t), &git_for(&s)).unwrap();
        assert_rows(&found, TAGS_FIRST, &format!("tags first, {role:?}"));
        let found = scan(&env, &branch_first(&t), &git_for(&s)).unwrap();
        assert_rows(&found, BRANCH_FIRST, &format!("branch first, {role:?}"));
    }
    let imported = HookEnv::new(None, true, None);
    let found = scan(&imported, &tags_first(&t), &git_for(&s)).unwrap();
    assert_rows(&found, IMPORTED, "import");
    // CAPTURE: the printed reports, in scan order.
    assert_eq!(
        reports(),
        vec![
            "tags first, Write: report \"potluck-reject secret_env_file refs/tags/outer .env env_file\\npotluck-reject secret_pattern refs/tags/outer creds.txt aws\\npotluck-reject secret_pattern refs/tags/outer / potluck\\npotluck-reject secret_pattern refs/tags/outer / potluck\\npotluck-reject secret_env_file refs/tags/treetag .env env_file\\npotluck-reject secret_pattern refs/tags/blobtag / aws\\n\"",
            "branch first, Write: report \"potluck-reject secret_env_file refs/heads/main .env env_file\\npotluck-reject secret_pattern refs/heads/main creds.txt aws\\npotluck-reject secret_pattern refs/heads/main / potluck\\npotluck-reject secret_pattern refs/tags/inner / potluck\\npotluck-reject secret_pattern refs/tags/blobtag / aws\\npotluck-reject secret_env_file refs/tags/treetag .env env_file\\n\"",
            "tags first, Admin: report \"potluck-reject secret_env_file refs/tags/outer .env env_file\\npotluck-reject secret_pattern refs/tags/outer creds.txt aws\\npotluck-reject secret_pattern refs/tags/outer / potluck\\npotluck-reject secret_pattern refs/tags/outer / potluck\\npotluck-reject secret_env_file refs/tags/treetag .env env_file\\npotluck-reject secret_pattern refs/tags/blobtag / aws\\n\"",
            "branch first, Admin: report \"potluck-reject secret_env_file refs/heads/main .env env_file\\npotluck-reject secret_pattern refs/heads/main creds.txt aws\\npotluck-reject secret_pattern refs/heads/main / potluck\\npotluck-reject secret_pattern refs/tags/inner / potluck\\npotluck-reject secret_pattern refs/tags/blobtag / aws\\npotluck-reject secret_env_file refs/tags/treetag .env env_file\\n\"",
            "import: report \"potluck-reject secret_env_file refs/tags/outer .env env_file\\npotluck-reject secret_pattern refs/tags/outer creds.txt aws\\npotluck-reject secret_env_file refs/heads/feat .env env_file\\npotluck-reject secret_env_file refs/tags/light .env env_file\\npotluck-reject secret_env_file refs/heads/main .env env_file\\npotluck-reject secret_env_file refs/tags/inner .env env_file\\npotluck-reject secret_env_file refs/tags/treetag .env env_file\\npotluck-reject secret_pattern refs/tags/blobtag / aws\\n\"",
        ]
    );
}

/// Nothing published. main: root (format.t "1", a.t "x", README), side branch adds s.t, main
/// edits a.t, merges side, drops a.t, re-adds the root's a.t blob. Branches off main: nofmt
/// (format.t removed), dirfmt (format.t a directory), bigfmt (format.t over the cap). orphan:
/// a second root with format.t "2" and o.t.
fn history_corpus(s: &Scratch) -> Vec<RefUpdate> {
    s.write("format.t", b"1\n");
    s.write("a.t", b"x\n");
    s.write("README", b"r\n");
    s.commit("root");
    s.branch("side");
    s.write("s.t", b"s\n");
    s.commit("side");
    s.checkout("main");
    s.write("a.t", b"y\n");
    s.commit("edit");
    s.merge("side");
    s.remove("a.t");
    s.commit("drop");
    s.write("a.t", b"x\n");
    s.commit("readd");
    s.branch("nofmt");
    s.remove("format.t");
    s.commit("nofmt");
    s.checkout("main");
    s.branch("dirfmt");
    s.remove("format.t");
    s.write("format.t/inner", b"1\n");
    s.commit("dirfmt");
    s.checkout("main");
    s.branch("bigfmt");
    s.write("format.t", &vec![b'1'; OVER_CAP]);
    s.commit("bigfmt");
    s.git(Some(&s.work), &["checkout", "-q", "--orphan", "orphan"]);
    s.git(Some(&s.work), &["rm", "-rfq", "."]);
    s.write("format.t", b"2\n");
    s.write("o.t", b"o\n");
    s.commit("orphan root");
    ["main", "side", "nofmt", "dirfmt", "bigfmt", "orphan"]
        .iter()
        .map(|b| created(&s.stage(b), &format!("refs/heads/{b}")))
        .collect()
}

// CAPTURE. Invariants the capture must keep: main carries a `plain` row per (blob, path) its new
// commits add or change (README included: every fresh blob is checked), each once; nofmt, dirfmt, bigfmt and orphan each end
// with `format.t format_unsupported format_unsupported`; bigfmt also has `format.t ... plain`
// (the kind's check on an over-cap blob); orphan has `o.t` and `format.t` plain rows.
const HISTORY: &[&str] = &[
    "refs/heads/main a.t secret_value plain -",
    "refs/heads/main a.t secret_value plain -",
    "refs/heads/main s.t secret_value plain -",
    "refs/heads/main README secret_value plain -",
    "refs/heads/main format.t secret_value plain -",
    "refs/heads/nofmt format.t format_unsupported format_unsupported -",
    "refs/heads/dirfmt format.t/inner secret_value plain -",
    "refs/heads/dirfmt format.t format_unsupported format_unsupported -",
    "refs/heads/bigfmt format.t secret_value plain -",
    "refs/heads/bigfmt format.t format_unsupported format_unsupported -",
    "refs/heads/orphan format.t secret_value plain -",
    "refs/heads/orphan o.t secret_value plain -",
    "refs/heads/orphan format.t format_unsupported format_unsupported -",
];

#[test]
fn history_merges_roots_and_format_files_are_judged_per_ref() {
    let s = Scratch::new();
    let updates = history_corpus(&s);
    let env = HookEnv::new(Some("test"), false, None).with_role(Role::Write);
    let found = scan_with(&env, Some(&rules(Act::Plain)), &updates, &git_for(&s)).unwrap();
    assert_rows(&found, HISTORY, "history");
    let quiet = scan_with(&env, Some(&rules(Act::Relax)), &updates, &git_for(&s)).unwrap();
    let formats: Vec<&str> = [
        "refs/heads/nofmt format.t format_unsupported format_unsupported -",
        "refs/heads/dirfmt format.t format_unsupported format_unsupported -",
        "refs/heads/bigfmt format.t format_unsupported format_unsupported -",
        "refs/heads/orphan format.t format_unsupported format_unsupported -",
    ]
    .to_vec();
    assert_rows(&quiet, &formats, "format only");
    // CAPTURE: the printed reports, in scan order.
    assert_eq!(
        reports(),
        vec![
            "history: report \"potluck-reject secret_value refs/heads/main a.t plain\\npotluck-reject secret_value refs/heads/main a.t plain\\npotluck-reject secret_value refs/heads/main s.t plain\\npotluck-reject secret_value refs/heads/main README plain\\npotluck-reject secret_value refs/heads/main format.t plain\\npotluck-reject format_unsupported refs/heads/nofmt format.t format_unsupported\\npotluck-reject secret_value refs/heads/dirfmt format.t/inner plain\\npotluck-reject format_unsupported refs/heads/dirfmt format.t format_unsupported\\npotluck-reject secret_value refs/heads/bigfmt format.t plain\\npotluck-reject format_unsupported refs/heads/bigfmt format.t format_unsupported\\npotluck-reject secret_value refs/heads/orphan format.t plain\\npotluck-reject secret_value refs/heads/orphan o.t plain\\npotluck-reject format_unsupported refs/heads/orphan format.t format_unsupported\\n\"",
            "format only: report \"potluck-reject format_unsupported refs/heads/nofmt format.t format_unsupported\\npotluck-reject format_unsupported refs/heads/dirfmt format.t format_unsupported\\npotluck-reject format_unsupported refs/heads/bigfmt format.t format_unsupported\\npotluck-reject format_unsupported refs/heads/orphan format.t format_unsupported\\n\"",
        ]
    );
}

// CAPTURE
const PROTECT_ALL: &[&str] = &[
    "refs/heads/feat / safety_relaxation force_push -",
    "refs/tags/old / safety_relaxation tag_move -",
    "refs/tags/gone / safety_relaxation tag_delete -",
    "refs/notes/x / safety_relaxation ref_namespace -",
];

// CAPTURE
const PROTECT_MAIN: &[&str] = &[
    "refs/tags/old / safety_relaxation tag_move -",
    "refs/tags/gone / safety_relaxation tag_delete -",
    "refs/notes/x / safety_relaxation ref_namespace -",
];

#[test]
fn moves_deletes_and_foreign_refs_are_protected_for_writers_only() {
    let s = Scratch::new();
    s.write("README", b"seed\n");
    let seed = s.commit("seed");
    s.publish("main");
    s.bare_git(&["update-ref", "refs/heads/feat", &seed]);
    let old_tag = s.tag("old", &seed);
    s.bare_git(&[
        "fetch",
        "-q",
        "--no-tags",
        s.work.to_str().unwrap(),
        "+refs/tags/old:refs/tags/old",
    ]);
    s.bare_git(&["update-ref", "refs/tags/gone", &seed]);
    s.write("README", b"seed\nmore\n");
    let next = s.stage_commit("next");
    s.git(Some(&s.work), &["checkout", "-q", "--orphan", "unrelated"]);
    s.write("other.txt", b"o\n");
    let unrelated = s.commit("unrelated");
    s.stage("unrelated");
    let updates = vec![
        moved(&seed, &next, "refs/heads/main"),
        moved(&seed, &unrelated, "refs/heads/feat"),
        moved(&old_tag, &next, "refs/tags/old"),
        deleted(&seed, "refs/tags/gone"),
        created(&next, "refs/notes/x"),
    ];
    let writer = |branch: &str| {
        HookEnv::new(None, false, None)
            .with_role(Role::Write)
            .with_default_branch(branch)
    };
    let found = scan(&writer(""), &updates, &git_for(&s)).unwrap();
    assert_rows(&found, PROTECT_ALL, "every branch protected");
    let found = scan(&writer("main"), &updates, &git_for(&s)).unwrap();
    assert_rows(&found, PROTECT_MAIN, "main protected");
    let admin = writer("main").with_role(Role::Admin);
    assert_rows(&scan(&admin, &updates, &git_for(&s)).unwrap(), &[], "admin");
    // CAPTURE: the printed reports, in scan order.
    assert_eq!(
        reports(),
        vec![
            "every branch protected: report \"potluck-reject safety_relaxation refs/heads/feat / force_push\\npotluck-reject safety_relaxation refs/tags/old / tag_move\\npotluck-reject safety_relaxation refs/tags/gone / tag_delete\\npotluck-reject safety_relaxation refs/notes/x / ref_namespace\\n\"",
            "main protected: report \"potluck-reject safety_relaxation refs/tags/old / tag_move\\npotluck-reject safety_relaxation refs/tags/gone / tag_delete\\npotluck-reject safety_relaxation refs/notes/x / ref_namespace\\n\"",
            "admin: report \"\"",
        ]
    );
}

/// A git that exits 2 for `sub` and is the isolated git otherwise.
fn failing_git(s: &Scratch, sub: &str) -> Git {
    let iso = s.isolated_git();
    let script = s.script(
        &format!("fail-{sub}"),
        &format!(
            "if [ \"$1\" = {sub} ]; then cat >/dev/null; echo broken >&2; exit 2; fi\nexec '{}' \"$@\"\n",
            iso.display()
        ),
    );
    Git::new(script, Some(s.bare.clone()))
}

#[test]
fn every_single_failure_still_refuses_with_its_own_reason() {
    quiet_rule_panics();
    let s = Scratch::new();
    s.write("README", b"seed\n");
    s.commit("seed");
    s.publish("main");
    s.write("p.t", b"p\n");
    let tip = s.stage_commit("p");
    let env = HookEnv::new(None, false, None);

    // An object the server does not hold, after a clean ref, fails at its peel.
    let missing = [
        created(&tip, "refs/heads/main"),
        created(&"b".repeat(40), "refs/heads/x"),
    ];
    let err = scan(&env, &missing, &git_for(&s)).unwrap_err();
    assert!(
        matches!(
            err,
            ScanError::Git(GitCmdError::Output {
                subcommand: "cat-file",
                ..
            })
        ),
        "{err:?}"
    );

    // One failing git subcommand at a time: the refusal names it.
    let main = [created(&tip, "refs/heads/main")];
    for sub in ["cat-file", "rev-list", "diff-tree"] {
        let err = scan(&env, &main, &failing_git(&s, sub)).unwrap_err();
        assert!(
            matches!(&err, ScanError::Git(GitCmdError::Failed { subcommand, .. }) if *subcommand == sub),
            "{sub}: {err:?}"
        );
    }

    // A rule set that panics on the pushed path fails closed as a rules failure.
    let kind = HookEnv::new(Some("test"), false, None);
    let err = scan_with(
        &kind,
        Some(&rules(Act::PanicInPathRule)),
        &main,
        &git_for(&s),
    )
    .unwrap_err();
    assert!(matches!(err, ScanError::Rules), "{err:?}");
}

/// A git that exits 2 for `cat-file --batch` only and is the isolated git otherwise.
fn failing_batch_git(s: &Scratch) -> Git {
    let iso = s.isolated_git();
    let script = s.script(
        "fail-batch",
        &format!(
            "if [ \"$1\" = cat-file ] && [ \"$2\" = --batch ]; then cat >/dev/null; echo broken >&2; exit 2; fi\nexec '{}' \"$@\"\n",
            iso.display()
        ),
    );
    Git::new(script, Some(s.bare.clone()))
}

fn assert_failed(err: &ScanError, sub: &str, what: &str) {
    assert!(
        matches!(err, ScanError::Git(GitCmdError::Failed { subcommand, .. }) if *subcommand == sub),
        "{what}: {err:?}"
    );
}

#[test]
fn a_later_failing_git_call_still_refuses_with_its_own_reason() {
    let s = Scratch::new();
    s.write("README", b"seed\n");
    let seed = s.commit("seed");
    s.publish("main");
    s.write("p.t", b"p\n");
    s.write("format.t", b"1\n");
    let tip = s.stage_commit("p");
    let tree = s.work_git(&["rev-parse", "HEAD^{tree}"]);
    let tree_tag = s.tag("treetag", &tree);
    let tag = s.tag("annotated", &seed);
    s.stage("refs/tags/treetag");
    s.stage("refs/tags/annotated");
    let main = [created(&tip, "refs/heads/main")];
    let plain = HookEnv::new(None, false, None);

    // Listing a tree fails in import mode and for a tag that points at a tree.
    let ls_tree = failing_git(&s, "ls-tree");
    let imported = HookEnv::new(None, true, None);
    let err = scan(&imported, &main, &ls_tree).unwrap_err();
    assert_failed(&err, "ls-tree", "import");
    let err = scan(&plain, &[created(&tree_tag, "refs/tags/treetag")], &ls_tree).unwrap_err();
    assert_failed(&err, "ls-tree", "tree tag");

    // Reading objects fails after every peel has succeeded: a new blob, and the message of
    // a tag on a published commit, the tag object being the push's only new object.
    let batch = failing_batch_git(&s);
    let err = scan(&plain, &main, &batch).unwrap_err();
    assert_failed(&err, "cat-file", "new blob");
    let err = scan(&plain, &[created(&tag, "refs/tags/annotated")], &batch).unwrap_err();
    assert_failed(&err, "cat-file", "annotated tag");
}

/// A git that saves each `cat-file` call's stdin and exits 2 when it holds `needle` (and,
/// with `mode` set, only for that mode); every other call reaches the isolated git unchanged.
fn failing_git_on_input(s: &Scratch, name: &str, mode: Option<&str>, needle: &str) -> Git {
    let iso = s.isolated_git();
    let dir = s.dir.path().display();
    let mode = mode.map_or(String::new(), |m| format!(" && [ \"$2\" = {m} ]"));
    let script = s.script(
        name,
        &format!(
            "if [ \"$1\" = cat-file ]; then\n  in='{dir}/{name}-in-'$$\n  cat >\"$in\"\n  if grep -qF '{needle}' \"$in\"{mode}; then echo broken >&2; exit 2; fi\n  exec '{iso}' \"$@\" <\"$in\"\nfi\nexec '{iso}' \"$@\"\n",
            iso = iso.display()
        ),
    );
    Git::new(script, Some(s.bare.clone()))
}

#[test]
fn a_failing_format_file_lookup_or_read_still_refuses() {
    let s = Scratch::new();
    s.write("README", b"seed\n");
    s.write("format.t", b"1\n");
    s.commit("seed");
    s.publish("main");
    let format_blob = s.blob("HEAD", "format.t");
    s.branch("feat");
    s.write("README", b"seed\nmore\n");
    let tip = s.commit("readme only");
    s.stage("feat");
    // A created ref is judged on its format file even when the push leaves that file as is.
    let feat = [created(&tip, "refs/heads/feat")];
    let kind = HookEnv::new(Some("test"), false, None);
    let relax = rules(Act::Relax);
    assert_rows(
        &scan_with(&kind, Some(&relax), &feat, &git_for(&s)).unwrap(),
        &[],
        "clean",
    );

    let lookup = failing_git_on_input(&s, "fail-lookup", None, ":format.t");
    let err = scan_with(&kind, Some(&relax), &feat, &lookup).unwrap_err();
    assert_failed(&err, "cat-file", "format lookup");
    let read = failing_git_on_input(&s, "fail-read", Some("--batch"), &format_blob);
    let err = scan_with(&kind, Some(&relax), &feat, &read).unwrap_err();
    assert_failed(&err, "cat-file", "format read");
}
