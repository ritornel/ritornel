-- A rejected release explains a miss. Only a match has a basis of its own.
ALTER TABLE release_identification ADD COLUMN near_json TEXT
  CHECK (near_json IS NULL OR
         (outcome = 'nothing' AND json_valid(near_json) AND json_type(near_json) = 'object'));
