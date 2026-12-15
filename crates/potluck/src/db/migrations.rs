//! Schema versioning: `PRAGMA user_version` counts the applied steps of [`MIGRATIONS`].

use rusqlite::Connection;

use super::DbError;

/// The schema steps in order; step `n` (1-based) brings the database to version `n`.
pub(crate) const MIGRATIONS: &[&str] = &[
    include_str!("migrations/0001_init.sql"),
    include_str!("migrations/0002_grant_subjects.sql"),
    include_str!("migrations/0003_audit.sql"),
    include_str!("migrations/0004_oidc_links.sql"),
    include_str!("migrations/0005_kind_shape.sql"),
    include_str!("migrations/0006_lookup_indexes.sql"),
    include_str!("migrations/0007_override_claims.sql"),
];

/// Applies the migrations past `PRAGMA user_version` in one transaction and sets
/// `user_version` to `migrations.len()`. A database already at that version is left untouched;
/// one past it is refused, and so is a step that leaves a dangling foreign key.
pub(crate) fn migrate_with(conn: &mut Connection, migrations: &[&str]) -> Result<u32, DbError> {
    let found = user_version(conn)?;
    let supported = u32::try_from(migrations.len()).map_err(|e| DbError::Sqlite(e.to_string()))?;
    if found > supported {
        return Err(DbError::SchemaTooNew { found, supported });
    }
    if found == supported {
        return Ok(found);
    }
    // A table rebuild drops a referenced table, which with foreign keys on would cascade-delete
    // its children. The pragma only changes outside a transaction, so it is switched off around
    // the whole run and restored on every path; `foreign_key_check` stands in before commit.
    let enforced: bool = conn.pragma_query_value(None, "foreign_keys", |r| r.get(0))?;
    conn.pragma_update(None, "foreign_keys", false)?;
    let result = apply(conn, &migrations[found as usize..], supported);
    let restored = conn.pragma_update(None, "foreign_keys", enforced);
    // The migration's own failure is the one worth reporting when both fail.
    let version = result?;
    restored?;
    Ok(version)
}

/// Runs `steps` and sets `user_version` to `supported` in one transaction, which a failing
/// step or a dangling foreign key rolls back whole.
fn apply(conn: &mut Connection, steps: &[&str], supported: u32) -> Result<u32, DbError> {
    let tx = conn.transaction()?;
    for sql in steps {
        tx.execute_batch(sql)?;
    }
    let dangling: i64 = tx.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
        r.get(0)
    })?;
    if dangling > 0 {
        // A rowid is null for a WITHOUT ROWID table.
        let (table, rowid, parent): (String, Option<i64>, String) = tx.query_row(
            "SELECT \"table\", rowid, parent FROM pragma_foreign_key_check LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let rowid = rowid.map_or_else(|| "?".to_owned(), |id| id.to_string());
        return Err(DbError::Sqlite(format!(
            "migration left {dangling} dangling foreign key reference(s), first: table {table} rowid {rowid} references {parent}"
        )));
    }
    tx.pragma_update(None, "user_version", supported)?;
    tx.commit()?;
    Ok(supported)
}

