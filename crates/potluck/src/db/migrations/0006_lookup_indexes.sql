-- Potluck schema version 6: indexes for the two lookups every authenticated request makes,
-- a token by its prefix and a user's teams.

CREATE INDEX tokens_prefix ON tokens(prefix);
CREATE INDEX team_members_user ON team_members(user_id);
