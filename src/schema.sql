-- Schema of /data/index.db (docs/PLAN.md 4.10).
--
-- The app sets journal_mode=WAL and foreign_keys=ON when it opens the DB;
-- those are connection settings, not part of the schema.

-- ==============================================================================
-- Index: rebuildable by a rescan
-- ==============================================================================
--
-- On a schema change these tables are dropped and rebuilt by a rescan.

CREATE TABLE files (                  -- FLAC files only
  id          INTEGER PRIMARY KEY,
  path        TEXT NOT NULL UNIQUE,   -- relative to the library root, '/'-separated
  size        INTEGER NOT NULL,       -- size + mtime: re-read tags only if changed
  mtime       INTEGER NOT NULL,       -- nanoseconds since the Unix epoch
  audio_md5   BLOB,                   -- STREAMINFO MD5 (16 bytes), feeds MUSICLIB_SYNC
  sample_rate INTEGER, bits INTEGER, channels INTEGER, duration_ms INTEGER,
  pictures    INTEGER NOT NULL,       -- embedded pictures, in PICTURE blocks or comments
  album_id    INTEGER REFERENCES albums(id)
);

-- Vorbis comments: one row per value. Keys are upper-cased, as TagLib reads
-- them; spelling variants such as MUSICBRAINZ ALBUM ID/MUSICBRAINZ_ALBUMID stay
-- distinct, which is what lets the problems view show them.
CREATE TABLE tags (
  file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
  key     TEXT NOT NULL,
  pos     INTEGER NOT NULL,           -- position in TagLib's field list
  value   TEXT NOT NULL,
  PRIMARY KEY (file_id, key, pos)
);

-- Albums are grouped by tags, not by directory: albumartist (else artist) + album.
-- Recomputed on every scan.
CREATE TABLE albums (
  id INTEGER PRIMARY KEY,
  albumartist TEXT, album TEXT, year TEXT
);

-- The folders that should hold a folder.jpg, for "missing folder.jpg": each
-- folder with FLAC files in it.
CREATE TABLE dirs (
  path TEXT PRIMARY KEY,
  has_folder_jpg INTEGER NOT NULL
);

-- ==============================================================================
-- Undo journal: exists nowhere else
-- ==============================================================================
--
-- On a schema change these tables are migrated, never dropped.

CREATE TABLE batches (
  id         INTEGER PRIMARY KEY,
  created_at INTEGER NOT NULL,
  summary    TEXT NOT NULL,           -- "Edit tags: 12 files", "Rename album X"
  undone_at  INTEGER
);

CREATE TABLE changes (
  batch_id INTEGER NOT NULL REFERENCES batches(id),
  seq      INTEGER NOT NULL,          -- undo replays in reverse order
  kind     TEXT NOT NULL,             -- 'tag' | 'move' | 'cover' | 'art'
  path     TEXT NOT NULL,
  key      TEXT,                      -- tag: key; old/new = JSON value arrays
  old      TEXT,                      -- move: old/new = paths
  new      TEXT,                      -- cover: new = SHA-256 of the file created
                                      -- art: new = SHA-256 of the PICTURE block, old = the block
                                      --   (a BLOB, in the batch's first row with that hash only),
                                      --   key = 'block' | 'comment'
  PRIMARY KEY (batch_id, seq)
);

PRAGMA user_version = 1;
