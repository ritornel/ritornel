-- =============================================================================
-- Ritornel library.db, migration 0011: an endpoint for each player rather than
-- each server, so that a hub's external players are told apart from its own,
-- and what a listen was rendered on. See "External players" in
-- docs/internals/history.md.
--
-- A server's own player has the server's ID, so each endpoint already here
-- takes its server's. A listen recorded before this says nothing of what it
-- was rendered on, and nothing is said for it: observation_listen is
-- immutable.
--
-- Nothing is made again: a new column is added where it is, whatever the
-- number of rows.
--
-- This file is never edited once it has shipped: the runner keeps a checksum
-- of every migration it applied and refuses to start if one has changed. A
-- change to the schema is a new numbered file.
-- =============================================================================

-- The player of a 'player' endpoint, and NULL for every other. Its server_id is the server that drives it.
ALTER TABLE history_endpoint ADD COLUMN player_pid BLOB CHECK (player_pid IS NULL OR length(player_pid) = 16);

UPDATE history_endpoint
SET player_pid = (SELECT public_id FROM server WHERE server.id = history_endpoint.server_id)
WHERE kind = 'player';

-- Each player is one endpoint.
DROP INDEX history_endpoint_player;
CREATE UNIQUE INDEX history_endpoint_player ON history_endpoint (player_pid) WHERE kind = 'player';

-- A unique index lets any number of NULLs in, and a column added to a table that has rows cannot say this in a CHECK.
CREATE TRIGGER history_endpoint_player_named
BEFORE INSERT ON history_endpoint
WHEN (NEW.kind = 'player') <> (NEW.player_pid IS NOT NULL)
BEGIN
  SELECT RAISE(ABORT, 'a player endpoint names its player, and no other does');
END;

CREATE TRIGGER history_endpoint_player_stays_named
BEFORE UPDATE ON history_endpoint
WHEN (NEW.kind = 'player') <> (NEW.player_pid IS NOT NULL)
BEGIN
  SELECT RAISE(ABORT, 'a player endpoint names its player, and no other does');
END;

-- The hardware a listen's sound came out of, and how that hardware played it, where the player says. Ingest takes only the contract's words. They are not listed here, so a word added later makes nothing again: observation_listen is immutable and grows with every listen.
ALTER TABLE observation_listen ADD COLUMN device_kind TEXT CHECK (device_kind IS NULL OR length(device_kind) > 0);
ALTER TABLE observation_listen ADD COLUMN via TEXT CHECK (via IS NULL OR length(via) > 0);
