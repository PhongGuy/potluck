-- Potluck schema version 8: which door minted each token, so a password change can end the
-- sign-ins and keep personal access tokens. Older tokens are read off their creation audit row.

ALTER TABLE tokens ADD COLUMN origin TEXT NOT NULL DEFAULT 'unknown'
    CHECK (origin IN ('session', 'oidc', 'api', 'unknown'));

-- The backfill probes audit once per token; this index keeps that a lookup and is dropped
-- after, so the stored schema gains only the column.
CREATE INDEX audit_target_backfill ON audit (target_kind, target_id, id);

-- A row counts only if it names this token and was written within a minute of it; the newest
-- such row wins because token ids are reused. No row leaves the token unknown.
UPDATE tokens SET origin = coalesce((
    SELECT CASE
               WHEN a.action = 'token.create' THEN 'api'
               WHEN a.detail IS NULL THEN 'session'
               ELSE 'oidc'
           END
    FROM audit a
    WHERE a.target_kind = 'token'
      AND a.target_id = tokens.id
      AND a.action IN ('session.create', 'token.create')
      AND a.target_name = tokens.name
      AND unixepoch(a.at) - unixepoch(tokens.created_at) BETWEEN 0 AND 60
    ORDER BY a.id DESC
    LIMIT 1
), 'unknown');

DROP INDEX audit_target_backfill;
