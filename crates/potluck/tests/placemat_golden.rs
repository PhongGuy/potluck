//! The exact bytes the hook prints for a placemat workspace, judged by the pinned
//! `placemat-rules`: its marker, its board header and version, and its encoded-payload rule.

use std::io::Write;
use std::process::{Output, Stdio};

use crate::common::potluck;
use crate::common::scratch::Scratch;

const ZERO: &str = "0000000000000000000000000000000000000000";
const MARKER: &[u8] = b"placemat-workspace version=1\n";
const BOARD: &[u8] = b"placemat-board version=1\nnode \"a\" x=1 y=2\n";

/// The hook as git runs it for a write-role pusher on a placemat workspace.
fn run_hook(s: &Scratch, stdin: &str) -> Output {
    let mut child = potluck()
        .args(["hook", "pre-receive"])
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", s.dir.path())
        .env("GIT_DIR", &s.bare)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("POTLUCK_GIT", "git")
        .env("POTLUCK_KIND", "placemat")
        .env("POTLUCK_ROLE", "write")
        .current_dir(s.dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

/// A server whose `main` holds the seed marker, and a pushed commit on top writing `files`.
fn push_onto_seed(files: &[(&str, &[u8])]) -> Output {
    let s = Scratch::new();
    s.write("placemat.kdl", MARKER);
    let old = s.commit("base");
    s.publish("main");
    for (path, bytes) in files {
        s.write(path, bytes);
    }
    let new = s.stage_commit("change");
    run_hook(&s, &format!("{old} {new} refs/heads/main\n"))
}

fn stderr(out: &Output) -> String {
    String::from_utf8(out.stderr.clone()).unwrap()
}

#[test]
fn a_new_branch_with_the_marker_and_a_board_is_accepted() {
    let s = Scratch::new();
    s.write("placemat.kdl", MARKER);
    s.write("boards/Plan.BOARD", BOARD);
    let tip = s.stage_commit("first");
    let out = run_hook(&s, &format!("{ZERO} {tip} refs/heads/main\n"));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stderr(&out), "");
}

#[test]
fn a_new_branch_without_the_marker_is_refused_as_an_unsupported_format() {
    let s = Scratch::new();
    s.write("plan.board", BOARD);
    let tip = s.stage_commit("first");
    let out = run_hook(&s, &format!("{ZERO} {tip} refs/heads/main\n"));
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stderr(&out),
        "potluck-reject format_unsupported refs/heads/main placemat.kdl format_unsupported\n"
    );
}

#[test]
fn a_board_in_an_unknown_version_is_refused_with_its_version() {
    let out = push_onto_seed(&[("plan.board", b"placemat-board version=2\n")]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stderr(&out),
        concat!(
            "potluck-reject format_unsupported refs/heads/main plan.board board_version\n",
            "potluck-reject-detail 2\n",
        )
    );
}

#[test]
fn a_board_carrying_a_data_uri_is_refused_at_its_offset() {
    let board = b"placemat-board version=1\nimage data:image/png;base64,iVBORw0KGgo=\n";
    let out = push_onto_seed(&[("plan.board", board)]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stderr(&out),
        concat!(
            "potluck-reject secret_value refs/heads/main plan.board encoded_payload\n",
            "potluck-reject-detail 45\n",
        )
    );
}

#[test]
fn a_file_that_is_not_a_board_is_not_read() {
    let out = push_onto_seed(&[("notes.txt", b"data:image/png;base64,iVBORw0KGgo=\n")]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stderr(&out), "");
}
