//! The user queries on the one database thread.

use potluck::api::error::{ApiError, ErrorCode};
use potluck::api::{Actor, AuthUser};
use potluck::auth::token::MintedToken;
use potluck::db::accounts::{NewToken, NewUser, TokenOrigin, UserPatch, UserRecord};
use potluck::db::audit::AuditCtx;
use potluck::db::audit::AuditFilter;
use potluck::db::{Db, DbError};

use crate::common::{create_user, migrated_db};

#[tokio::test]
async fn create_user_stores_every_column_and_lists_sorted() {
    let (_dir, db) = migrated_db().await;
    let bob = db
        .create_user(
            NewUser::new("bob", "Bob").password_hash("$argon2id$bob"),
            &AuditCtx::system(),
        )
        .await
        .unwrap();
    let alice = db
        .create_user(
            NewUser::new("alice", "Alice")
                .email("alice@example.com")
                .server_admin(true),
            &AuditCtx::system(),
        )
        .await
        .unwrap();
    assert_eq!(bob.username(), "bob");
    assert_eq!(bob.display_name(), "Bob");
    assert_eq!(bob.email(), None);
    assert_eq!(bob.password_hash(), Some("$argon2id$bob"));
    assert!(!bob.server_admin() && !bob.disabled());
    assert_eq!(bob.created_at().len(), 20, "{}", bob.created_at());
    assert_eq!(alice.email(), Some("alice@example.com"));
    assert!(alice.server_admin());
    assert_eq!(alice.password_hash(), None);
    assert_ne!(alice.id(), bob.id());
    let names: Vec<String> = db
        .list_users()
        .await
        .unwrap()
        .iter()
        .map(|u| u.username().to_owned())
        .collect();
    assert_eq!(names, ["alice", "bob"]);
}

#[tokio::test]
async fn a_taken_username_is_a_conflict_that_maps_to_409() {
    let (_dir, db) = migrated_db().await;
    db.create_user(NewUser::new("bob", "Bob"), &AuditCtx::system())
        .await
        .unwrap();
    let err = db
        .create_user(NewUser::new("bob", "Robert"), &AuditCtx::system())
        .await
        .unwrap_err();
    assert!(matches!(err, DbError::Conflict { .. }), "got {err:?}");
    assert!(err.to_string().contains("bob"), "{err}");
    assert_eq!(db.list_users().await.unwrap().len(), 1);
    let api = ApiError::from(err);
    assert_eq!(api.status(), 409);
    assert_eq!(api.code(), ErrorCode::Conflict);
}

#[tokio::test]
async fn user_by_username_is_exact() {
    let (_dir, db) = migrated_db().await;
    db.create_user(NewUser::new("bob", "Bob"), &AuditCtx::system())
        .await
        .unwrap();
    assert_eq!(
        db.user_by_username("bob")
            .await
            .unwrap()
            .unwrap()
            .username(),
        "bob"
    );
    assert!(db.user_by_username("alice").await.unwrap().is_none());
    assert!(db.user_by_username("BOB").await.unwrap().is_none());
}

