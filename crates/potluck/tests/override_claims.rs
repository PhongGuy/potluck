//! One armed override covers one push: the push claims it before git starts, and every outcome
//! either uses it up or hands it back.

use std::path::PathBuf;
use std::time::Duration;

use potluck::db::Db;
use potluck::db::audit::{AuditCtx, AuditFilter};
use potluck::db::overrides::OverrideRecord;
use potluck::db::workspaces::NewWorkspace;
use potluck::git::push::{RefMove, ZERO_SHA};
use potluck::role::Role;
use potluck::server::start;
use potluck::slug::Slug;
use reqwest::Method;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use crate::common::{
    FullServer, TestAccess, api_admin, api_team, api_user, api_workspace, call, client, config_for,
    create_user, failed, full_server, git, git_server, ok, parse_config, work_tree, write_hook,
};

/// `core/api` (unseeded) where `bob` holds write and one override is armed for him.
struct Armed {
    server: FullServer,
    root: String,
    bob: String,
    ws: i64,
    id: i64,
    home: PathBuf,
    work: PathBuf,
}

async fn armed() -> Armed {
    let server = full_server().await;
    let root = api_admin(server.db()).await;
    let (_, bob) = api_user(server.db(), "bob").await;
    api_team(&server.api(""), &root, "core").await;
    api_workspace(&server.api(""), &root, "core", "api", false).await;
    let (status, _) = call(
        &server.api("/workspaces/core/api/grants/user/bob"),
        Method::PUT,
        Some(&root),
        Some(json!({"role": "write"})),
    )
    .await;
    assert_eq!(status, 200);
    let (status, ov) = call(
        &server.api("/workspaces/core/api/overrides"),
        Method::POST,
        Some(&root),
        Some(json!({"for_user": "bob", "reason": "claims"})),
    )
    .await;
    assert_eq!(status, 201, "{ov}");
    let ws = server
        .db()
        .workspace_by_slugs("core", "api")
        .await
        .unwrap()
        .unwrap()
        .id();
    let home = server.dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let work = work_tree(&home, "work");
    Armed {
        server,
        root,
        bob,
        ws,
        id: ov["id"].as_i64().unwrap(),
        home,
        work,
    }
}

impl Armed {
    async fn row(&self) -> OverrideRecord {
        self.server
            .db()
            .override_by_id(self.ws, self.id)
            .await
            .unwrap()
            .unwrap()
    }

    /// The row once a push has used it up.
    async fn consumed(&self) -> OverrideRecord {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let row = self.row().await;
                if row.consumed_at().is_some() {
                    return row;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the override is consumed")
    }

    /// Waits until no push holds the override.
    async fn released(&self) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.row().await.claimed_at().is_some() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the claim is released");
    }

    /// `git push --porcelain <url> <refspec>` as bob, off the runtime.
    fn push(&self, refspec: &str) -> tokio::task::JoinHandle<std::process::Output> {
        let (home, work, bob) = (self.home.clone(), self.work.clone(), self.bob.clone());
        let (url, refspec) = (self.server.git_url("core", "api"), refspec.to_owned());
        tokio::task::spawn_blocking(move || {
            git(
                &home,
                Some(&work),
                Some(&bob),
                &["push", "--porcelain", &url, &refspec],
            )
        })
    }

    /// Replaces the hook with one that accepts only under this override, pushes `main`, and
    /// returns the consumed row: the override was free for the next push.
    async fn next_push_uses_it(&self) -> OverrideRecord {
        write_hook(
            &self.server.hooks_dir(),
            &format!("[ \"$POTLUCK_OVERRIDE\" = \"{}\" ] || exit 1", self.id),
        );
        ok(self.push("main").await.unwrap());
        self.consumed().await
    }

