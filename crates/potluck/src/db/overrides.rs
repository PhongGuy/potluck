//! The `overrides` rows and the push record: consuming an override and clearing the import
//! state happen in one transaction.

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::audit::{self, AuditAction, AuditCtx, Entry, OverrideUsed, PushRelaxed};
use super::workspaces::team_ws_name;
use super::{Db, DbError};
use crate::clock;
use crate::git::RefMove;

/// An `overrides` row with its workspace's `{team}/{ws}` name and the user's username.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OverrideRecord {
    id: i64,
    workspace: String,
    for_user: String,
    reason: String,
    armed_by: String,
    armed_at: String,
    consumed_at: Option<String>,
    consumed_refs: Option<Vec<RefMove>>,
    claimed_at: Option<String>,
}

impl OverrideRecord {
    /// The row id.
    pub fn id(&self) -> i64 {
        self.id
    }

    /// The workspace as `{team}/{ws}`.
    pub fn workspace(&self) -> &str {
        &self.workspace
    }

    /// The username the override is for.
    pub fn for_user(&self) -> &str {
        &self.for_user
    }

    /// Why it was armed.
    pub fn reason(&self) -> &str {
        &self.reason
    }

    /// The arming user's username, or `system`.
    pub fn armed_by(&self) -> &str {
        &self.armed_by
    }

    /// When it was armed, RFC 3339.
    pub fn armed_at(&self) -> &str {
        &self.armed_at
    }

    /// When a push consumed it, RFC 3339; `None` while armed.
    pub fn consumed_at(&self) -> Option<&str> {
        self.consumed_at.as_deref()
    }

    /// The refs the consuming push moved; `None` while armed.
    pub fn consumed_refs(&self) -> Option<&[RefMove]> {
        self.consumed_refs.as_deref()
    }

    /// When a push claimed it, RFC 3339; `None` while free.
    pub fn claimed_at(&self) -> Option<&str> {
        self.claimed_at.as_deref()
    }
}

/// An override one push holds. Dropped unkept, it is released: `claimed_at` returns to NULL
/// while the row is unconsumed. `keep` hands consumption to the push bookkeeping.
#[must_use]
#[non_exhaustive]
pub struct OverrideClaim {
    db: Db,
    workspace_id: i64,
    id: i64,
    kept: bool,
}

impl OverrideClaim {
    /// The claimed override's id.
    pub fn id(&self) -> i64 {
        self.id
    }

    /// Leaves the row claimed for the push bookkeeping to consume; returns its id.
    pub fn keep(mut self) -> i64 {
        self.kept = true;
        self.id
    }
}

impl Drop for OverrideClaim {
    // Drop cannot await, so the release is queued on the database thread. A lost release
    // leaves the row claimed, which fails closed: the next start consumes it.
    fn drop(&mut self) {
        if self.kept {
            return;
        }
        let (id, workspace_id) = (self.id, self.workspace_id);
        let queued = self.db.submit(move |conn| {
            conn.execute(
                "UPDATE overrides SET claimed_at = NULL \
                 WHERE id = ?1 AND workspace_id = ?2 AND consumed_at IS NULL",
                [id, workspace_id],
            )?;
            Ok(())
        });
        if let Err(err) = queued {
            tracing::debug!(error = %err, override_id = id, "could not release an override claim");
        }
    }
}

impl std::fmt::Debug for OverrideClaim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OverrideClaim")
            .field("id", &self.id)
            .field("workspace_id", &self.workspace_id)
            .finish_non_exhaustive()
    }
}

/// What `disarm_override` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Disarmed {
    /// The armed row is gone.
    Removed,
    /// It had been consumed; history keeps it.
    Consumed,
    /// No such override on this workspace.
    Missing,
    /// A push holds it right now.
    InUse,
}

/// What `record_push` changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Recorded {
    override_consumed: bool,
    import_cleared: bool,
}

impl Recorded {
    /// Whether the given override was armed and is now consumed.
    pub fn override_consumed(&self) -> bool {
        self.override_consumed
    }

    /// Whether the workspace was in import state and is no longer.
    pub fn import_cleared(&self) -> bool {
        self.import_cleared
    }
}

/// One safety rule an accepted push relaxed on one ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Relaxation {
    ref_name: String,
    old: String,
    new: String,
    rule: &'static str,
}

impl Relaxation {
    /// `ref_name` moved from `old` to `new` under the relaxed `rule`.
    pub(crate) fn new(ref_name: &str, old: &str, new: &str, rule: &'static str) -> Self {
        Self {
            ref_name: ref_name.to_owned(),
            old: old.to_owned(),
            new: new.to_owned(),
            rule,
        }
    }

