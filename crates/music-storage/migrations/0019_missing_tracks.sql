-- A missing file still owns its playlist slots, tags and kept original.
ALTER TABLE tracks ADD COLUMN missing INTEGER NOT NULL DEFAULT 0 CHECK (missing IN (0,1));
CREATE VIEW available_tracks AS SELECT * FROM tracks WHERE missing = 0;
