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