    async fn override_uses(&self) -> Vec<Value> {
        self.server
            .db()
            .audit(AuditFilter::new().action("override.use").limit(10))
            .await
            .unwrap()
            .iter()
            .map(|r| serde_json::from_str(r.detail().expect("a detail")).unwrap())
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn two_pushes_racing_for_one_override_give_it_to_one_and_scan_the_other() {
    let a = armed().await;
    let held = a.server.dir.path().join("held");
    let go = a.server.dir.path().join("go");
    // Under an override the hook records it and waits for `go`; without one it stands in for
    // the scan and refuses.
    write_hook(
        &a.server.hooks_dir(),
        &format!(
            "if [ -n \"$POTLUCK_OVERRIDE\" ]; then\n  echo \"$POTLUCK_OVERRIDE\" > '{held}'\n  n=0; while [ ! -e '{go}' ] && [ $n -lt 300 ]; do sleep 0.1; n=$((n+1)); done\n  exit 0\nfi\necho scanned >&2\nexit 1",
            held = held.display(),
            go = go.display()
        ),
    );
    let tip = ok(git(&a.home, Some(&a.work), None, &["rev-parse", "HEAD"]))
        .trim()
        .to_owned();
    let first = a.push("main");
    tokio::time::timeout(Duration::from_secs(20), async {
        while !held.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the first push reached its hook");
    assert_eq!(
        std::fs::read_to_string(&held).unwrap().trim(),
        a.id.to_string()
    );
    assert!(
        a.row().await.claimed_at().is_some(),
        "the first push holds the claim"
    );
    let second = a.push("main:refs/heads/other");
    // The second push asks for the override while the first holds it, then waits at the
    // repository's writer gate; its request gets a second to arrive before the first ends.
    tokio::time::sleep(Duration::from_secs(1)).await;
    std::fs::write(&go, b"").unwrap();
    ok(first.await.unwrap());
    let out = failed(second.await.unwrap());
    assert!(
        out.contains("scanned"),
        "the second push ran the check: {out}"
    );
    let row = a.consumed().await;
    assert_eq!(
        row.consumed_refs(),
        Some([RefMove::new("refs/heads/main", ZERO_SHA, &tip)].as_slice()),
        "only the first push's refs"
    );
    assert_eq!(a.override_uses().await, vec![json!({"refs": 1})]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_ref_advertisement_claims_nothing() {
    let a = armed().await;
    let res = client()
        .get(format!(
            "{}/info/refs?service=git-receive-pack",
            a.server.git_url("core", "api")
        ))
        .bearer_auth(&a.bob)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let _ = res.bytes().await.unwrap();
    ok(git(
        &a.home,
        Some(&a.work),
        Some(&a.bob),
        &["ls-remote", &a.server.git_url("core", "api")],
    ));
    let row = a.row().await;
    assert_eq!(
        (row.claimed_at(), row.consumed_at()),
        (None, None),
        "only a receive-pack POST claims"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_the_hook_refuses_hands_the_override_back() {
    let a = armed().await;
    write_hook(
        &a.server.hooks_dir(),
        "[ -n \"$POTLUCK_OVERRIDE\" ] && echo \"refused under $POTLUCK_OVERRIDE\" >&2\nexit 1",
    );
    let out = failed(a.push("main").await.unwrap());
    assert!(out.contains(&format!("refused under {}", a.id)), "{out}");
    a.released().await;
    assert!(a.next_push_uses_it().await.consumed_refs().is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_that_fails_before_git_starts_hands_the_override_back() {
    let a = armed().await;
    // Not a pkt-line, so the command list is refused before git is spawned.
    let res = client()
        .post(format!(
            "{}/git-receive-pack",
            a.server.git_url("core", "api")
        ))
        .bearer_auth(&a.bob)
        .header("content-type", "application/x-git-receive-pack-request")
        .body("zzzz-not-a-pkt-line")
        .send()
        .await
        .unwrap();
    assert!(!res.status().is_success(), "{}", res.status());
    a.released().await;
    assert!(a.next_push_uses_it().await.consumed_refs().is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_hangs_up_mid_body_hands_the_override_back() {
    let a = armed().await;
    let mut stream = tokio::net::TcpStream::connect(a.server.running.http_addr())
        .await
        .unwrap();
    let head = format!(
        "POST /git/core/api.git/git-receive-pack HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nContent-Type: application/x-git-receive-pack-request\r\nContent-Length: 100000\r\n\r\n0000",
        a.bob
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while a.row().await.claimed_at().is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the push claims before its body is read");
    drop(stream);
    a.released().await;
    assert!(a.next_push_uses_it().await.consumed_refs().is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_override_variable_from_the_resolver_never_reaches_the_hook() {
    const TOKEN: &str = "plk_writer_token_000000000000000000000000000";
    let access = TestAccess::new()
        .workspace("core", "api")
        .grant(TOKEN, "core", "api", Role::Write)
        .hook_env("POTLUCK_OVERRIDE", "999");
    let server = git_server(access, None, &[]).await;
    server
        .repos
        .init(
            &Slug::parse("core").unwrap(),
            &Slug::parse("api").unwrap(),
            "main",
        )
        .await
        .unwrap();
    write_hook(
        &server.dir.path().join("hooks"),
        "[ -z \"$POTLUCK_OVERRIDE\" ] || { echo \"leaked $POTLUCK_OVERRIDE\" >&2; exit 1; }",
    );
    let home = server.dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let work = work_tree(&home, "work");
    ok(git(
        &home,
        Some(&work),
        Some(TOKEN),
        &["push", "-q", &server.url("core", "api"), "main"],
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_whose_outcome_cannot_be_read_uses_the_override_up() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let calls = dir.path().join("listings");
    let wrapper = dir.path().join("listing-fails-git");
    // The first listing is the baseline before receive-pack; the second, in the reaper, fails.
    crate::common::write_script(
        &wrapper,
        &format!(
            "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = for-each-ref ]; then\n    echo >> '{calls}'\n    [ $(($(wc -l < '{calls}'))) -ge 2 ] && exit 1\n    break\n  fi\ndone\nexec git \"$@\"\n",
            calls = calls.display()
        ),
    );
    let config = parse_config(&[
        "--listen",
        "127.0.0.1:0",
        "--data",
        data.to_str().unwrap(),
        "--public-url",
        "http://127.0.0.1:8080",
        "--git",
        wrapper.to_str().unwrap(),
    ])
    .unwrap();
    let running = start(&config).await.unwrap();
    let api = format!("http://{}/api/v1", running.http_addr());
    let root = api_admin(running.db()).await;
    let (_, bob) = api_user(running.db(), "bob").await;
    api_team(&api, &root, "core").await;
    api_workspace(&api, &root, "core", "api", false).await;
    let (status, _) = call(
        &format!("{api}/workspaces/core/api/grants/user/bob"),
        Method::PUT,
        Some(&root),
        Some(json!({"role": "write"})),
    )
    .await;
    assert_eq!(status, 200);
    let (status, ov) = call(
        &format!("{api}/workspaces/core/api/overrides"),
        Method::POST,
        Some(&root),
        Some(json!({"for_user": "bob", "reason": "unknown"})),
    )
    .await;
    assert_eq!(status, 201, "{ov}");
    let id = ov["id"].as_i64().unwrap();
    write_hook(
        &data.join("hooks"),
        &format!("[ \"$POTLUCK_OVERRIDE\" = \"{id}\" ] || exit 1"),
    );
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let work = work_tree(&home, "work");
    let url = format!("http://{}/git/core/api.git", running.http_addr());
    let pushed = tokio::task::spawn_blocking(move || {
        git(
            &home,
            Some(&work),
            Some(&bob),
            &["push", "-q", &url, "main"],
        )
    });
    ok(pushed.await.unwrap());
    let ws = running
        .db()
        .workspace_by_slugs("core", "api")
        .await
        .unwrap()
        .unwrap()
        .id();
    let row = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let row = running.db().override_by_id(ws, id).await.unwrap().unwrap();
            if row.consumed_at().is_some() {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("an unreadable outcome uses the override up");
    assert_eq!(row.consumed_refs(), None, "the moved refs are not known");
    let used = running
        .db()
        .audit(AuditFilter::new().action("override.use").limit(10))
        .await
        .unwrap();
    assert_eq!(used.len(), 1);
    assert_eq!(used[0].actor_name(), Some("bob"));
    assert_eq!(
        serde_json::from_str::<Value>(used[0].detail().unwrap()).unwrap(),
        json!({"refs": null, "unknown": true})
    );
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_claim_left_by_a_crash_is_used_up_at_startup() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_for(dir.path());
    let db = Db::open(&config.db_path()).unwrap();
    db.migrate().await.unwrap();
    let bob = create_user(&db, "bob", "pw-123456", false).await;
    let team = db
        .create_team(&Slug::parse("core").unwrap(), "Core", &AuditCtx::system())
        .await
        .unwrap();
    let ws = db
        .create_workspace(
            NewWorkspace::new(
                team.id(),
                &Slug::parse("api").unwrap(),
                "API",
                "apinata",
                "main",
            ),
            &AuditCtx::system(),
        )
        .await
        .unwrap();
    let id = db
        .arm_override(ws.id(), bob.id(), "crash", "system", &AuditCtx::system())
        .await
        .unwrap();
    db.claim_override(ws.id(), id)
        .await
        .unwrap()
        .expect("claimable")
        .keep();
    db.close();
    let running = potluck::server::start(&config).await.unwrap();
    let row = running
        .db()
        .override_by_id(ws.id(), id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        row.consumed_at().is_some(),
        "the interrupted push used it up"
    );
    assert_eq!(row.consumed_refs(), None);
    let used = running
        .db()
        .audit(AuditFilter::new().action("override.use").limit(10))
        .await
        .unwrap();
    assert_eq!(used.len(), 1);
    assert_eq!(used[0].actor_kind(), "system");
    assert_eq!(
        serde_json::from_str::<Value>(used[0].detail().unwrap()).unwrap(),
        json!({"refs": null, "interrupted": true})
    );
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_override_in_use_is_not_disarmed() {
    let a = armed().await;
    let claim = a
        .server
        .db()
        .claim_override(a.ws, a.id)
        .await
        .unwrap()
        .expect("claimable");
    let url = a
        .server
        .api(&format!("/workspaces/core/api/overrides/{}", a.id));
    let (status, body) = call(&url, Method::DELETE, Some(&a.root), None).await;
    assert_eq!(status, 409, "{body}");
    assert!(
        body.to_string()
            .contains("in use by a push in flight; retry"),
        "{body}"
    );
    drop(claim);
    let (status, body) = call(&url, Method::DELETE, Some(&a.root), None).await;
    assert_eq!(status, 204, "{body}");
}