/// The schema version recorded in the file header.
pub(crate) fn user_version(conn: &Connection) -> Result<u32, DbError> {
    let v: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    u32::try_from(v).map_err(|_| DbError::Sqlite(format!("user_version {v} is negative")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> rusqlite::Connection {
        rusqlite::Connection::open_in_memory().unwrap()
    }

    #[test]
    fn applies_only_the_pending_migrations() {
        let mut c = conn();
        assert_eq!(
            migrate_with(&mut c, &["CREATE TABLE a (x INTEGER)"]).unwrap(),
            1,
            "first run"
        );
        // Re-running the first step would fail with "table a already exists"; it must be skipped.
        assert_eq!(
            migrate_with(
                &mut c,
                &["CREATE TABLE a (x INTEGER)", "CREATE TABLE b (y INTEGER)"]
            )
            .unwrap(),
            2,
            "only the pending step runs"
        );
        assert_eq!(user_version(&c).unwrap(), 2, "user_version follows");
    }

    #[test]
    fn a_failing_step_rolls_everything_back() {
        let mut c = conn();
        let err = migrate_with(
            &mut c,
            &["CREATE TABLE a (x INTEGER)", "CREATE TABLE a (x INTEGER)"],
        )
        .unwrap_err();
        assert!(matches!(err, DbError::Sqlite(_)), "got {err:?}");
        assert_eq!(user_version(&c).unwrap(), 0, "user_version is untouched");
        let tables: i64 = c
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0, "the first step's table was rolled back");
    }

    #[test]
    fn a_newer_schema_is_refused() {
        let mut c = conn();
        c.pragma_update(None, "user_version", 99).unwrap();
        let err = migrate_with(&mut c, MIGRATIONS).unwrap_err();
        assert!(
            matches!(
                err,
                DbError::SchemaTooNew {
                    found: 99,
                    supported: 7
                }
            ),
            "got {err:?}"
        );
    }

    #[test]
    fn the_shipped_migrations_apply_to_an_empty_database() {
        let mut c = conn();
        assert_eq!(
            migrate_with(&mut c, MIGRATIONS).unwrap(),
            7,
            "every shipped step applies cleanly"
        );
    }

    #[test]
    fn version_2_drops_grants_whose_subject_is_gone() {
        let mut c = conn();
        migrate_with(&mut c, &MIGRATIONS[..1]).unwrap();
        c.execute_batch(
            "INSERT INTO users (id, username, display_name, created_at) VALUES (1, 'bob', 'Bob', 'x');
             INSERT INTO teams (id, slug, name) VALUES (1, 'core', 'Core');
             INSERT INTO workspaces (id, team_id, slug, name, kind, default_branch, created_at)
                 VALUES (1, 1, 'api', 'API', 'apinata', 'main', 'x');
             INSERT INTO grants (workspace_id, subject_kind, subject_id, role) VALUES
                 (1, 'user', 1, 'read'), (1, 'team', 1, 'write'),
                 (1, 'user', 7, 'admin'), (1, 'team', 7, 'admin');",
        )
        .unwrap();
        assert_eq!(migrate_with(&mut c, MIGRATIONS).unwrap(), 7);
        let mut stmt = c
            .prepare("SELECT subject_kind, subject_id FROM grants ORDER BY 1, 2")
            .unwrap();
        let left: Vec<(String, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            left,
            [("team".to_owned(), 1), ("user".to_owned(), 1)],
            "only the grants of subjects that exist survive"
        );
    }

    #[test]
    fn version_3_adds_the_audit_table_with_its_actor_check() {
        let mut c = conn();
        assert_eq!(migrate_with(&mut c, MIGRATIONS).unwrap(), 7);
        c.execute(
            "INSERT INTO audit (at, action, actor_kind) VALUES ('2026-01-01T00:00:00Z', 'x.y', 'system')",
            [],
        )
        .unwrap();
        let err = c
            .execute(
                "INSERT INTO audit (at, action, actor_kind) VALUES ('2026-01-01T00:00:00Z', 'x.y', 'robot')",
                [],
            )
            .unwrap_err();
        assert!(err.to_string().contains("CHECK"), "{err}");
        let indexes: i64 = c
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND tbl_name = 'audit' \
                 AND name IN ('audit_actor', 'audit_workspace', 'audit_action', 'audit_at')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(indexes, 4);
    }

    #[test]
    fn version_3_applies_over_a_version_2_database() {
        let mut c = conn();
        migrate_with(&mut c, &MIGRATIONS[..2]).unwrap();
        assert_eq!(migrate_with(&mut c, &MIGRATIONS[..3]).unwrap(), 3);
        assert_eq!(user_version(&c).unwrap(), 3);
    }

    #[test]
    fn version_4_applies_over_a_version_3_database() {
        let mut c = conn();
        migrate_with(&mut c, &MIGRATIONS[..3]).unwrap();
        assert_eq!(migrate_with(&mut c, &MIGRATIONS[..4]).unwrap(), 4);
        let tables: i64 = c
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'oidc_links'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 1);
    }

    /// An in-memory connection set up as `Db::open` sets up its file, foreign keys on.
    fn conn_with_foreign_keys() -> rusqlite::Connection {
        let c = conn();
        c.pragma_update(None, "foreign_keys", true).unwrap();
        c
    }

    fn count(c: &rusqlite::Connection, sql: &str) -> i64 {
        c.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    fn foreign_keys(c: &rusqlite::Connection) -> i64 {
        c.pragma_query_value(None, "foreign_keys", |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn version_5_rebuilds_workspaces_without_losing_a_row() {
        let mut c = conn_with_foreign_keys();
        migrate_with(&mut c, &MIGRATIONS[..4]).unwrap();
        c.execute_batch(
            "INSERT INTO users (id, username, display_name, created_at) VALUES (1, 'bob', 'Bob', 'x');
             INSERT INTO teams (id, slug, name) VALUES (1, 'core', 'Core');
             INSERT INTO workspaces (id, team_id, slug, name, kind, default_branch, import_pending, created_at)
                 VALUES (3, 1, 'api', 'API', 'apinata', 'main', 0, 'x'),
                        (8, 1, 'db', 'DB', 'dbento', 'trunk', 1, 'y');
             INSERT INTO grants (workspace_id, subject_kind, subject_id, role) VALUES
                 (3, 'user', 1, 'read'), (8, 'team', 1, 'admin');
             INSERT INTO overrides (id, workspace_id, for_user_id, reason, armed_by, armed_at)
                 VALUES (1, 8, 1, 'import', 'root', 'x');
             INSERT INTO audit (at, action, actor_kind, workspace) VALUES ('x', 'workspace.create', 'system', 'core/db');",
        )
        .unwrap();
        assert_eq!(migrate_with(&mut c, &MIGRATIONS[..5]).unwrap(), 5);
        assert_eq!(foreign_keys(&c), 1, "foreign keys are back on");
        assert_eq!(
            count(
                &c,
                "SELECT count(*) FROM workspaces WHERE (id, slug, kind, default_branch, import_pending) IN (VALUES (3, 'api', 'apinata', 'main', 0), (8, 'db', 'dbento', 'trunk', 1))"
            ),
            2,
            "every workspace keeps its id and columns"
        );
        assert_eq!(count(&c, "SELECT count(*) FROM grants"), 2);
        assert_eq!(count(&c, "SELECT count(*) FROM overrides"), 1);
        assert_eq!(count(&c, "SELECT count(*) FROM audit"), 1);
        let ok: String = c
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ok, "ok");
        // The foreign keys still name workspaces: a dangling grant is refused, a delete cascades.
        assert!(c
            .execute("INSERT INTO grants (workspace_id, subject_kind, subject_id, role) VALUES (99, 'user', 1, 'read')", [])
            .is_err());
        c.execute("DELETE FROM workspaces WHERE id = 8", [])
            .unwrap();
        assert_eq!(count(&c, "SELECT count(*) FROM grants"), 1);
        assert_eq!(count(&c, "SELECT count(*) FROM overrides"), 0);
        // UNIQUE (team_id, slug) holds, and the kind is checked by shape only.
        let insert = |slug: &str, kind: &str| {
            c.execute(
                "INSERT INTO workspaces (team_id, slug, name, kind, default_branch, created_at) VALUES (1, ?1, 'N', ?2, 'main', 'x')",
                [slug, kind],
            )
        };
        assert!(insert("api", "apinata").is_err(), "slug is unique per team");
        insert("boards", "placemat").unwrap();
        insert("kebab", "some-kind_2").unwrap();
        for bad in [
            "",
            "Bad Kind",
            "UPPER",
            "dots.not",
            "a\0B!",
            &"a".repeat(65),
        ] {
            assert!(insert("x", bad).is_err(), "{bad:?} is refused");
        }
        assert!(
            c.execute("UPDATE workspaces SET import_pending = 2", [])
                .is_err(),
            "import_pending keeps its check"
        );
    }

    // A hand edit can leave a dangling row; a start with nothing to migrate must not trip on it.
    #[test]
    fn a_database_already_at_the_latest_version_is_left_alone() {
        let steps = ["CREATE TABLE p (id INTEGER PRIMARY KEY);
                      CREATE TABLE c (p INTEGER REFERENCES p(id));"];
        let mut c = conn();
        migrate_with(&mut c, &steps).unwrap();
        c.pragma_update(None, "foreign_keys", false).unwrap();
        c.execute("INSERT INTO c VALUES (5)", []).unwrap();
        c.pragma_update(None, "foreign_keys", true).unwrap();
        assert_eq!(migrate_with(&mut c, &steps).unwrap(), 1);
        assert_eq!(foreign_keys(&c), 1);
    }

    #[test]
    fn foreign_keys_stay_off_when_they_started_off() {
        let mut c = conn();
        c.pragma_update(None, "foreign_keys", false).unwrap();
        migrate_with(&mut c, &["CREATE TABLE a (x INTEGER)"]).unwrap();
        assert_eq!(foreign_keys(&c), 0, "after a migration that ran");
        migrate_with(
            &mut c,
            &["CREATE TABLE a (x INTEGER)", "CREATE TABLE a (x INTEGER)"],
        )
        .unwrap_err();
        assert_eq!(foreign_keys(&c), 0, "after a migration that failed");
    }

    #[test]
    fn version_6_indexes_the_token_and_team_lookups() {
        let mut c = conn();
        migrate_with(&mut c, &MIGRATIONS[..5]).unwrap();
        let plan = |c: &rusqlite::Connection, sql: &str| -> String {
            c.query_row(&format!("EXPLAIN QUERY PLAN {sql}"), [], |r| r.get(3))
                .unwrap()
        };
        let by_prefix = "SELECT id FROM tokens WHERE prefix = 'x'";
        let by_user = "SELECT team_id FROM team_members WHERE user_id = 1";
        assert!(plan(&c, by_prefix).starts_with("SCAN"), "before");
        assert_eq!(migrate_with(&mut c, &MIGRATIONS[..6]).unwrap(), 6);
        assert!(
            plan(&c, by_prefix).contains("INDEX tokens_prefix"),
            "{}",
            plan(&c, by_prefix)
        );
        assert!(
            plan(&c, by_user).contains("INDEX team_members_user"),
            "{}",
            plan(&c, by_user)
        );
    }

    #[test]
    fn version_7_adds_an_unset_claimed_at_to_overrides() {
        let mut c = conn();
        migrate_with(&mut c, &MIGRATIONS[..6]).unwrap();
        c.execute_batch(
            "INSERT INTO users (id, username, display_name, created_at) VALUES (1, 'bob', 'Bob', '2026-01-01T00:00:00Z');
             INSERT INTO teams (id, slug, name) VALUES (1, 'core', 'Core');
             INSERT INTO workspaces (id, team_id, slug, name, kind, default_branch, import_pending, created_at)
                 VALUES (1, 1, 'api', 'API', 'apinata', 'main', 0, '2026-01-01T00:00:00Z');
             INSERT INTO overrides (id, workspace_id, for_user_id, reason, armed_by, armed_at)
                 VALUES (5, 1, 1, 'import', 'system', '2026-01-01T00:00:00Z');",
        )
        .unwrap();
        assert_eq!(migrate_with(&mut c, MIGRATIONS).unwrap(), 7);
        let claimed: Option<String> = c
            .query_row("SELECT claimed_at FROM overrides WHERE id = 5", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            claimed, None,
            "an override armed before the upgrade starts unclaimed"
        );
        c.execute(
            "UPDATE overrides SET claimed_at = '2026-01-02T00:00:00Z' WHERE id = 5",
            [],
        )
        .unwrap();
    }

    #[test]
    fn foreign_keys_are_back_on_after_a_failed_migration() {
        let mut c = conn_with_foreign_keys();
        migrate_with(
            &mut c,
            &["CREATE TABLE a (x INTEGER)", "CREATE TABLE a (x INTEGER)"],
        )
        .unwrap_err();
        assert_eq!(foreign_keys(&c), 1);
    }

    #[test]
    fn a_migration_that_leaves_a_dangling_reference_is_rolled_back() {
        let mut c = conn_with_foreign_keys();
        let err = migrate_with(
            &mut c,
            &["CREATE TABLE p (id INTEGER PRIMARY KEY);
               CREATE TABLE c (p INTEGER REFERENCES p(id));
               INSERT INTO c VALUES (5);"],
        )
        .unwrap_err();
        let DbError::Sqlite(text) = &err else {
            panic!("got {err:?}");
        };
        assert_eq!(
            text,
            "migration left 1 dangling foreign key reference(s), first: table c rowid 1 references p"
        );
        assert_eq!(user_version(&c).unwrap(), 0, "user_version is untouched");
        assert_eq!(
            count(
                &c,
                "SELECT count(*) FROM sqlite_master WHERE name IN ('p', 'c')"
            ),
            0,
            "the step was rolled back"
        );
        assert_eq!(foreign_keys(&c), 1);
    }
}