    /// The ref moved.
    pub(crate) fn ref_name(&self) -> &str {
        &self.ref_name
    }

    /// The relaxed rule.
    pub(crate) fn rule(&self) -> &'static str {
        self.rule
    }
}

const OVERRIDE_SELECT: &str = "SELECT o.id, t.slug || '/' || w.slug, u.username, o.reason, \
     o.armed_by, o.armed_at, o.consumed_at, o.consumed_refs, o.claimed_at FROM overrides o \
     JOIN workspaces w ON w.id = o.workspace_id JOIN teams t ON t.id = w.team_id \
     JOIN users u ON u.id = o.for_user_id";

// `consumed_refs` was written by `record_push`, so JSON that does not parse is a storage fault
// and surfaces as a SQLite conversion error.
fn override_from_row(row: &Row<'_>) -> rusqlite::Result<OverrideRecord> {
    let consumed_refs = row
        .get::<_, Option<String>>(7)?
        .map(|json| serde_json::from_str::<Vec<RefMove>>(&json))
        .transpose()
        .map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, err.into())
        })?;
    Ok(OverrideRecord {
        id: row.get(0)?,
        workspace: row.get(1)?,
        for_user: row.get(2)?,
        reason: row.get(3)?,
        armed_by: row.get(4)?,
        armed_at: row.get(5)?,
        consumed_at: row.get(6)?,
        consumed_refs,
        claimed_at: row.get(8)?,
    })
}

