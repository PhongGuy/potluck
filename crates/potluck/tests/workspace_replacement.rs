//! The README's way to remove content from a workspace for good: move the cleaned history to a
//! new workspace and delete the old one, so no clone of the old one can put the content back.

use std::path::{Path, PathBuf};
use std::process::Output;

use reqwest::Method;
use serde_json::json;

use crate::common::{
    api_admin, api_team, api_user, api_workspace, call, failed, full_server, git, ok, repo_path,
    write_script,
};

/// Runs git in `cwd` under `home` with `token`.
fn run(home: &Path, cwd: &Path, token: &str, args: &[&str]) -> Output {
    git(home, Some(cwd), Some(token), args)
}

fn clone(home: &Path, token: &str, url: &str, name: &str) -> PathBuf {
    ok(run(home, home, token, &["clone", "-q", url, name]));
    home.join(name)
}

fn commit(home: &Path, work: &Path, file: &str, text: &str) -> String {
    std::fs::write(work.join(file), text).unwrap();
    ok(git(home, Some(work), None, &["add", file]));
    ok(git(home, Some(work), None, &["commit", "-q", "-m", file]));
    let head = ok(git(home, Some(work), None, &["rev-parse", "HEAD"]));
    head.trim().to_owned()
}

/// Fetches `id` from `url` by object id over protocol v2, into a fresh repository `name`.
fn fetch_by_id(home: &Path, token: &str, url: &str, id: &str, name: &str) -> Output {
    ok(git(home, Some(home), None, &["init", "-q", name]));
    let args = ["-c", "protocol.version=2", "fetch", "-q", url, id];
    run(home, &home.join(name), token, &args)
}

#[tokio::test(flavor = "multi_thread")]
async fn replacing_a_workspace_keeps_removed_content_out() {
    let server = full_server().await;
    write_script(
        &server.hooks_dir().join("pre-receive"),
        &potluck::hooks::script(Path::new(env!("CARGO_BIN_EXE_potluck")), Path::new("git"))
            .unwrap(),
    );
    let root = api_admin(server.db()).await;
    let (_, bob) = api_user(server.db(), "bob").await;
    let grant = async |ws: &str, role: &str| {
        let url = server.api(&format!("/workspaces/core/{ws}/grants/user/bob"));
        let (status, _) = call(&url, Method::PUT, Some(&root), Some(json!({"role": role}))).await;
        assert_eq!(status, 200);
    };
    api_team(&server.api(""), &root, "core").await;
    api_workspace(&server.api(""), &root, "core", "old", true).await;
    grant("old", "write").await;
    let home = server.dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let (old, new) = (server.git_url("core", "old"), server.git_url("core", "new"));

    // The team shares a commit that should never have been pushed, and bob's clone has it.
    let work = clone(&home, &root, &old, "work");
    let dropped = commit(&home, &work, "leak.txt", "hunter2\n");
    ok(run(&home, &work, &root, &["push", "-q", "origin", "main"]));
    ok(run(
        &home,
        &work,
        &root,
        &["push", "-q", "origin", "HEAD~1:refs/heads/side"],
    ));
    let stale = clone(&home, &bob, &old, "stale");
    ok(fetch_by_id(&home, &bob, &old, &dropped, "from-old"));

    // Frozen to read, bob cannot push while the history is cleaned.
    grant("old", "read").await;
    commit(&home, &stale, "mine.txt", "mine\n");
    let said = failed(run(&home, &stale, &bob, &["push", "origin", "main"]));
    assert!(said.contains("403"), "{said}");

    // Cleaned in a bare clone, every branch goes to a new, empty workspace.
    ok(run(
        &home,
        &home,
        &root,
        &["clone", "-q", "--bare", &old, "clean.git"],
    ));
    let clean = home.join("clean.git");
    let main = ["update-ref", "refs/heads/main", "refs/heads/side"];
    ok(git(&home, Some(&clean), None, &main));
    api_workspace(&server.api(""), &root, "core", "new", false).await;
    let refs = ["refs/heads/*:refs/heads/*", "refs/tags/*:refs/tags/*"];
    let push = ["push", "-q", &new, refs[0], refs[1]];
    ok(run(&home, &clean, &root, &push));
    let listed = ok(run(&home, &home, &root, &["ls-remote", "--heads", &new]));
    assert!(
        listed.contains("refs/heads/main") && listed.contains("refs/heads/side"),
        "{listed}"
    );
    grant("new", "write").await;

    // The old workspace goes, and its repository with it.
    let repo = repo_path(server.dir.path(), "core", "old");
    assert!(repo.exists());
    let url = server.api("/workspaces/core/old");
    let (status, _) = call(&url, Method::DELETE, Some(&root), None).await;
    assert_eq!(status, 204);
    assert!(!repo.exists());

    // The stale clone reaches nothing, and the new workspace never held the commit.
    let said = failed(run(&home, &stale, &bob, &["push", "origin", "main"]));
    assert!(said.contains("not found"), "{said}");
    let said = failed(fetch_by_id(&home, &bob, &new, &dropped, "from-new"));
    assert!(said.contains("not our ref"), "{said}");

    // Bob clones afresh and works on.
    let fresh = clone(&home, &bob, &new, "fresh");
    assert!(!fresh.join("leak.txt").exists());
    commit(&home, &fresh, "mine.txt", "mine\n");
    ok(run(&home, &fresh, &bob, &["push", "-q", "origin", "main"]));
}
