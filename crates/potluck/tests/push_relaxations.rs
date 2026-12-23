//! Accepted pushes that relax a safety rule leave one `push.relaxation` audit row per ref.

use std::path::{Path, PathBuf};
use std::time::Duration;

use potluck::db::audit::{AuditFilter, AuditRecord};
use reqwest::Method;
use serde_json::{Value, json};

use crate::common::{
    FullServer, api_admin, api_team, api_user, api_workspace, call, failed, full_server, git, ok,
    write_script,
};
use crate::logs::LogWatch;

/// A full server running the real secret check, a seeded `core/api` on `main`, the admin
/// `root`'s token, writer `bob`'s token and a scratch home.
struct Arena {
    server: FullServer,
    root: String,
    bob: String,
    home: PathBuf,
}

async fn arena() -> Arena {
    let server = full_server().await;
    write_script(
        &server.hooks_dir().join("pre-receive"),
        &potluck::hooks::script(Path::new(env!("CARGO_BIN_EXE_potluck")), Path::new("git"))
            .unwrap(),
    );
    let root = api_admin(server.db()).await;
    let (_, bob) = api_user(server.db(), "bob").await;
    api_team(&server.api(""), &root, "core").await;
    api_workspace(&server.api(""), &root, "core", "api", true).await;
    let (status, _) = call(
        &server.api("/workspaces/core/api/grants/user/bob"),
        Method::PUT,
        Some(&root),
        Some(json!({"role": "write"})),
    )
    .await;
    assert_eq!(status, 200);
    let home = server.dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    Arena {
        server,
        root,
        bob,
        home,
    }
}

impl Arena {
    /// A clone of `core/api` at `<home>/<name>` made with `token`.
    fn clone(&self, name: &str, token: &str) -> PathBuf {
        let url = self.server.git_url("core", "api");
        ok(git(
            &self.home,
            Some(&self.home),
            Some(token),
            &["clone", "-q", &url, name],
        ));
        self.home.join(name)
    }

    /// Runs git in `work` with `token`.
    fn git(&self, work: &Path, token: &str, args: &[&str]) -> std::process::Output {
        git(&self.home, Some(work), Some(token), args)
    }

    /// Writes `text` to `README` and commits it; returns the new HEAD.
    fn commit(&self, work: &Path, text: &str, amend: bool) -> String {
        std::fs::write(work.join("README"), text).unwrap();
        ok(git(&self.home, Some(work), None, &["add", "README"]));
        let mut args = vec!["commit", "-q", "-m", text];
        if amend {
            args.push("--amend");
        }
        ok(git(&self.home, Some(work), None, &args));
        self.head(work, "HEAD")
    }

    fn head(&self, work: &Path, rev: &str) -> String {
        ok(git(&self.home, Some(work), None, &["rev-parse", rev]))
            .trim()
            .to_owned()
    }

    /// The `push.relaxation` rows, oldest first.
    async fn rows(&self) -> Vec<AuditRecord> {
        let mut rows = self
            .server
            .db()
            .audit(AuditFilter::new().action("push.relaxation").limit(100))
            .await
            .unwrap();
        rows.reverse();
        rows
    }