/// The override's audit entry: target `override` named by its user, and the workspace as
/// `{team}/{ws}`. It reads the row, so a disarm calls it before the delete.
pub(super) fn override_entry(
    conn: &Connection,
    action: AuditAction,
    id: i64,
) -> rusqlite::Result<Entry> {
    let (workspace_id, for_user): (i64, String) = conn.query_row(
        "SELECT o.workspace_id, u.username FROM overrides o \
         JOIN users u ON u.id = o.for_user_id WHERE o.id = ?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let workspace =
        team_ws_name(conn, workspace_id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    Ok(Entry::new(action)
        .target("override", Some(id), Some(&for_user))
        .workspace(&workspace))
}

impl Db {
    /// The workspace's overrides, oldest first.
    pub async fn list_overrides(&self, workspace_id: i64) -> Result<Vec<OverrideRecord>, DbError> {
        self.call(move |conn| {
            let sql = format!("{OVERRIDE_SELECT} WHERE o.workspace_id = ?1 ORDER BY o.id");
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map([workspace_id], override_from_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    /// One override, if it belongs to the workspace.
    pub async fn override_by_id(
        &self,
        workspace_id: i64,
        id: i64,
    ) -> Result<Option<OverrideRecord>, DbError> {
        self.call(move |conn| {
            let sql = format!("{OVERRIDE_SELECT} WHERE o.id = ?1 AND o.workspace_id = ?2");
            Ok(conn
                .query_row(&sql, [id, workspace_id], override_from_row)
                .optional()?)
        })
        .await
    }

    /// Claims an armed override for one push: stamps `claimed_at` only while the row is
    /// unconsumed and unclaimed, so `Some` goes to exactly one caller. A caller that goes away
    /// before the reply leaves the row released.
    pub async fn claim_override(
        &self,
        workspace_id: i64,
        id: i64,
    ) -> Result<Option<OverrideClaim>, DbError> {
        // The guard is built on the database thread, so a reply nobody receives drops it there
        // and releases the row.
        let db = self.clone();
        self.call(move |conn| {
            let changed = conn.execute(
                "UPDATE overrides SET claimed_at = ?1 WHERE id = ?2 AND workspace_id = ?3 \
                 AND consumed_at IS NULL AND claimed_at IS NULL",
                params![clock::now_rfc3339(), id, workspace_id],
            )?;
            Ok((changed == 1).then(|| OverrideClaim {
                db,
                workspace_id,
                id,
                kept: false,
            }))
        })
        .await
    }

    /// Removes an armed, unclaimed override and writes its `override.disarm` row in one
    /// transaction; see `Disarmed`. Only `Removed` writes a row.
    pub async fn disarm_override(
        &self,
        workspace_id: i64,
        id: i64,
        ctx: &AuditCtx,
    ) -> Result<Disarmed, DbError> {
        let ctx = ctx.clone();
        // One transaction, so nothing can consume the row between the look and the delete, and
        // a failed audit insert keeps it armed.
        self.call(move |conn| {
            let tx = conn.transaction()?;
            let found: Option<(Option<String>, Option<String>)> = tx
                .query_row(
                    "SELECT consumed_at, claimed_at FROM overrides \
                     WHERE id = ?1 AND workspace_id = ?2",
                    [id, workspace_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            match found {
                None => Ok(Disarmed::Missing),
                Some((Some(_), _)) => Ok(Disarmed::Consumed),
                Some((None, Some(_))) => Ok(Disarmed::InUse),
                Some((None, None)) => {
                    let entry = override_entry(&tx, AuditAction::OverrideDisarm, id)?;
                    tx.execute(
                        "DELETE FROM overrides WHERE id = ?1 AND workspace_id = ?2",
                        [id, workspace_id],
                    )?;
                    audit::insert(&tx, &ctx, &entry)?;
                    tx.commit()?;
                    Ok(Disarmed::Removed)
                }
            }
        })
        .await
    }

    /// Consumes an override whose push's moves cannot be read: `consumed_at = now`,
    /// `consumed_refs` NULL, and `override.use` by `pusher` with `{refs: null, unknown: true}`,
    /// in one transaction. True when it was unconsumed; the import state is not touched.
    pub async fn consume_unknown(
        &self,
        workspace_id: i64,
        id: i64,
        pusher: &str,
    ) -> Result<bool, DbError> {
        let pusher = pusher.to_owned();
        let used = OverrideUsed {
            refs: None,
            unknown: true,
            interrupted: false,
        };
        self.call(move |conn| {
            let tx = conn.transaction()?;
            let consumed = tx.execute(
                "UPDATE overrides SET consumed_at = ?1, consumed_refs = NULL \
                 WHERE id = ?2 AND workspace_id = ?3 AND consumed_at IS NULL",
                params![clock::now_rfc3339(), id, workspace_id],
            )? > 0;
            if consumed {
                let pusher_id: i64 = tx.query_row(
                    "SELECT id FROM users WHERE username = ?1",
                    [&pusher],
                    |row| row.get(0),
                )?;
                let entry = override_entry(&tx, AuditAction::OverrideUse, id)?.detail(&used)?;
                audit::insert(&tx, &AuditCtx::user(pusher_id, &pusher), &entry)?;
            }
            tx.commit()?;
            Ok(consumed)
        })
        .await
    }

    /// At startup: every claimed, unconsumed override becomes consumed with `consumed_refs`
    /// NULL, each with an `override.use` by `system` detailed `{refs: null, interrupted: true}`,
    /// in one transaction. Returns how many.
    pub async fn reconcile_claims(&self) -> Result<usize, DbError> {
        let used = OverrideUsed {
            refs: None,
            unknown: false,
            interrupted: true,
        };
        self.call(move |conn| {
            let tx = conn.transaction()?;
            let ids = tx
                .prepare(
                    "SELECT id FROM overrides \
                     WHERE claimed_at IS NOT NULL AND consumed_at IS NULL ORDER BY id",
                )?
                .query_map([], |row| row.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let now = clock::now_rfc3339();
            for &id in &ids {
                tx.execute(
                    "UPDATE overrides SET consumed_at = ?1, consumed_refs = NULL WHERE id = ?2",
                    params![now, id],
                )?;
                let entry = override_entry(&tx, AuditAction::OverrideUse, id)?.detail(&used)?;
                audit::insert(&tx, &AuditCtx::system(), &entry)?;
            }
            tx.commit()?;
            Ok(ids.len())
        })
        .await
    }

    /// Records an accepted push in one transaction: `override_id` (when given and still armed)
    /// gets `consumed_at = now` and `consumed_refs = moves` as JSON, and the workspace's
    /// `import_pending` becomes 0. A consume also writes `override.use` with `pusher`, looked up
    /// by username, as its actor; a missing pusher is `DbError::Sqlite`. An `override_id` that is
    /// no longer armed (consumed by another push, or disarmed) means this push ran unscanned on
    /// it, so each move gets a `push.relaxation` row with the rule `unscanned_push`. All persist
    /// or none does.
    pub async fn record_push(
        &self,
        workspace_id: i64,
        override_id: Option<i64>,
        moves: &[RefMove],
        pusher: &str,
    ) -> Result<Recorded, DbError> {
        let pusher = pusher.to_owned();
        let used = OverrideUsed {
            refs: Some(moves.len()),
            unknown: false,
            interrupted: false,
        };
        let refs = serde_json::to_string(moves)
            .map_err(|err| DbError::Sqlite(format!("could not encode the moved refs: {err}")))?;
        let moved: Vec<(String, String, String)> = moves
            .iter()
            .map(|m| {
                (
                    m.ref_name().to_owned(),
                    m.old().to_owned(),
                    m.new_sha().to_owned(),
                )
            })
            .collect();
        self.call(move |conn| {
            // An error at any step drops `tx` uncommitted, which rolls the consume back.
            let tx = conn.transaction()?;
            let override_consumed = match override_id {
                Some(id) => {
                    tx.execute(
                        "UPDATE overrides SET consumed_at = ?1, consumed_refs = ?2 \
                         WHERE id = ?3 AND workspace_id = ?4 AND consumed_at IS NULL",
                        params![clock::now_rfc3339(), refs, id, workspace_id],
                    )? > 0
                }
                None => false,
            };
            if let (true, Some(id)) = (override_consumed, override_id) {
                // Users are never deleted, so no row here is a storage fault.
                let pusher_id: i64 = tx.query_row(
                    "SELECT id FROM users WHERE username = ?1",
                    [&pusher],
                    |row| row.get(0),
                )?;
                let entry = override_entry(&tx, AuditAction::OverrideUse, id)?.detail(&used)?;
                audit::insert(&tx, &AuditCtx::user(pusher_id, &pusher), &entry)?;
            }
            if let (false, Some(id)) = (override_consumed, override_id)
                && let Some(workspace) = team_ws_name(&tx, workspace_id)?
            {
                let pusher_id: i64 = tx.query_row(
                    "SELECT id FROM users WHERE username = ?1",
                    [&pusher],
                    |row| row.get(0),
                )?;
                let ctx = AuditCtx::user(pusher_id, &pusher);
                for (ref_name, old, new) in &moved {
                    let detail = PushRelaxed {
                        ref_name,
                        old,
                        new,
                        rule: "unscanned_push",
                        override_id: Some(id),
                    };
                    let entry = Entry::new(AuditAction::PushRelaxation)
                        .target("workspace", Some(workspace_id), Some(&workspace))
                        .workspace(&workspace)
                        .detail(&detail)?;
                    audit::insert(&tx, &ctx, &entry)?;
                }
            }
            let import_cleared = tx.execute(
                "UPDATE workspaces SET import_pending = 0 WHERE id = ?1 AND import_pending = 1",
                [workspace_id],
            )? > 0;
            tx.commit()?;
            Ok(Recorded {
                override_consumed,
                import_cleared,
            })
        })
        .await
    }
    /// Writes one `push.relaxation` row per finding in one transaction: actor `pusher`, looked up
    /// by username, target and workspace the workspace by `{team}/{ws}`, and detail `PushRelaxed`
    /// naming `override_id`. Returns false, writing nothing, when the workspace is gone; a missing
    /// pusher is `DbError::Sqlite`. All rows persist or none does.
    pub(crate) async fn record_relaxations(
        &self,
        workspace_id: i64,
        pusher: &str,
        override_id: Option<i64>,
        found: &[Relaxation],
    ) -> Result<bool, DbError> {
        let pusher = pusher.to_owned();
        let found = found.to_vec();
        self.call(move |conn| {
            let tx = conn.transaction()?;
            let Some(workspace) = team_ws_name(&tx, workspace_id)? else {
                return Ok(false);
            };
            let pusher_id: i64 = tx.query_row(
                "SELECT id FROM users WHERE username = ?1",
                [&pusher],
                |row| row.get(0),
            )?;
            let ctx = AuditCtx::user(pusher_id, &pusher);
            for r in &found {
                let detail = PushRelaxed {
                    ref_name: &r.ref_name,
                    old: &r.old,
                    new: &r.new,
                    rule: r.rule,
                    override_id,
                };
                let entry = Entry::new(AuditAction::PushRelaxation)
                    .target("workspace", Some(workspace_id), Some(&workspace))
                    .workspace(&workspace)
                    .detail(&detail)?;
                audit::insert(&tx, &ctx, &entry)?;
            }
            tx.commit()?;
            Ok(true)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::push::ZERO_SHA;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    /// A migrated database with user `bob`, team `core`, workspace `core/api` in import state,
    /// and one armed override for bob; returns `(dir, db, workspace_id, override_id)`.
    async fn seeded() -> (tempfile::TempDir, Db, i64, i64) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("server.db")).unwrap();
        db.migrate().await.unwrap();
        let (ws, ov) = db
            .call(|c| {
                c.execute_batch(
                    "INSERT INTO users (id, username, display_name, created_at) VALUES (1, 'bob', 'Bob', '2026-01-01T00:00:00Z');
                     INSERT INTO teams (id, slug, name) VALUES (1, 'core', 'Core');
                     INSERT INTO workspaces (id, team_id, slug, name, kind, default_branch, import_pending, created_at)
                         VALUES (1, 1, 'api', 'API', 'apinata', 'main', 1, '2026-01-01T00:00:00Z');
                     INSERT INTO overrides (id, workspace_id, for_user_id, reason, armed_by, armed_at)
                         VALUES (5, 1, 1, 'import', 'system', '2026-01-01T00:00:00Z');",
                )?;
                Ok((1, 5))
            })
            .await
            .unwrap();
        (dir, db, ws, ov)
    }

    async fn import_pending(db: &Db) -> bool {
        db.call(|c| {
            Ok(c.query_row(
                "SELECT import_pending FROM workspaces WHERE id = 1",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn record_push_consumes_the_override_and_clears_the_import_state_together() {
        let (_dir, db, ws, ov) = seeded().await;
        let moves = vec![
            RefMove::new("refs/heads/main", ZERO_SHA, A),
            RefMove::new("refs/tags/v1", ZERO_SHA, A),
        ];
        let done = db.record_push(ws, Some(ov), &moves, "bob").await.unwrap();
        assert!(
            done.override_consumed() && done.import_cleared(),
            "{done:?}"
        );
        let row = db.override_by_id(ws, ov).await.unwrap().unwrap();
        assert_eq!(row.workspace(), "core/api");
        assert_eq!(row.for_user(), "bob");
        assert_eq!(row.armed_by(), "system");
        assert!(row.consumed_at().is_some());
        assert_eq!(row.consumed_refs(), Some(moves.as_slice()));
        assert!(!import_pending(&db).await);
        let again = db.record_push(ws, Some(ov), &moves, "bob").await.unwrap();
        assert!(
            !again.override_consumed() && !again.import_cleared(),
            "nothing left to change: {again:?}"
        );
        let none = db.record_push(ws, None, &moves, "bob").await.unwrap();
        assert!(!none.override_consumed(), "no override given");
        assert_eq!(
            db.override_by_id(2, ov).await.unwrap(),
            None,
            "another workspace does not see it"
        );
    }

    #[tokio::test]
    async fn a_failure_after_the_consume_rolls_the_consume_back() {
        let (_dir, db, ws, ov) = seeded().await;
        db.call(|c| {
            Ok(c.execute_batch(
                "CREATE TRIGGER boom BEFORE UPDATE OF import_pending ON workspaces BEGIN SELECT RAISE(ABORT, 'boom'); END",
            )?)
        })
        .await
        .unwrap();
        let err = db
            .record_push(
                ws,
                Some(ov),
                &[RefMove::new("refs/heads/main", ZERO_SHA, A)],
                "bob",
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, DbError::Sqlite(ref m) if m.contains("boom")),
            "got {err:?}"
        );
        let row = db.override_by_id(ws, ov).await.unwrap().unwrap();
        assert_eq!(row.consumed_at(), None, "the consume did not persist");
        assert_eq!(row.consumed_refs(), None);
        assert!(
            import_pending(&db).await,
            "the import state did not change either"
        );
    }

    fn relaxation(ref_name: &str, old: &str, new: &str, rule: &'static str) -> Relaxation {
        Relaxation::new(ref_name, old, new, rule)
    }

    async fn relaxation_rows(db: &Db) -> Vec<super::super::audit::AuditRecord> {
        let filter = super::super::audit::AuditFilter::new().action("push.relaxation");
        let mut rows = db.audit(filter).await.unwrap();
        rows.reverse();
        rows
    }

    #[tokio::test]
    async fn each_relaxation_is_one_push_relaxation_row_by_the_pusher() {
        let (_dir, db, ws, ov) = seeded().await;
        let b = "b".repeat(40);
        let found = [
            relaxation("refs/heads/main", A, &b, "force_push"),
            relaxation("refs/tags/v1", A, ZERO_SHA, "tag_delete"),
        ];
        let written = db
            .record_relaxations(ws, "bob", Some(ov), &found)
            .await
            .unwrap();
        assert!(written);
        let rows = relaxation_rows(&db).await;
        let shape: Vec<_> = rows
            .iter()
            .map(|r| {
                (
                    r.actor_kind().to_owned(),
                    r.actor_id(),
                    r.actor_name().map(str::to_owned),
                    r.target_kind().map(str::to_owned),
                    r.target_id(),
                    r.target_name().map(str::to_owned),
                    r.workspace().map(str::to_owned),
                    serde_json::from_str::<serde_json::Value>(r.detail().unwrap()).unwrap(),
                )
            })
            .collect();
        let row = |detail: serde_json::Value| {
            (
                "user".to_owned(),
                Some(1),
                Some("bob".to_owned()),
                Some("workspace".to_owned()),
                Some(ws),
                Some("core/api".to_owned()),
                Some("core/api".to_owned()),
                detail,
            )
        };
        assert_eq!(
            shape,
            [
                row(
                    serde_json::json!({"ref": "refs/heads/main", "old": A, "new": b, "rule": "force_push", "override": ov})
                ),
                row(
                    serde_json::json!({"ref": "refs/tags/v1", "old": A, "new": ZERO_SHA, "rule": "tag_delete", "override": ov})
                ),
            ]
        );
        // The rows are change rows: only the change class prunes them.
        let later = "2999-01-01T00:00:00Z";
        assert_eq!(
            db.prune_audit(super::super::audit::AuditClass::SignInFailures, later, 100)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            db.prune_audit(super::super::audit::AuditClass::Changes, later, 100)
                .await
                .unwrap(),
            2
        );
    }

    #[tokio::test]
    async fn without_an_override_the_detail_names_none() {
        let (_dir, db, ws, _) = seeded().await;
        let found = [relaxation("refs/notes/x", ZERO_SHA, A, "ref_namespace")];
        assert!(
            db.record_relaxations(ws, "bob", None, &found)
                .await
                .unwrap()
        );
        let rows = relaxation_rows(&db).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(rows[0].detail().unwrap()).unwrap(),
            serde_json::json!({"ref": "refs/notes/x", "old": ZERO_SHA, "new": A, "rule": "ref_namespace", "override": null})
        );
    }

    #[tokio::test]
    async fn one_failed_insert_writes_none_of_the_rows() {
        let (_dir, db, ws, _) = seeded().await;
        db.call(|c| {
            Ok(c.execute_batch(
                "CREATE TRIGGER boom BEFORE INSERT ON audit WHEN NEW.detail LIKE '%refs/tags/v2%' BEGIN SELECT RAISE(ABORT, 'boom'); END",
            )?)
        })
        .await
        .unwrap();
        let found = [
            relaxation("refs/tags/v1", A, ZERO_SHA, "tag_delete"),
            relaxation("refs/tags/v2", A, ZERO_SHA, "tag_delete"),
        ];
        let err = db
            .record_relaxations(ws, "bob", None, &found)
            .await
            .unwrap_err();
        assert!(
            matches!(err, DbError::Sqlite(ref m) if m.contains("boom")),
            "got {err:?}"
        );
        assert!(relaxation_rows(&db).await.is_empty(), "all or none");
    }

    #[tokio::test]
    async fn a_deleted_workspace_gets_no_row() {
        let (_dir, db, _, _) = seeded().await;
        let found = [relaxation("refs/heads/main", A, ZERO_SHA, "branch_delete")];
        assert!(
            !db.record_relaxations(99, "bob", None, &found)
                .await
                .unwrap()
        );
        assert!(relaxation_rows(&db).await.is_empty());
    }

    #[tokio::test]
    async fn list_and_disarm() {
        let (_dir, db, ws, ov) = seeded().await;
        let list = db.list_overrides(ws).await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id(), ov);
        assert_eq!(list[0].reason(), "import");
        assert_eq!(
            db.disarm_override(2, ov, &AuditCtx::system())
                .await
                .unwrap(),
            Disarmed::Missing,
            "wrong workspace"
        );
        assert_eq!(
            db.disarm_override(ws, 99, &AuditCtx::system())
                .await
                .unwrap(),
            Disarmed::Missing
        );
        assert_eq!(
            db.disarm_override(ws, ov, &AuditCtx::system())
                .await
                .unwrap(),
            Disarmed::Removed
        );
        assert_eq!(
            db.disarm_override(ws, ov, &AuditCtx::system())
                .await
                .unwrap(),
            Disarmed::Missing
        );
        assert!(db.list_overrides(ws).await.unwrap().is_empty());
        db.call(|c| {
            Ok(c.execute_batch(
                "INSERT INTO overrides (id, workspace_id, for_user_id, reason, armed_by, armed_at) VALUES (6, 1, 1, 'again', 'root', '2026-01-02T00:00:00Z')",
            )?)
        })
        .await
        .unwrap();
        db.record_push(
            ws,
            Some(6),
            &[RefMove::new("refs/heads/main", ZERO_SHA, A)],
            "bob",
        )
        .await
        .unwrap();
        assert_eq!(
            db.disarm_override(ws, 6, &AuditCtx::system())
                .await
                .unwrap(),
            Disarmed::Consumed
        );
        assert_eq!(
            db.list_overrides(ws).await.unwrap().len(),
            1,
            "a consumed override stays in history"
        );
    }

    #[tokio::test]
    async fn a_claim_is_exclusive_and_a_dropped_claim_releases_it() {
        let (_dir, db, ws, ov) = seeded().await;
        let first = db
            .claim_override(ws, ov)
            .await
            .unwrap()
            .expect("an armed override is claimable");
        assert_eq!(first.id(), ov);
        assert!(
            db.claim_override(ws, ov).await.unwrap().is_none(),
            "a claimed override cannot be claimed twice"
        );
        assert!(
            db.claim_override(2, ov).await.unwrap().is_none(),
            "another workspace cannot claim it"
        );
        let row = db.override_by_id(ws, ov).await.unwrap().unwrap();
        assert!(row.claimed_at().is_some(), "the claim is stamped");
        assert_eq!(row.consumed_at(), None, "a claim is not a consume");
        assert_eq!(
            db.armed_override(ws, 1).await.unwrap(),
            None,
            "a claimed override is not offered to the next push"
        );
        drop(first);
        // The release is queued on the one database thread ahead of the next call.
        let row = db.override_by_id(ws, ov).await.unwrap().unwrap();
        assert_eq!(
            row.claimed_at(),
            None,
            "dropped unkept, the claim is released"
        );
        assert_eq!(db.armed_override(ws, 1).await.unwrap(), Some(ov));
        let again = db
            .claim_override(ws, ov)
            .await
            .unwrap()
            .expect("released, so claimable again");
        assert_eq!(again.keep(), ov);
        let row = db.override_by_id(ws, ov).await.unwrap().unwrap();
        assert!(row.claimed_at().is_some(), "a kept claim stays claimed");
    }

    #[tokio::test]
    async fn a_consumed_override_is_never_claimed_and_a_late_release_leaves_it_consumed() {
        let (_dir, db, ws, ov) = seeded().await;
        let claim = db.claim_override(ws, ov).await.unwrap().unwrap();
        let moves = [RefMove::new("refs/heads/main", ZERO_SHA, A)];
        assert!(
            db.record_push(ws, Some(ov), &moves, "bob")
                .await
                .unwrap()
                .override_consumed(),
            "a claimed override is consumed by its push"
        );
        drop(claim);
        let row = db.override_by_id(ws, ov).await.unwrap().unwrap();
        assert!(row.consumed_at().is_some(), "still consumed");
        assert!(
            db.claim_override(ws, ov).await.unwrap().is_none(),
            "a consumed override cannot be claimed"
        );
    }

    #[tokio::test]
    async fn a_second_armed_override_serves_while_the_first_is_claimed() {
        let (_dir, db, ws, ov) = seeded().await;
        db.call(|c| {
            Ok(c.execute_batch(
                "INSERT INTO overrides (id, workspace_id, for_user_id, reason, armed_by, armed_at) VALUES (6, 1, 1, 'again', 'root', '2026-01-02T00:00:00Z')",
            )?)
        })
        .await
        .unwrap();
        let _held = db.claim_override(ws, ov).await.unwrap().unwrap();
        assert_eq!(db.armed_override(ws, 1).await.unwrap(), Some(6));
    }

    #[tokio::test]
    async fn a_claim_whose_caller_went_away_is_released() {
        let (_dir, db, ws, ov) = seeded().await;
        // Hold the database thread so the claim job is queued but unrun when its caller drops.
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let blocker = tokio::spawn({
            let db = db.clone();
            async move {
                db.call(move |_| {
                    started_tx.send(()).unwrap();
                    go_rx.recv().unwrap();
                    Ok(())
                })
                .await
            }
        });
        started_rx.await.unwrap();
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(50),
                db.claim_override(ws, ov)
            )
            .await
            .is_err(),
            "the claim is queued behind the blocker"
        );
        go_tx.send(()).unwrap();
        blocker.await.unwrap().unwrap();
        // The ping runs after the claim job, which queues the release before it ends.
        db.ping().await.unwrap();
        let row = db.override_by_id(ws, ov).await.unwrap().unwrap();
        assert_eq!(row.claimed_at(), None, "an undelivered claim is released");
    }

    async fn audit_rows(db: &Db, action: &str) -> Vec<super::super::audit::AuditRecord> {
        let filter = super::super::audit::AuditFilter::new().action(action);
        let mut rows = db.audit(filter).await.unwrap();
        rows.reverse();
        rows
    }

    fn detail(row: &super::super::audit::AuditRecord) -> serde_json::Value {
        serde_json::from_str(row.detail().expect("a detail")).unwrap()
    }

    #[tokio::test]
    async fn an_unknown_outcome_consumes_the_claimed_override_with_no_refs() {
        let (_dir, db, ws, ov) = seeded().await;
        db.claim_override(ws, ov).await.unwrap().unwrap().keep();
        assert!(db.consume_unknown(ws, ov, "bob").await.unwrap());
        let row = db.override_by_id(ws, ov).await.unwrap().unwrap();
        assert!(row.consumed_at().is_some());
        assert_eq!(row.consumed_refs(), None, "the moved refs are not known");
        let used = audit_rows(&db, "override.use").await;
        assert_eq!(used.len(), 1);
        assert_eq!(
            (
                used[0].actor_kind(),
                used[0].actor_name(),
                used[0].target_id()
            ),
            ("user", Some("bob"), Some(ov))
        );
        assert_eq!(
            detail(&used[0]),
            serde_json::json!({"refs": null, "unknown": true})
        );
        assert!(
            !db.consume_unknown(ws, ov, "bob").await.unwrap(),
            "an override is consumed once"
        );
        assert_eq!(audit_rows(&db, "override.use").await.len(), 1);
        assert!(import_pending(&db).await, "the import state is left alone");
    }

    // The state change and its audit row stand or fall together.
    #[tokio::test]
    async fn a_failed_audit_row_leaves_the_override_as_it_was() {
        let (_dir, db, ws, ov) = seeded().await;
        db.claim_override(ws, ov).await.unwrap().unwrap().keep();
        db.call(|c| {
            Ok(c.execute_batch(
                "CREATE TRIGGER boom BEFORE INSERT ON audit BEGIN SELECT RAISE(ABORT, 'boom'); END",
            )?)
        })
        .await
        .unwrap();
        let boom = |err: DbError| matches!(err, DbError::Sqlite(ref m) if m.contains("boom"));
        assert!(boom(db.consume_unknown(ws, ov, "bob").await.unwrap_err()));
        let row = db.override_by_id(ws, ov).await.unwrap().unwrap();
        assert_eq!(row.consumed_at(), None, "not used up without its audit row");
        assert!(boom(db.reconcile_claims().await.unwrap_err()));
        let row = db.override_by_id(ws, ov).await.unwrap().unwrap();
        assert_eq!(row.consumed_at(), None, "the reconcile rolled back too");
        // Still claimed, so the next start can try again.
        assert!(db.claim_override(ws, ov).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_known_push_still_records_its_ref_count() {
        let (_dir, db, ws, ov) = seeded().await;
        db.record_push(
            ws,
            Some(ov),
            &[RefMove::new("refs/heads/main", ZERO_SHA, A)],
            "bob",
        )
        .await
        .unwrap();
        let used = audit_rows(&db, "override.use").await;
        assert_eq!(detail(&used[0]), serde_json::json!({"refs": 1}));
    }

    #[tokio::test]
    async fn reconcile_consumes_only_claimed_overrides_as_interrupted() {
        let (_dir, db, ws, ov) = seeded().await;
        db.call(|c| {
            Ok(c.execute_batch(
                "INSERT INTO overrides (id, workspace_id, for_user_id, reason, armed_by, armed_at) VALUES (6, 1, 1, 'free', 'root', '2026-01-02T00:00:00Z')",
            )?)
        })
        .await
        .unwrap();
        db.claim_override(ws, ov).await.unwrap().unwrap().keep();
        assert_eq!(db.reconcile_claims().await.unwrap(), 1);
        let claimed = db.override_by_id(ws, ov).await.unwrap().unwrap();
        assert!(
            claimed.consumed_at().is_some(),
            "a crash mid-push uses the override up"
        );
        assert_eq!(claimed.consumed_refs(), None);
        let free = db.override_by_id(ws, 6).await.unwrap().unwrap();
        assert_eq!(
            (free.consumed_at(), free.claimed_at()),
            (None, None),
            "an unclaimed override stays armed"
        );
        let used = audit_rows(&db, "override.use").await;
        assert_eq!(used.len(), 1);
        assert_eq!(
            (used[0].actor_kind(), used[0].target_id()),
            ("system", Some(ov))
        );
        assert_eq!(
            detail(&used[0]),
            serde_json::json!({"refs": null, "interrupted": true})
        );
        assert_eq!(
            db.reconcile_claims().await.unwrap(),
            0,
            "nothing left to reconcile"
        );
    }

    #[tokio::test]
    async fn a_claimed_override_cannot_be_disarmed_until_released() {
        let (_dir, db, ws, ov) = seeded().await;
        let claim = db.claim_override(ws, ov).await.unwrap().unwrap();
        assert_eq!(
            db.disarm_override(ws, ov, &AuditCtx::system())
                .await
                .unwrap(),
            Disarmed::InUse
        );
        assert!(
            db.override_by_id(ws, ov).await.unwrap().is_some(),
            "the row stays"
        );
        assert!(
            audit_rows(&db, "override.disarm").await.is_empty(),
            "no disarm row"
        );
        drop(claim);
        assert_eq!(
            db.disarm_override(ws, ov, &AuditCtx::system())
                .await
                .unwrap(),
            Disarmed::Removed
        );
    }
}
