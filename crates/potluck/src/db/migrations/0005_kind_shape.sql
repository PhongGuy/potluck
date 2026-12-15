-- Potluck schema version 5: the registry decides which workspace kinds exist, so the schema
-- checks only a kind's shape. SQLite cannot alter a CHECK, so the table is rebuilt; the runner
-- has foreign keys off, keeping grants and overrides through the DROP.

CREATE TABLE workspaces_new (
    id             INTEGER PRIMARY KEY,
    team_id        INTEGER NOT NULL REFERENCES teams(id),
    slug           TEXT    NOT NULL,
    name           TEXT    NOT NULL,
    kind           TEXT    NOT NULL
        CHECK (length(kind) BETWEEN 1 AND 64 AND kind NOT GLOB '*[^a-z0-9_-]*'
               AND instr(kind, char(0)) = 0),
    default_branch TEXT    NOT NULL,
    import_pending INTEGER NOT NULL DEFAULT 0 CHECK (import_pending IN (0, 1)),
    created_at     TEXT    NOT NULL,
    UNIQUE (team_id, slug)
) STRICT;

INSERT INTO workspaces_new (id, team_id, slug, name, kind, default_branch, import_pending, created_at)
    SELECT id, team_id, slug, name, kind, default_branch, import_pending, created_at FROM workspaces;

DROP TABLE workspaces;

ALTER TABLE workspaces_new RENAME TO workspaces;
