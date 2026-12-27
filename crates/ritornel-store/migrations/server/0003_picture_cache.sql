-- What `cache/pictures/` holds: pictures that were downloaded, each in a file
-- named by its content hash. A picture is held when it has both a file and a row.

CREATE TABLE picture_cache (
  content_hash     BLOB PRIMARY KEY CHECK (length(content_hash) = 32),   -- as in `image.content_hash`
  pixel_hash       BLOB NOT NULL CHECK (length(pixel_hash) = 32),   -- of its size and its pixels as they are shown, so that one picture from two sources is known
  mime_type        TEXT NOT NULL CHECK (length(mime_type) > 0),
  width            INTEGER NOT NULL CHECK (width > 0),
  height           INTEGER NOT NULL CHECK (height > 0),
  size_bytes       INTEGER NOT NULL CHECK (size_bytes > 0),
  created_at_ms    INTEGER NOT NULL,
  last_used_at_ms  INTEGER NOT NULL
) STRICT;

CREATE INDEX picture_cache_lru ON picture_cache (last_used_at_ms, content_hash);