#[tokio::test]
async fn update_user_applies_only_the_set_fields() {
    let (_dir, db) = migrated_db().await;
    let bob = db
        .create_user(
            NewUser::new("bob", "Bob")
                .email("b@example.com")
                .password_hash("h1"),
            &AuditCtx::system(),
        )
        .await
        .unwrap();
    let after = db
        .update_user(
            "bob",
            UserPatch::default().display_name("Robert").disabled(true),
            &AuditCtx::system(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.display_name(), "Robert");
    assert!(after.disabled());
    assert_eq!(after.email(), Some("b@example.com"), "untouched");
    assert_eq!(after.password_hash(), Some("h1"), "untouched");
    assert_eq!(after.created_at(), bob.created_at());
    let cleared = db
        .update_user(
            "bob",
            UserPatch::default()
                .email(None)
                .server_admin(true)
                .password_hash("h2"),
            &AuditCtx::system(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cleared.email(), None, "email set to null");
    assert!(cleared.server_admin());
    assert_eq!(cleared.password_hash(), Some("h2"));
    let unchanged = db
        .update_user("bob", UserPatch::default(), &AuditCtx::system())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        columns(&unchanged),
        columns(&cleared),
        "an empty patch is a no-op"
    );
    assert!(
        db.update_user(
            "nobody",
            UserPatch::default().disabled(true),
            &AuditCtx::system()
        )
        .await
        .unwrap()
        .is_none()
    );
}

#[tokio::test]
async fn debug_redacts_the_password_hash_everywhere() {
    let phc = "$argon2id$v=19$m=1024,t=1,p=1$saltsalt$hashhash";
    let new_user = NewUser::new("bob", "Bob").password_hash(phc);
    let shown = format!("{new_user:?}");
    assert!(
        shown.contains("bob") && shown.contains("redacted"),
        "{shown}"
    );
    assert!(
        !shown.contains("hashhash") && !shown.contains("saltsalt"),
        "NewUser leaked: {shown}"
    );
    let patch = UserPatch::default()
        .display_name("Robert")
        .password_hash(phc);
    let shown = format!("{patch:?}");
    assert!(
        shown.contains("Robert") && shown.contains("redacted"),
        "{shown}"
    );
    assert!(!shown.contains("hashhash"), "UserPatch leaked: {shown}");
    let (_dir, db) = migrated_db().await;
    let bob = db.create_user(new_user, &AuditCtx::system()).await.unwrap();
    let shown = format!("{bob:?}");
    assert!(shown.contains("bob"), "{shown}");
    assert!(
        !shown.contains("hashhash") && !shown.contains("saltsalt"),
        "UserRecord leaked: {shown}"
    );
}

#[tokio::test]
async fn a_user_create_that_loses_the_race_is_a_conflict() {
    let (dir, db) = migrated_db().await;
    // A second writer on the same file claims the username just before our insert lands.
    rusqlite::Connection::open(dir.path().join("server.db"))
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER racer BEFORE INSERT ON users WHEN NEW.display_name <> 'racer' \
             BEGIN INSERT INTO users (username, display_name, created_at) \
             VALUES (NEW.username, 'racer', NEW.created_at); END",
        )
        .unwrap();
    let err = db
        .create_user(NewUser::new("bob", "Bob"), &AuditCtx::system())
        .await
        .unwrap_err();
    match &err {
        DbError::Conflict { what } => assert_eq!(what, "username bob is taken"),
        other => panic!("expected Conflict, got {other:?}"),
    }
    let api = ApiError::from(err);
    assert_eq!((api.status(), api.code()), (409, ErrorCode::Conflict));
    assert!(
        db.list_users().await.unwrap().is_empty(),
        "the failed statement left no row"
    );
}

/// Every column of a user row, so two rows compare in full without `UserRecord: PartialEq`.
type Columns<'a> = (
    i64,
    &'a str,
    &'a str,
    Option<&'a str>,
    Option<&'a str>,
    bool,
    bool,
    &'a str,
);

fn columns(u: &UserRecord) -> Columns<'_> {
    (
        u.id(),
        u.username(),
        u.display_name(),
        u.email(),
        u.password_hash(),
        u.server_admin(),
        u.disabled(),
        u.created_at(),
    )
}

// `<T as Probe<_>>` is ambiguous, and fails to compile, exactly when `T: PartialEq`.
trait Probe<A> {
    fn not_partial_eq() {}
}
impl<T: ?Sized> Probe<()> for T {}
struct ImplementsPartialEq;
impl<T: ?Sized + PartialEq> Probe<ImplementsPartialEq> for T {}

#[test]
fn types_that_carry_a_password_hash_do_not_implement_partial_eq() {
    <NewUser as Probe<_>>::not_partial_eq();
    <UserRecord as Probe<_>>::not_partial_eq();
    <UserPatch as Probe<_>>::not_partial_eq();
    <AuthUser as Probe<_>>::not_partial_eq();
    <Actor as Probe<_>>::not_partial_eq();
}