    /// The rows of the pushes so far, oldest first, once `want` of them have landed. Root then
    /// moves tag `sentinel` in a clone of its own, and its `tag_move` row must land too, so a
    /// row nobody expected has had that long to show up. Each push writes its row in its own
    /// task, so the sentinel's may land before an earlier push's and is found by its ref.
    async fn settled_rows(&self, want: usize) -> Vec<AuditRecord> {
        let work = self.clone("sentinel", &self.root);
        ok(self.git(&work, &self.root, &["tag", "sentinel"]));
        ok(self.git(&work, &self.root, &["push", "-q", "origin", "sentinel"]));
        self.commit(&work, "sentinel\n", false);
        ok(self.git(&work, &self.root, &["tag", "-f", "sentinel"]));
        ok(self.git(
            &work,
            &self.root,
            &["push", "-q", "--force", "origin", "refs/tags/sentinel"],
        ));
        let is_sentinel = |r: &AuditRecord| detail(r)["ref"] == "refs/tags/sentinel";
        let (sentinels, rows): (Vec<_>, Vec<_>) =
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let rows = self.rows().await;
                    if rows.len() > want && rows.iter().any(is_sentinel) {
                        return rows;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the expected rows and the sentinel's land within 10 s")
            .into_iter()
            .partition(is_sentinel);
        assert_eq!(sentinels.len(), 1, "one sentinel row");
        assert_eq!(detail(&sentinels[0])["rule"], "tag_move");
        rows
    }
}

fn detail(row: &AuditRecord) -> Value {
    serde_json::from_str(row.detail().expect("a detail")).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_admin_force_push_to_main_writes_one_row_with_the_old_sha() {
    let a = arena().await;
    let work = a.clone("work", &a.root);
    let old = a.commit(&work, "two\n", false);
    ok(a.git(&work, &a.root, &["push", "-q", "origin", "main"]));
    let new = a.commit(&work, "two, rewritten\n", true);
    ok(a.git(&work, &a.root, &["push", "-q", "--force", "origin", "main"]));
    let rows = a.settled_rows(1).await;
    assert_eq!(rows.len(), 1, "only the rewrite is a relaxation");
    let row = &rows[0];
    assert_eq!(
        (row.actor_kind(), row.actor_name(), row.target_kind()),
        ("user", Some("root"), Some("workspace"))
    );
    assert_eq!(
        (row.target_name(), row.workspace()),
        (Some("core/api"), Some("core/api"))
    );
    assert!(row.actor_id().is_some() && row.target_id().is_some());
    assert_eq!(
        detail(row),
        json!({"ref": "refs/heads/main", "old": old, "new": new, "rule": "force_push", "override": null})
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_override_backed_force_push_names_the_override() {
    let a = arena().await;
    let work = a.clone("work", &a.bob);
    let old = a.commit(&work, "two\n", false);
    ok(a.git(&work, &a.bob, &["push", "-q", "origin", "main"]));
    let (status, ov) = call(
        &a.server.api("/workspaces/core/api/overrides"),
        Method::POST,
        Some(&a.root),
        Some(json!({"for_user": "bob", "reason": "rewrite"})),
    )
    .await;
    assert_eq!(status, 201, "{ov}");
    let id = ov["id"].as_i64().unwrap();
    let new = a.commit(&work, "two, rewritten\n", true);
    ok(a.git(&work, &a.bob, &["push", "-q", "--force", "origin", "main"]));
    let rows = a.settled_rows(1).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].actor_name(), Some("bob"));
    assert_eq!(
        detail(&rows[0]),
        json!({"ref": "refs/heads/main", "old": old, "new": new, "rule": "force_push", "override": id})
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_admin_tag_move_writes_a_tag_move_row() {
    let a = arena().await;
    let work = a.clone("work", &a.root);
    ok(a.git(&work, &a.root, &["tag", "v1"]));
    ok(a.git(&work, &a.root, &["push", "-q", "origin", "v1"]));
    let old = a.head(&work, "v1");
    let new = a.commit(&work, "two\n", false);
    ok(a.git(&work, &a.root, &["tag", "-f", "v1"]));
    ok(a.git(
        &work,
        &a.root,
        &["push", "-q", "--force", "origin", "refs/tags/v1"],
    ));
    let rows = a.settled_rows(1).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        detail(&rows[0]),
        json!({"ref": "refs/tags/v1", "old": old, "new": new, "rule": "tag_move", "override": null})
    );
}

// An unseeded workspace has no default branch until someone pushes it; the server refuses to
// delete one that exists, so this is the way a push meets a missing default branch.
#[tokio::test(flavor = "multi_thread")]
async fn an_admin_push_that_leaves_the_default_branch_missing_writes_a_row() {
    let a = arena().await;
    let work = a.clone("work", &a.root);
    let tip = a.head(&work, "HEAD");
    api_workspace(&a.server.api(""), &a.root, "core", "blank", false).await;
    let blank = a.server.git_url("core", "blank");
    ok(a.git(
        &work,
        &a.root,
        &["push", "-q", &blank, "HEAD:refs/heads/feature"],
    ));
    let rows = a.settled_rows(1).await;
    let details: Vec<Value> = rows.iter().map(detail).collect();
    assert_eq!(
        details,
        [
            json!({"ref": "refs/heads/feature", "old": "0".repeat(40), "new": tip, "rule": "default_branch_missing", "override": null}),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_writer_fast_forward_and_a_refused_force_push_write_no_row() {
    let a = arena().await;
    let work = a.clone("work", &a.bob);
    a.commit(&work, "two\n", false);
    ok(a.git(&work, &a.bob, &["push", "-q", "origin", "main"]));
    a.commit(&work, "two, rewritten\n", true);
    let out = failed(a.git(&work, &a.bob, &["push", "--force", "origin", "main"]));
    assert!(out.contains("force_push"), "{out}");
    assert!(a.settled_rows(0).await.is_empty());
}

const DB_STRICT: &str = "dbento = 1\n\n[connections.c1]\nengine = \"postgres\"\nhost = \"db1.example.com\"\ndatabase = \"app\"\nuser = \"u1\"\nread_only = true\n\n[connections.c2]\nengine = \"postgres\"\nhost = \"db2.example.com\"\ndatabase = \"app\"\nuser = \"u2\"\nread_only = true\n";

fn db_relaxed(c1: bool, c2: bool) -> String {
    let mut text = DB_STRICT.to_owned();
    if c1 {
        text = text.replacen(
            "user = \"u1\"\nread_only = true",
            "user = \"u1\"\nread_only = false",
            1,
        );
    }
    if c2 {
        text = text.replacen(
            "user = \"u2\"\nread_only = true",
            "user = \"u2\"\nread_only = false",
            1,
        );
    }
    text
}

impl Arena {
    /// A clone of `core/db` at `<home>/<name>` made with `token`.
    fn clone_db(&self, name: &str, token: &str) -> PathBuf {
        let url = self.server.git_url("core", "db");
        ok(git(
            &self.home,
            Some(&self.home),
            Some(token),
            &["clone", "-q", &url, name],
        ));
        self.home.join(name)
    }

    /// Creates the dbento workspace `core/db`, grants bob write, and has root push DB_STRICT
    /// to main; returns root's clone.
    async fn dbento(&self) -> PathBuf {
        let (status, ws) = call(
            &self.server.api("/teams/core/workspaces"),
            Method::POST,
            Some(&self.root),
            Some(json!({"slug": "db", "name": "db", "kind": "dbento", "default_branch": "main", "seed": true})),
        )
        .await;
        assert_eq!(status, 201, "{ws}");
        let (status, _) = call(
            &self.server.api("/workspaces/core/db/grants/user/bob"),
            Method::PUT,
            Some(&self.root),
            Some(json!({"role": "write"})),
        )
        .await;
        assert_eq!(status, 200);
        let admin = self.clone_db("root-db", &self.root);
        std::fs::write(admin.join("dbento.toml"), DB_STRICT).unwrap();
        ok(self.git(&admin, &self.root, &["commit", "-q", "-am", "strict"]));
        ok(self.git(&admin, &self.root, &["push", "-q", "origin", "main"]));
        admin
    }

    /// Root relaxes c1 on main in `admin` and pushes it.
    fn admin_relaxes_c1(&self, admin: &Path) {
        std::fs::write(admin.join("dbento.toml"), db_relaxed(true, false)).unwrap();
        ok(self.git(admin, &self.root, &["commit", "-q", "-am", "relax c1"]));
        ok(self.git(admin, &self.root, &["push", "-q", "origin", "main"]));
    }

    /// Bob's clone with branch `feat` holding one README commit, pushed.
    fn bobs_feature(&self) -> PathBuf {
        let work = self.clone_db("bob-db", &self.bob);
        ok(self.git(&work, &self.bob, &["checkout", "-q", "-b", "feat"]));
        self.commit(&work, "feat\n", false);
        ok(self.git(&work, &self.bob, &["push", "-q", "origin", "feat"]));
        work
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_writer_merging_main_that_holds_an_admin_relaxation_is_accepted() {
    let a = arena().await;
    let admin = a.dbento().await;
    let work = a.bobs_feature();
    a.admin_relaxes_c1(&admin);
    ok(a.git(&work, &a.bob, &["fetch", "-q", "origin"]));
    ok(a.git(&work, &a.bob, &["merge", "-q", "--no-edit", "origin/main"]));
    ok(a.git(&work, &a.bob, &["push", "-q", "origin", "feat"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_writer_merge_that_adds_its_own_relaxation_is_still_refused() {
    let a = arena().await;
    let admin = a.dbento().await;
    let work = a.bobs_feature();
    a.admin_relaxes_c1(&admin);
    ok(a.git(&work, &a.bob, &["fetch", "-q", "origin"]));
    ok(a.git(
        &work,
        &a.bob,
        &["merge", "-q", "--no-commit", "origin/main"],
    ));
    std::fs::write(work.join("dbento.toml"), db_relaxed(true, true)).unwrap();
    ok(a.git(&work, &a.bob, &["commit", "-q", "-am", "merge main"]));
    let out = failed(a.git(&work, &a.bob, &["push", "origin", "feat"]));
    assert!(
        out.contains(
            "potluck-reject safety_relaxation refs/heads/feat dbento.toml relax_read_only"
        ),
        "{out}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_writer_fast_forwarding_a_branch_to_main_is_accepted() {
    let a = arena().await;
    let admin = a.dbento().await;
    let work = a.clone_db("bob-db", &a.bob);
    ok(a.git(&work, &a.bob, &["checkout", "-q", "-b", "feat"]));
    ok(a.git(&work, &a.bob, &["push", "-q", "origin", "feat"]));
    a.admin_relaxes_c1(&admin);
    ok(a.git(&work, &a.bob, &["fetch", "-q", "origin"]));
    ok(a.git(&work, &a.bob, &["merge", "-q", "--ff-only", "origin/main"]));
    ok(a.git(&work, &a.bob, &["push", "-q", "origin", "feat"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_writer_creating_a_branch_that_relaxes_a_connection_is_refused() {
    let a = arena().await;
    a.dbento().await;
    let work = a.clone_db("bob-db", &a.bob);
    ok(a.git(&work, &a.bob, &["checkout", "-q", "-b", "feat"]));
    std::fs::write(work.join("dbento.toml"), db_relaxed(true, false)).unwrap();
    ok(a.git(&work, &a.bob, &["commit", "-q", "-am", "relax c1"]));
    let out = failed(a.git(&work, &a.bob, &["push", "origin", "feat"]));
    assert!(
        out.contains(
            "potluck-reject safety_relaxation refs/heads/feat dbento.toml relax_read_only"
        ),
        "{out}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_admin_relaxed_branch_is_accepted_but_a_writer_branching_from_it_is_refused() {
    let a = arena().await;
    let admin = a.dbento().await;
    ok(a.git(&admin, &a.root, &["checkout", "-q", "-b", "relaxed"]));
    std::fs::write(admin.join("dbento.toml"), db_relaxed(true, false)).unwrap();
    ok(a.git(&admin, &a.root, &["commit", "-q", "-am", "relax c1"]));
    ok(a.git(&admin, &a.root, &["push", "-q", "origin", "relaxed"]));
    let work = a.clone_db("bob-db", &a.bob);
    ok(a.git(
        &work,
        &a.bob,
        &["checkout", "-q", "-b", "feat", "origin/relaxed"],
    ));
    let out = failed(a.git(&work, &a.bob, &["push", "origin", "feat"]));
    assert!(
        out.contains(
            "potluck-reject safety_relaxation refs/heads/feat dbento.toml relax_read_only"
        ),
        "{out}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_writer_moving_main_and_creating_a_branch_in_one_push_is_judged_against_the_old_main() {
    let a = arena().await;
    a.dbento().await;
    let work = a.clone_db("bob-db", &a.bob);
    std::fs::write(work.join("dbento.toml"), db_relaxed(true, false)).unwrap();
    ok(a.git(&work, &a.bob, &["commit", "-q", "-am", "relax c1"]));
    ok(a.git(&work, &a.bob, &["branch", "feat"]));
    let out = failed(a.git(&work, &a.bob, &["push", "origin", "main", "feat"]));
    for name in ["refs/heads/main", "refs/heads/feat"] {
        let line = format!("potluck-reject safety_relaxation {name} dbento.toml relax_read_only");
        assert!(out.contains(&line), "{line} in {out}");
    }
}

/// The "safety relaxation accepted" lines of `watch`, once one naming `branch` is among them.
async fn relaxation_lines(watch: &LogWatch, branch: &str) -> Vec<String> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let mut lines = watch.lines();
            lines.retain(|l| l.contains("safety relaxation accepted"));
            if lines.iter().any(|l| l.contains(branch)) {
                return lines;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no relaxation of {branch} logged: {:?}", watch.lines()))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_relaxation_pushed_under_an_override_is_logged_with_the_override() {
    let watch = LogWatch::start("refs/heads/watched-override");
    let a = arena().await;
    a.dbento().await;
    let work = a.clone_db("bob-db", &a.bob);
    ok(a.git(&work, &a.bob, &["checkout", "-q", "-b", "watched-override"]));
    std::fs::write(work.join("dbento.toml"), db_relaxed(true, false)).unwrap();
    ok(a.git(&work, &a.bob, &["commit", "-q", "-am", "relax c1"]));
    let (status, ov) = call(
        &a.server.api("/workspaces/core/db/overrides"),
        Method::POST,
        Some(&a.root),
        Some(json!({"for_user": "bob", "reason": "relax"})),
    )
    .await;
    assert_eq!(status, 201, "{ov}");
    ok(a.git(&work, &a.bob, &["push", "-q", "origin", "watched-override"]));
    let lines = relaxation_lines(&watch, "refs/heads/watched-override").await;
    assert_eq!(lines.len(), 1, "{lines:?}");
    for needle in [
        "bob",
        "relax_read_only",
        &format!("override_id={}", ov["id"]),
    ] {
        assert!(lines[0].contains(needle), "{needle} in {}", lines[0]);
    }
}

// One push carries both branches, so once the relaxed one is logged the other had its turn.
#[tokio::test(flavor = "multi_thread")]
async fn an_admin_push_is_logged_only_for_relaxations_the_default_branch_lacks() {
    let watch = LogWatch::start("refs/heads/watched-admin-");
    let a = arena().await;
    let admin = a.dbento().await;
    let git = |args: &[&str]| ok(a.git(&admin, &a.root, args));
    git(&["checkout", "-q", "-b", "watched-admin-clean"]);
    a.commit(&admin, "clean\n", false);
    git(&["push", "-q", "origin", "watched-admin-clean"]);
    git(&["checkout", "-q", "main"]);
    a.admin_relaxes_c1(&admin);
    git(&["checkout", "-q", "-b", "watched-admin-loose"]);
    std::fs::write(admin.join("dbento.toml"), db_relaxed(true, true)).unwrap();
    git(&["commit", "-q", "-am", "relax c2"]);
    git(&["checkout", "-q", "watched-admin-clean"]);
    git(&["merge", "-q", "--no-edit", "main"]);
    git(&[
        "push",
        "-q",
        "origin",
        "watched-admin-clean",
        "watched-admin-loose",
    ]);
    let lines = relaxation_lines(&watch, "refs/heads/watched-admin-loose").await;
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(!lines[0].contains("override_id"), "{}", lines[0]);
}