async fn signed(db: &Db, user: &UserRecord, name: &str, origin: TokenOrigin) -> i64 {
    let minted = MintedToken::mint().unwrap();
    db.create_token(
        NewToken::new(user.id(), name, minted.prefix(), *minted.digest(), None),
        origin,
        &AuditCtx::system(),
    )
    .await
    .unwrap()
    .id()
}

async fn token_names(db: &Db, user: &UserRecord) -> Vec<String> {
    db.tokens_for_user(user.id())
        .await
        .unwrap()
        .iter()
        .map(|t| t.name().to_owned())
        .collect()
}

async fn last_update_detail(db: &Db) -> serde_json::Value {
    let rows = db
        .audit(AuditFilter::new().action("user.update").limit(1))
        .await
        .unwrap();
    serde_json::from_str(rows[0].detail().unwrap()).unwrap()
}

#[tokio::test]
async fn a_password_change_ends_the_other_sign_ins_and_keeps_personal_tokens() {
    let (dir, db) = migrated_db().await;
    let bob = create_user(&db, "bob", "pw-123456", false).await;
    let ann = create_user(&db, "ann", "pw-123456", false).await;
    let keep = signed(&db, &bob, "keep", TokenOrigin::Session).await;
    let other = signed(&db, &bob, "other", TokenOrigin::Session).await;
    let sso = signed(&db, &bob, "sso", TokenOrigin::Oidc).await;
    signed(&db, &bob, "pat", TokenOrigin::Api).await;
    let legacy = signed(&db, &bob, "legacy", TokenOrigin::Session).await;
    rusqlite::Connection::open(dir.path().join("server.db"))
        .unwrap()
        .execute(
            "UPDATE tokens SET origin = 'unknown' WHERE id = ?1",
            [legacy],
        )
        .unwrap();
    signed(&db, &ann, "ann-laptop", TokenOrigin::Session).await;

    let patched = db
        .patch_user(
            "bob",
            UserPatch::default().password_hash("h2").keep_token(keep),
            &AuditCtx::system(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(patched.user().password_hash(), Some("h2"));
    assert_eq!(patched.ended_tokens(), [other, sso, legacy]);
    assert_eq!(token_names(&db, &bob).await, ["keep", "pat"]);
    assert_eq!(
        token_names(&db, &ann).await,
        ["ann-laptop"],
        "other users untouched"
    );
    assert_eq!(
        last_update_detail(&db).await,
        serde_json::json!({"fields": ["password"], "sessions_ended": 3})
    );
}

#[tokio::test]
async fn only_a_password_write_ends_sign_ins_and_without_a_kept_token_all_go() {
    let (_dir, db) = migrated_db().await;
    let bob = create_user(&db, "bob", "pw-123456", false).await;
    let first = signed(&db, &bob, "s1", TokenOrigin::Session).await;
    signed(&db, &bob, "pat", TokenOrigin::Api).await;

    let renamed = db
        .patch_user(
            "bob",
            UserPatch::default().display_name("Robert"),
            &AuditCtx::system(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(renamed.ended_tokens().is_empty());
    assert_eq!(token_names(&db, &bob).await, ["s1", "pat"]);
    assert_eq!(
        last_update_detail(&db).await,
        serde_json::json!({"fields": ["display_name"]}),
        "no count without a password change"
    );

    let reset = db
        .patch_user(
            "bob",
            UserPatch::default().password_hash("h2"),
            &AuditCtx::system(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reset.ended_tokens(), [first]);
    assert_eq!(token_names(&db, &bob).await, ["pat"]);

    let again = db
        .patch_user(
            "bob",
            UserPatch::default().password_hash("h3"),
            &AuditCtx::system(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(again.ended_tokens().is_empty());
    assert_eq!(
        last_update_detail(&db).await,
        serde_json::json!({"fields": ["password"], "sessions_ended": 0}),
        "zero is recorded"
    );

    signed(&db, &bob, "s2", TokenOrigin::Oidc).await;
    db.update_user(
        "bob",
        UserPatch::default().password_hash("h4"),
        &AuditCtx::system(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        token_names(&db, &bob).await,
        ["pat"],
        "update_user takes the same path"
    );
}
