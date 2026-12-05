-- Member-anchored entity identity (entity, entity_origin_memory,
-- entity_emptied_memory, entity_successor), unified curation_decision log,
-- and library_meta.history_input_revision.

-- Track when catalog or placement inputs to derived history last changed.
ALTER TABLE library_meta ADD COLUMN history_input_revision INTEGER NOT NULL DEFAULT 0;
UPDATE library_meta SET history_input_revision = rev;

-- [identity|durable] Immutable unified entity registry across artists,
-- recordings, release groups, releases, and tracks.
CREATE TABLE entity (
  id           INTEGER PRIMARY KEY,
  kind         TEXT NOT NULL CHECK (kind IN ('artist', 'recording', 'release_group', 'release', 'track')),
  public_uuid  BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  rev          INTEGER NOT NULL,
  UNIQUE (id, kind)
) STRICT;

CREATE TRIGGER entity_no_update
BEFORE UPDATE ON entity
BEGIN
  SELECT RAISE(ABORT, 'entity is immutable');
END;

CREATE TRIGGER entity_no_delete
BEFORE DELETE ON entity
BEGIN
  SELECT RAISE(ABORT, 'entity is immutable');
END;

-- [identity|durable] Founding live source items recorded once per entity at
-- creation so member-anchored re-identification survives merges and undos
-- without before_json snapshots.
CREATE TABLE entity_origin_memory (
  entity_id       INTEGER NOT NULL REFERENCES entity(id),
  source_item_id  INTEGER NOT NULL REFERENCES source_item(id),
  rev             INTEGER NOT NULL,
  PRIMARY KEY (entity_id, source_item_id)
) STRICT;

CREATE TRIGGER entity_origin_memory_no_update
BEFORE UPDATE ON entity_origin_memory
BEGIN
  SELECT RAISE(ABORT, 'entity_origin_memory is immutable');
END;

CREATE TRIGGER entity_origin_memory_no_delete
BEFORE DELETE ON entity_origin_memory
BEGIN
  SELECT RAISE(ABORT, 'entity_origin_memory is immutable');
END;

-- [identity|durable] Departing live source items snapshotted when a previously
-- live entity empties, cleared again if that entity becomes live. Preserves
-- edits made after member churn before emptying.
CREATE TABLE entity_emptied_memory (
  entity_id       INTEGER NOT NULL REFERENCES entity(id),
  source_item_id  INTEGER NOT NULL REFERENCES source_item(id),
  rev             INTEGER NOT NULL,
  PRIMARY KEY (entity_id, source_item_id)
) STRICT;

-- [identity|rebuildable] Derived single-hop successor lookup for merged or
-- emptied entities, replacing redirect_to_id / canonical_id columns on catalog
-- tables.
CREATE TABLE entity_successor (
  entity_id     INTEGER PRIMARY KEY,
  kind          TEXT NOT NULL CHECK (kind IN ('artist', 'recording', 'release_group', 'release', 'track')),
  successor_id  INTEGER NOT NULL CHECK (successor_id <> entity_id),
  rev           INTEGER NOT NULL,
  FOREIGN KEY (entity_id, kind) REFERENCES entity (id, kind),
  FOREIGN KEY (successor_id, kind) REFERENCES entity (id, kind)
) STRICT;

-- [curation|decision] Unified append-only curation log with explicit
-- withdrawals and enforced decision_origin vs. actor attribution.
CREATE TABLE curation_decision (
  id                  INTEGER PRIMARY KEY,
  public_uuid         BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  kind                TEXT NOT NULL CHECK (kind IN (
                        'confirm',
                        'decline',
                        'stop_asking',
                        'keep_apart',
                        'metadata_edit',
                        'exclude',
                        'alias',
                        'entity_merge',
                        'release_group_choice',
                        'group_presentation',
                        'group_preferred_release',
                        'withdraw'
                      )),
  decision_origin     TEXT NOT NULL CHECK (decision_origin IN ('actor', 'resolver', 'rule')),
  actor_kind          TEXT CHECK (actor_kind IN ('person', 'agent', 'server')),
  actor_session_uuid  BLOB CHECK (actor_session_uuid IS NULL OR length(actor_session_uuid) = 16),
  record              TEXT NOT NULL CHECK (json_valid(record)),
  withdraws_id        INTEGER REFERENCES curation_decision(id),
  decided_at_ms       INTEGER NOT NULL,
  rev                 INTEGER NOT NULL,
  CHECK ((decision_origin = 'actor') = (actor_kind IS NOT NULL)),
  CHECK (actor_session_uuid IS NULL OR decision_origin = 'actor'),
  CHECK ((kind = 'withdraw') = (withdraws_id IS NOT NULL))
) STRICT;

CREATE UNIQUE INDEX curation_decision_withdrawn
  ON curation_decision (withdraws_id)
  WHERE withdraws_id IS NOT NULL;

CREATE INDEX curation_decision_kind ON curation_decision (kind, id);

CREATE TRIGGER curation_decision_withdraws_decision
BEFORE INSERT ON curation_decision
WHEN NEW.withdraws_id IS NOT NULL
  AND NOT EXISTS (
    SELECT 1 FROM curation_decision
    WHERE id = NEW.withdraws_id AND kind <> 'withdraw'
  )
BEGIN
  SELECT RAISE(ABORT, 'a withdrawal must target a non-withdraw curation_decision');
END;

CREATE TRIGGER curation_decision_no_update
BEFORE UPDATE ON curation_decision
BEGIN
  SELECT RAISE(ABORT, 'curation_decision is immutable');
END;

CREATE TRIGGER curation_decision_no_delete
BEFORE DELETE ON curation_decision
BEGIN
  SELECT RAISE(ABORT, 'curation_decision is immutable');
END;

CREATE TRIGGER curation_decision_no_replace
BEFORE INSERT ON curation_decision
WHEN EXISTS (
  SELECT 1 FROM curation_decision
  WHERE id = NEW.id
     OR public_uuid = NEW.public_uuid
     OR (NEW.withdraws_id IS NOT NULL AND withdraws_id = NEW.withdraws_id)
)
BEGIN
  SELECT RAISE(ABORT, 'curation_decision is immutable');
END;

-- Populate entity registry using deterministic collision-free kind tags:
--   artist        -> id * 8 + 1
--   recording     -> id * 8 + 2
--   release_group -> id * 8 + 3
--   release       -> id * 8 + 4
--   track         -> id * 8 + 5
INSERT INTO entity (id, kind, public_uuid, rev)
SELECT id * 8 + 1, 'artist', public_id, rev FROM artist
UNION ALL
SELECT id * 8 + 2, 'recording', public_id, rev FROM recording
UNION ALL
SELECT id * 8 + 3, 'release_group', public_id, rev FROM release_group
UNION ALL
SELECT id * 8 + 4, 'release', public_id, rev FROM release
UNION ALL
SELECT id * 8 + 5, 'track', public_id, rev FROM track_appearance;

-- Stage file-to-entity membership once across all four catalog kinds (plus any
-- pre-answer release_group / release / track / recording bindings captured in
-- standing answer.before_json) to seed entity_origin_memory and
-- entity_emptied_memory.
CREATE TEMP TABLE _mig_member (
  entity_id        INTEGER NOT NULL,
  source_item_id   INTEGER NOT NULL,
  rev              INTEGER NOT NULL,
  superseded_at_ms INTEGER,
  retired_at_ms    INTEGER
);

INSERT INTO _mig_member (entity_id, source_item_id, rev, superseded_at_ms, retired_at_ms)
SELECT a.recording_id * 8 + 2, a.source_item_id, a.rev, a.superseded_at_ms, si.retired_at_ms
FROM assignment a
JOIN source_item si ON si.id = a.source_item_id
WHERE si.item_kind = 'file'
UNION ALL
SELECT a.appearance_id * 8 + 5, a.source_item_id, a.rev, a.superseded_at_ms, si.retired_at_ms
FROM assignment a
JOIN source_item si ON si.id = a.source_item_id
WHERE si.item_kind = 'file' AND a.appearance_id IS NOT NULL
UNION ALL
SELECT ta.release_id * 8 + 4, a.source_item_id, a.rev, a.superseded_at_ms, si.retired_at_ms
FROM assignment a
JOIN source_item si ON si.id = a.source_item_id
JOIN track_appearance ta ON ta.id = a.appearance_id
WHERE si.item_kind = 'file' AND ta.release_id IS NOT NULL
UNION ALL
SELECT rel.release_group_id * 8 + 3, a.source_item_id, a.rev, a.superseded_at_ms, si.retired_at_ms
FROM assignment a
JOIN source_item si ON si.id = a.source_item_id
JOIN track_appearance ta ON ta.id = a.appearance_id
JOIN release rel ON rel.id = ta.release_id
WHERE si.item_kind = 'file';

-- Include pre-answer entity membership from all non-undo answer.before_json
-- rows (including later-undone answers whose moved files stayed away under
-- another overlapping answer) so emptied release groups and other entities keep
-- their UUIDs if undone after upgrade.
WITH kind_map(field, tag) AS (
  VALUES ('recording', 2), ('appearance', 5), ('release', 4), ('group', 3)
)
INSERT INTO _mig_member (entity_id, source_item_id, rev, superseded_at_ms, retired_at_ms)
SELECT CAST(json_extract(w.value, '$.' || km.field) AS INTEGER) * 8 + km.tag,
       si.id, a.rev, a.answered_at_ms, si.retired_at_ms
FROM answer a
JOIN json_each(a.before_json, '$.items') w
JOIN kind_map km
  ON json_type(w.value, '$.' || km.field) = 'integer'
JOIN source_item si ON si.id = CAST(json_extract(w.value, '$.item') AS INTEGER)
WHERE a.verb <> 'undo' AND si.item_kind = 'file'
  AND json_type(a.before_json, '$.items') = 'array'
  AND json_type(w.value, '$.item') = 'integer';

CREATE INDEX _mig_member_entity ON _mig_member (entity_id, superseded_at_ms, retired_at_ms);

-- Seed entity_emptied_memory for currently empty entities from the most recent
-- departing file(s) across both reassignment and file retirement.
WITH departed AS (
  SELECT
    entity_id,
    source_item_id,
    rev,
    CASE
      WHEN superseded_at_ms IS NOT NULL AND retired_at_ms IS NOT NULL
        THEN min(superseded_at_ms, retired_at_ms)
      ELSE coalesce(superseded_at_ms, retired_at_ms)
    END AS departed_at_ms
  FROM _mig_member
  WHERE superseded_at_ms IS NOT NULL OR retired_at_ms IS NOT NULL
)
INSERT OR IGNORE INTO entity_emptied_memory (entity_id, source_item_id, rev)
SELECT d.entity_id, d.source_item_id, max(d.rev)
FROM departed d
WHERE NOT EXISTS (
  SELECT 1 FROM _mig_member cur
  WHERE cur.entity_id = d.entity_id
    AND cur.superseded_at_ms IS NULL AND cur.retired_at_ms IS NULL
)
AND d.departed_at_ms = (
  SELECT max(d2.departed_at_ms) FROM departed d2
  WHERE d2.entity_id = d.entity_id
)
GROUP BY d.entity_id, d.source_item_id;

-- Seed entity_origin_memory from current live file assignments, excluding
-- files remembered by an emptied entity of the same kind so undoing a
-- pre-upgrade merge restores both native and guest UUIDs (v0.1 does not
-- distinguish a guest from a native file that earlier left an unrelated
-- now-empty entity; this affects only split tie-breaks).
WITH emptied_item AS (
  SELECT DISTINCT source_item_id, entity_id % 8 AS kind_tag
  FROM entity_emptied_memory
)
INSERT INTO entity_origin_memory (entity_id, source_item_id, rev)
SELECT m.entity_id, m.source_item_id, max(m.rev)
FROM _mig_member m
LEFT JOIN emptied_item em
  ON em.source_item_id = m.source_item_id AND em.kind_tag = m.entity_id % 8
WHERE m.superseded_at_ms IS NULL AND m.retired_at_ms IS NULL
  AND em.source_item_id IS NULL
GROUP BY m.entity_id, m.source_item_id;

DROP TABLE _mig_member;

-- Seed derived entity_successor from existing redirect chains (flattened to
-- canonical_id).
INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
SELECT id * 8 + 1, 'artist', canonical_id * 8 + 1, rev
FROM artist WHERE redirect_to_id IS NOT NULL AND canonical_id <> id
UNION ALL
SELECT id * 8 + 2, 'recording', canonical_id * 8 + 2, rev
FROM recording WHERE redirect_to_id IS NOT NULL AND canonical_id <> id
UNION ALL
SELECT id * 8 + 4, 'release', canonical_id * 8 + 4, rev
FROM release WHERE redirect_to_id IS NOT NULL AND canonical_id <> id
UNION ALL
SELECT id * 8 + 5, 'track', canonical_id * 8 + 5, rev
FROM track_appearance WHERE redirect_to_id IS NOT NULL AND canonical_id <> id;

-- Format answer proposal_public_id UUID strings once.
CREATE TEMP TABLE _mig_answer_uuid (
  answer_id     INTEGER PRIMARY KEY,
  proposal_uuid TEXT
);

INSERT INTO _mig_answer_uuid (answer_id, proposal_uuid)
SELECT
  id,
  CASE WHEN proposal_public_id IS NOT NULL THEN lower(
    substr(hex(proposal_public_id), 1, 8) || '-' ||
    substr(hex(proposal_public_id), 9, 4) || '-' ||
    substr(hex(proposal_public_id), 13, 4) || '-' ||
    substr(hex(proposal_public_id), 17, 4) || '-' ||
    substr(hex(proposal_public_id), 21, 12)
  ) END
FROM answer
WHERE verb <> 'undo';

-- Migrate non-undo answer rows into curation_decision first so subsequent
-- withdrawal rows can reference them by original answer.id.
INSERT INTO curation_decision
  (id, public_uuid, kind, decision_origin, actor_kind, actor_session_uuid,
   record, withdraws_id, decided_at_ms, rev)
SELECT
  a.id,
  a.public_id,
  CASE a.verb
    WHEN 'confirm'     THEN 'confirm'
    WHEN 'decline'     THEN 'decline'
    WHEN 'stop_asking' THEN 'stop_asking'
    WHEN 'apart'       THEN 'keep_apart'
  END,
  CASE WHEN a.actor_kind = 'rule' THEN 'rule' ELSE 'actor' END,
  CASE WHEN a.actor_kind = 'rule' THEN NULL ELSE a.actor_kind END,
  CASE WHEN a.actor_kind = 'rule' THEN NULL ELSE a.actor_session_pid END,
  CASE
    WHEN a.verb = 'confirm' THEN json_object(
      'proposalKind', a.kind,
      'proposalId', u.proposal_uuid,
      'proposalFingerprint', a.proposal_fingerprint,
      'candidate', a.candidate,
      'values', json((
        SELECT json_group_array(json_object(
          'item', v.source_item_id,
          'field', v.field,
          'ordinal', v.ordinal,
          'value', v.value,
          'origin', v.origin
        ))
        FROM (
          SELECT source_item_id, field, ordinal, value, origin
          FROM answer_value WHERE answer_id = a.id
          ORDER BY id
        ) v
      )),
      'joins', CASE WHEN EXISTS (SELECT 1 FROM answer_join j WHERE j.answer_id = a.id) THEN json_object(
        'album', (SELECT j.album_mbid FROM answer_join j WHERE j.answer_id = a.id LIMIT 1),
        'releases', json((
          SELECT json_group_array(j.row_id * 8 + 4)
          FROM (SELECT row_id FROM answer_join WHERE answer_id = a.id AND entity = 'release' ORDER BY row_id) j
        )),
        'groups', json((
          SELECT json_group_array(j.row_id * 8 + 3)
          FROM (SELECT row_id FROM answer_join WHERE answer_id = a.id AND entity = 'release_group' ORDER BY row_id) j
        ))
      ) END,
      'dependsOn', json((
        SELECT json_group_array(d.depends_on_answer_id)
        FROM (SELECT depends_on_answer_id FROM answer_dependency WHERE answer_id = a.id ORDER BY depends_on_answer_id) d
      )),
      'layoutVersion', a.layout_version,
      'readerVersion', a.reader_version,
      'proposerVersion', a.proposer_version,
      'evidence', json(a.evidence_json)
    )
    WHEN a.verb IN ('decline', 'stop_asking') THEN json_object(
      'proposalKind', a.kind,
      'proposalId', u.proposal_uuid,
      'proposalFingerprint', a.proposal_fingerprint,
      'candidate', CASE WHEN a.verb = 'decline'
        THEN coalesce((SELECT r.candidate FROM answer_rule r WHERE r.answer_id = a.id), a.candidate) END,
      'about', CASE WHEN a.verb = 'stop_asking'
        THEN (SELECT r.about FROM answer_rule r WHERE r.answer_id = a.id) END,
      'items', json((
        SELECT json_group_array(ri.source_item_id)
        FROM (
          SELECT ri.source_item_id
          FROM answer_rule r
          JOIN answer_rule_item ri ON ri.rule_id = r.id
          WHERE r.answer_id = a.id AND ri.side = 0
          ORDER BY ri.source_item_id
        ) ri
      )),
      'layoutVersion', a.layout_version,
      'readerVersion', a.reader_version,
      'proposerVersion', a.proposer_version,
      'evidence', json(a.evidence_json)
    )
    WHEN a.verb = 'apart' THEN json_object(
      'about', coalesce((SELECT r.about FROM answer_rule r WHERE r.answer_id = a.id), 'album'),
      'left', json((
        SELECT json_group_array(ri.source_item_id)
        FROM (
          SELECT ri.source_item_id
          FROM answer_rule r
          JOIN answer_rule_item ri ON ri.rule_id = r.id
          WHERE r.answer_id = a.id AND ri.side = 0
          ORDER BY ri.source_item_id
        ) ri
      )),
      'right', json((
        SELECT json_group_array(ri.source_item_id)
        FROM (
          SELECT ri.source_item_id
          FROM answer_rule r
          JOIN answer_rule_item ri ON ri.rule_id = r.id
          WHERE r.answer_id = a.id AND ri.side = 1
          ORDER BY ri.source_item_id
        ) ri
      )),
      'layoutVersion', a.layout_version,
      'readerVersion', a.reader_version,
      'proposerVersion', a.proposer_version,
      'evidence', json(a.evidence_json)
    )
  END,
  NULL,
  a.answered_at_ms,
  a.rev
FROM answer a
JOIN _mig_answer_uuid u ON u.answer_id = a.id
ORDER BY a.id;

DROP TABLE _mig_answer_uuid;

-- Migrate undo answers as withdraw decisions.
INSERT INTO curation_decision
  (id, public_uuid, kind, decision_origin, actor_kind, actor_session_uuid,
   record, withdraws_id, decided_at_ms, rev)
SELECT
  a.id,
  a.public_id,
  'withdraw',
  CASE WHEN a.actor_kind = 'rule' THEN 'rule' ELSE 'actor' END,
  CASE WHEN a.actor_kind = 'rule' THEN NULL ELSE a.actor_kind END,
  CASE WHEN a.actor_kind = 'rule' THEN NULL ELSE a.actor_session_pid END,
  json_object('evidence', json(a.evidence_json)),
  a.undoes_answer_id,
  a.answered_at_ms,
  a.rev
FROM answer a
WHERE a.verb = 'undo'
ORDER BY a.id;

-- Migrate metadata_edit rows (preserving both active edits and withdrawn audit
-- history via matching withdraw rows; fail loudly if any nonzero ordinal row exists).
-- Note: in v0.1 withdrawing an edit overwrote its `rev`, so a migrated withdrawn
-- edit and its matching `withdraw` row carry the withdrawal's revision.
CREATE TEMP TABLE _mig_edit (
  old_id  INTEGER PRIMARY KEY,
  new_id  INTEGER NOT NULL,
  ordinal INTEGER NOT NULL CHECK (ordinal = 0)
);

INSERT INTO _mig_edit (old_id, new_id, ordinal)
SELECT id, (SELECT coalesce(max(id), 0) FROM curation_decision) + row_number() OVER (ORDER BY id), ordinal
FROM metadata_edit;

INSERT INTO curation_decision
  (id, public_uuid, kind, decision_origin, actor_kind, actor_session_uuid,
   record, withdraws_id, decided_at_ms, rev)
SELECT
  me.new_id,
  unhex(printf('00000000000040008001%012x', m.id)),
  'metadata_edit',
  'actor',
  m.actor_kind,
  m.actor_session_pid,
  json_object(
    'entityKind', CASE m.entity_kind WHEN 'track_appearance' THEN 'track' ELSE m.entity_kind END,
    'entityId', CASE m.entity_kind
      WHEN 'artist'           THEN m.entity_id * 8 + 1
      WHEN 'recording'        THEN m.entity_id * 8 + 2
      WHEN 'release_group'    THEN m.entity_id * 8 + 3
      WHEN 'release'          THEN m.entity_id * 8 + 4
      WHEN 'track_appearance' THEN m.entity_id * 8 + 5
    END,
    'field', m.field,
    'value', m.value
  ),
  NULL,
  m.edited_at_ms,
  m.rev
FROM metadata_edit m
JOIN _mig_edit me ON me.old_id = m.id
ORDER BY m.id;

INSERT INTO curation_decision
  (public_uuid, kind, decision_origin, actor_kind, actor_session_uuid,
   record, withdraws_id, decided_at_ms, rev)
SELECT
  unhex(printf('00000000000040008002%012x', m.id)),
  'withdraw',
  'actor',
  CASE WHEN lr.client_kind IS NOT NULL THEN lr.client_kind ELSE m.actor_kind END,
  CASE WHEN lr.client_kind IS NOT NULL THEN lr.client_session_pid ELSE m.actor_session_pid END,
  '{}',
  me.new_id,
  m.withdrawn_at_ms,
  m.rev
FROM metadata_edit m
JOIN _mig_edit me ON me.old_id = m.id
LEFT JOIN library_revision lr ON lr.rev = m.rev
WHERE m.withdrawn_at_ms IS NOT NULL
ORDER BY m.id;

DROP TABLE _mig_edit;

-- Migrate identity_exclusion rows.
INSERT INTO curation_decision
  (public_uuid, kind, decision_origin, actor_kind, actor_session_uuid,
   record, withdraws_id, decided_at_ms, rev)
SELECT
  unhex(printf('00000000000040008003%012x', e.id)),
  'exclude',
  'actor',
  e.actor_kind,
  e.actor_session_pid,
  json_object(
    'sourceItemId', e.source_item_id,
    'recordingId', e.recording_id * 8 + 2,
    'reason', e.reason
  ),
  NULL,
  e.created_at_ms,
  e.rev
FROM identity_exclusion e
ORDER BY e.id;

-- Migrate owner-taught alias_observation rows (resolver-learned rows are
-- derived and discarded at cutover).
INSERT INTO curation_decision
  (public_uuid, kind, decision_origin, actor_kind, actor_session_uuid,
   record, withdraws_id, decided_at_ms, rev)
SELECT
  unhex(printf('00000000000040008004%012x', o.id)),
  'alias',
  'actor',
  d.actor_kind,
  d.actor_session_pid,
  json_object(
    'scope', o.scope,
    'nameA', o.name_a,
    'nameB', o.name_b,
    'spellingA', o.spelling_a,
    'spellingB', o.spelling_b,
    'normalizerVersion', o.normalizer_version
  ),
  NULL,
  o.observed_at_ms,
  o.rev
FROM alias_observation o
JOIN identity_decision d ON d.id = o.decision_id
WHERE d.actor_kind <> 'resolver'
ORDER BY o.id;

-- Migrate standing owner manual redirects (redirects not created by standing
-- answer_redirect rows) into entity_merge decisions, preserving each immediate
-- redirect_to_id edge and its recorded attribution (identity_decision or
-- library_revision) rather than flattening through answer redirects.
INSERT INTO curation_decision
  (public_uuid, kind, decision_origin, actor_kind, actor_session_uuid,
   record, withdraws_id, decided_at_ms, rev)
SELECT
  unhex(printf('00000000000040008005%012x', m.from_id)),
  'entity_merge',
  CASE WHEN d.actor_kind = 'resolver' THEN 'resolver' ELSE 'actor' END,
  CASE WHEN d.actor_kind = 'resolver' THEN NULL
       WHEN d.id IS NOT NULL THEN d.actor_kind
       ELSE coalesce(lr.client_kind, 'person') END,
  CASE WHEN d.actor_kind = 'resolver' THEN NULL
       WHEN d.id IS NOT NULL THEN d.actor_session_pid
       ELSE lr.client_session_pid END,
  json_object(
    'entityKind', m.kind,
    'fromEntityId', m.from_id,
    'toEntityId', m.to_id
  ),
  NULL,
  coalesce(d.decided_at_ms, lr.committed_at_ms, 0),
  coalesce(d.rev, m.rev)
FROM (
  SELECT 'artist' AS kind, 'artist' AS legacy_kind,
         id AS old_from, redirect_to_id AS old_to,
         id * 8 + 1 AS from_id, redirect_to_id * 8 + 1 AS to_id, rev
  FROM artist
  WHERE redirect_to_id IS NOT NULL AND redirect_to_id <> id
  UNION ALL
  SELECT 'recording', 'recording',
         r.id, r.redirect_to_id,
         r.id * 8 + 2, r.redirect_to_id * 8 + 2, r.rev
  FROM recording r
  WHERE r.redirect_to_id IS NOT NULL AND r.redirect_to_id <> r.id
    AND NOT EXISTS (
      SELECT 1 FROM answer_redirect ar
      WHERE ar.entity = 'recording' AND ar.row_id = r.id AND ar.to_id = r.redirect_to_id
        AND NOT EXISTS (SELECT 1 FROM answer u WHERE u.undoes_answer_id = ar.answer_id)
    )
  UNION ALL
  SELECT 'release', 'release',
         rel.id, rel.redirect_to_id,
         rel.id * 8 + 4, rel.redirect_to_id * 8 + 4, rel.rev
  FROM release rel
  WHERE rel.redirect_to_id IS NOT NULL AND rel.redirect_to_id <> rel.id
    AND NOT EXISTS (
      SELECT 1 FROM answer_redirect ar
      WHERE ar.entity = 'release' AND ar.row_id = rel.id AND ar.to_id = rel.redirect_to_id
        AND NOT EXISTS (SELECT 1 FROM answer u WHERE u.undoes_answer_id = ar.answer_id)
    )
  UNION ALL
  SELECT 'track', 'track_appearance',
         ta.id, ta.redirect_to_id,
         ta.id * 8 + 5, ta.redirect_to_id * 8 + 5, ta.rev
  FROM track_appearance ta
  WHERE ta.redirect_to_id IS NOT NULL AND ta.redirect_to_id <> ta.id
    AND NOT EXISTS (
      SELECT 1 FROM answer_redirect ar
      WHERE ar.entity = 'track_appearance' AND ar.row_id = ta.id AND ar.to_id = ta.redirect_to_id
        AND NOT EXISTS (SELECT 1 FROM answer u WHERE u.undoes_answer_id = ar.answer_id)
    )
) m
LEFT JOIN identity_decision d ON d.id = (
  SELECT d2.id FROM identity_decision d2
  WHERE d2.action = 'merge' AND d2.entity_kind = m.legacy_kind
    AND d2.entity_id = m.old_from AND d2.target_entity_id = m.old_to
  ORDER BY d2.id DESC LIMIT 1
)
LEFT JOIN library_revision lr ON lr.rev = m.rev
ORDER BY m.from_id;

-- Migrate durable release / release_group choices into curation_decision.
INSERT INTO curation_decision
  (public_uuid, kind, decision_origin, actor_kind, actor_session_uuid,
   record, withdraws_id, decided_at_ms, rev)
SELECT
  unhex(printf('00000000000040008006%012x', r.id)),
  'release_group_choice',
  'actor',
  'person',
  NULL,
  json_object(
    'releaseId', r.id * 8 + 4,
    'releaseGroupId', r.chosen_release_group_id * 8 + 3
  ),
  NULL,
  coalesce((SELECT committed_at_ms FROM library_revision WHERE rev = r.rev), 0),
  r.rev
FROM release r
WHERE r.chosen_release_group_id IS NOT NULL
ORDER BY r.id;

INSERT INTO curation_decision
  (public_uuid, kind, decision_origin, actor_kind, actor_session_uuid,
   record, withdraws_id, decided_at_ms, rev)
SELECT
  unhex(printf('00000000000040008007%012x', rg.id)),
  'group_presentation',
  'actor',
  'person',
  NULL,
  json_object(
    'releaseGroupId', rg.id * 8 + 3,
    'presentation', rg.presentation
  ),
  NULL,
  coalesce((SELECT committed_at_ms FROM library_revision WHERE rev = rg.rev), 0),
  rg.rev
FROM release_group rg
WHERE rg.presentation IS NOT NULL
ORDER BY rg.id;

INSERT INTO curation_decision
  (public_uuid, kind, decision_origin, actor_kind, actor_session_uuid,
   record, withdraws_id, decided_at_ms, rev)
SELECT
  unhex(printf('00000000000040008008%012x', rg.id)),
  'group_preferred_release',
  'actor',
  'person',
  NULL,
  json_object(
    'releaseGroupId', rg.id * 8 + 3,
    'releaseId', rg.preferred_release_id * 8 + 4
  ),
  NULL,
  coalesce((SELECT committed_at_ms FROM library_revision WHERE rev = rg.rev), 0),
  rg.rev
FROM release_group rg
WHERE rg.preferred_release_id IS NOT NULL
ORDER BY rg.id;

-- Rebuild the five catalog projection tables keyed by entity(id), retiring
-- redirect_to_id, canonical_id, chosen_release_group_id, and
-- preferred_release_id.
CREATE TABLE artist_new (
  id                 INTEGER PRIMARY KEY REFERENCES entity(id),
  public_id          BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),
  display_name       TEXT,
  display_sort_name  TEXT,
  match_name         TEXT,
  rev                INTEGER NOT NULL
) STRICT;

INSERT INTO artist_new (id, public_id, display_name, display_sort_name, match_name, rev)
SELECT id * 8 + 1, public_id, display_name, display_sort_name, match_name, rev
FROM artist;

DROP TABLE artist;
ALTER TABLE artist_new RENAME TO artist;

CREATE TABLE recording_new (
  id                        INTEGER PRIMARY KEY REFERENCES entity(id),
  public_id                 BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),
  display_title             TEXT,
  display_artist_credit_id  INTEGER REFERENCES artist_credit(id),
  rev                       INTEGER NOT NULL
) STRICT;

INSERT INTO recording_new (id, public_id, display_title, display_artist_credit_id, rev)
SELECT id * 8 + 2, public_id, display_title, display_artist_credit_id, rev
FROM recording;

DROP TABLE recording;
ALTER TABLE recording_new RENAME TO recording;

CREATE TABLE release_group_new (
  id                            INTEGER PRIMARY KEY REFERENCES entity(id),
  public_id                     BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),
  presentation                  TEXT CHECK (presentation IN ('collapsed', 'expanded')),
  display_release_id            INTEGER REFERENCES release(id),
  display_primary_type          TEXT CHECK (display_primary_type IN ('album', 'single', 'ep', 'broadcast', 'other')),
  display_secondary_types_json  TEXT NOT NULL DEFAULT '[]',
  display_first_date            TEXT,
  display_first_year            INTEGER,
  rev                           INTEGER NOT NULL
) STRICT;

INSERT INTO release_group_new
  (id, public_id, presentation, display_release_id, display_primary_type,
   display_secondary_types_json, display_first_date, display_first_year, rev)
SELECT
  id * 8 + 3,
  public_id,
  presentation,
  CASE WHEN display_release_id IS NOT NULL THEN display_release_id * 8 + 4 END,
  display_primary_type,
  display_secondary_types_json,
  display_first_date,
  display_first_year,
  rev
FROM release_group;

DROP TABLE release_group;
ALTER TABLE release_group_new RENAME TO release_group;

CREATE TABLE release_new (
  id                        INTEGER PRIMARY KEY REFERENCES entity(id),
  public_id                 BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),
  release_group_id          INTEGER NOT NULL REFERENCES release_group(id),
  display_title             TEXT,
  display_artist_credit_id  INTEGER REFERENCES artist_credit(id),
  display_date              TEXT,
  display_year              INTEGER,
  display_picture_id        INTEGER REFERENCES picture(id),
  rev                       INTEGER NOT NULL
) STRICT;

INSERT INTO release_new
  (id, public_id, release_group_id, display_title, display_artist_credit_id,
   display_date, display_year, display_picture_id, rev)
SELECT
  id * 8 + 4,
  public_id,
  release_group_id * 8 + 3,
  display_title,
  display_artist_credit_id,
  display_date,
  display_year,
  display_picture_id,
  rev
FROM release;

DROP TABLE release;
ALTER TABLE release_new RENAME TO release;

CREATE INDEX release_release_group ON release (release_group_id);
CREATE INDEX release_display_artist_credit ON release (display_artist_credit_id);

CREATE TABLE track_appearance_new (
  id                        INTEGER PRIMARY KEY REFERENCES entity(id),
  public_id                 BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),
  recording_id              INTEGER NOT NULL REFERENCES recording(id),
  release_id                INTEGER REFERENCES release(id),
  display_title             TEXT,
  display_artist_credit_id  INTEGER REFERENCES artist_credit(id),
  display_disc_number       INTEGER,
  display_track_number      INTEGER,
  display_duration_ms       INTEGER,
  display_added_at_ms       INTEGER,
  rev                       INTEGER NOT NULL,
  UNIQUE (id, recording_id)
) STRICT;

INSERT INTO track_appearance_new
  (id, public_id, recording_id, release_id, display_title, display_artist_credit_id,
   display_disc_number, display_track_number, display_duration_ms, display_added_at_ms, rev)
SELECT
  id * 8 + 5,
  public_id,
  recording_id * 8 + 2,
  CASE WHEN release_id IS NOT NULL THEN release_id * 8 + 4 END,
  display_title,
  display_artist_credit_id,
  display_disc_number,
  display_track_number,
  display_duration_ms,
  display_added_at_ms,
  rev
FROM track_appearance;

DROP TABLE track_appearance;
ALTER TABLE track_appearance_new RENAME TO track_appearance;

CREATE INDEX track_appearance_release ON track_appearance (release_id);
CREATE INDEX track_appearance_display_artist_credit ON track_appearance (display_artist_credit_id);

-- Remap all entity foreign keys across referencing tables (using two-pass
-- sign flips on UNIQUE-indexed columns to avoid intermediate collisions).
UPDATE artist_credit_name SET artist_id = artist_id * 8 + 1;

UPDATE artist_picture SET artist_id = -(artist_id * 8 + 1);
UPDATE artist_picture SET artist_id = -artist_id;

UPDATE artist_key SET artist_id = artist_id * 8 + 1;

DROP TRIGGER assignment_no_rebind;
UPDATE assignment
SET recording_id = recording_id * 8 + 2,
    appearance_id = CASE WHEN appearance_id IS NOT NULL THEN appearance_id * 8 + 5 END;
CREATE TRIGGER assignment_no_rebind
BEFORE UPDATE ON assignment
WHEN NEW.source_item_id IS NOT OLD.source_item_id
  OR NEW.recording_id IS NOT OLD.recording_id
  OR NEW.appearance_id IS NOT OLD.appearance_id
  OR NEW.decision_id IS NOT OLD.decision_id
  OR NEW.effective_from_ms IS NOT OLD.effective_from_ms
  OR (OLD.superseded_at_ms IS NOT NULL AND NEW.superseded_at_ms IS NOT OLD.superseded_at_ms)
  OR (OLD.superseded_by_id IS NOT NULL AND NEW.superseded_by_id IS NOT OLD.superseded_by_id)
BEGIN
  SELECT RAISE(ABORT, 'assignment is insert-only: supersede the row, never update the binding');
END;

-- Recompute cached source_item.current_recording_id from current assignments
-- and flattened successors so legacy stale caches (e.g. after an unmerge) do
-- not carry forward into v15.
UPDATE source_item
SET current_recording_id = (
  SELECT coalesce(s.successor_id, a.recording_id)
  FROM assignment a
  LEFT JOIN entity_successor s ON s.entity_id = a.recording_id
  WHERE a.source_item_id = source_item.id AND a.superseded_at_ms IS NULL
)
WHERE current_recording_id IS NOT NULL
   OR EXISTS (
     SELECT 1 FROM assignment a
     WHERE a.source_item_id = source_item.id AND a.superseded_at_ms IS NULL
   );

DROP TRIGGER observation_listen_no_update;
UPDATE observation_listen
SET queued_appearance_id = queued_appearance_id * 8 + 5
WHERE queued_appearance_id IS NOT NULL;
CREATE TRIGGER observation_listen_no_update
BEFORE UPDATE ON observation_listen
BEGIN
  SELECT RAISE(ABORT, 'observation_listen is immutable: record a correction instead');
END;

UPDATE play_event
SET recording_id = CASE WHEN recording_id IS NOT NULL THEN recording_id * 8 + 2 END,
    appearance_id = CASE WHEN appearance_id IS NOT NULL THEN appearance_id * 8 + 5 END
WHERE recording_id IS NOT NULL OR appearance_id IS NOT NULL;

DROP TRIGGER correction_recording_no_update;
UPDATE correction_recording
SET recording_id = CASE WHEN recording_id IS NOT NULL THEN recording_id * 8 + 2 END,
    appearance_id = CASE WHEN appearance_id IS NOT NULL THEN appearance_id * 8 + 5 END
WHERE recording_id IS NOT NULL OR appearance_id IS NOT NULL;
CREATE TRIGGER correction_recording_no_update
BEFORE UPDATE ON correction_recording
BEGIN
  SELECT RAISE(ABORT, 'correction_recording is immutable: revoke the correction instead');
END;

UPDATE heard_artist
SET artist_id = CASE WHEN artist_id IS NOT NULL THEN -(artist_id * 8 + 1) END,
    library_artist_id = CASE WHEN library_artist_id IS NOT NULL THEN library_artist_id * 8 + 1 END
WHERE artist_id IS NOT NULL OR library_artist_id IS NOT NULL;
UPDATE heard_artist SET artist_id = -artist_id WHERE artist_id < 0;

UPDATE heard_album
SET release_group_id = CASE WHEN release_group_id IS NOT NULL THEN -(release_group_id * 8 + 3) END,
    library_group_id = CASE WHEN library_group_id IS NOT NULL THEN library_group_id * 8 + 3 END
WHERE release_group_id IS NOT NULL OR library_group_id IS NOT NULL;
UPDATE heard_album SET release_group_id = -release_group_id WHERE release_group_id < 0;

DROP TRIGGER listener_rating_no_update;
UPDATE listener_rating
SET recording_id = recording_id * 8 + 2
WHERE recording_id IS NOT NULL;
CREATE TRIGGER listener_rating_no_update
BEFORE UPDATE ON listener_rating
BEGIN
  SELECT RAISE(ABORT, 'listener_rating is append-only: a changed rating is a new row');
END;

DROP TRIGGER sync_object_ends_once;
UPDATE sync_object SET appearance_id = appearance_id * 8 + 5;
CREATE TRIGGER sync_object_ends_once
BEFORE UPDATE ON sync_object
WHEN OLD.ended_at_ms IS NOT NULL
  OR NEW.id IS NOT OLD.id
  OR NEW.target_id IS NOT OLD.target_id
  OR NEW.epoch_id IS NOT OLD.epoch_id
  OR NEW.appearance_id IS NOT OLD.appearance_id
  OR NEW.source_item_id IS NOT OLD.source_item_id
  OR NEW.source_revision_id IS NOT OLD.source_revision_id
  OR NEW.object_key IS NOT OLD.object_key
  OR NEW.projection_key IS NOT OLD.projection_key
  OR NEW.size_bytes IS NOT OLD.size_bytes
  OR NEW.sampled_hash IS NOT OLD.sampled_hash
  OR NEW.file_hash IS NOT OLD.file_hash
  OR NEW.written_at_ms IS NOT OLD.written_at_ms
  OR (NEW.ended_at_ms IS NULL AND NEW.last_observed_at_ms IS OLD.last_observed_at_ms)
  OR (NEW.last_observed_at_ms IS NOT OLD.last_observed_at_ms
      AND (NEW.last_observed_at_ms IS NULL
           OR (OLD.last_observed_at_ms IS NOT NULL
               AND NEW.last_observed_at_ms < OLD.last_observed_at_ms)))
BEGIN
  SELECT RAISE(ABORT, 'a sync_object changes only by ending once or advancing last_observed_at_ms');
END;

UPDATE sync_action
SET appearance_id = appearance_id * 8 + 5
WHERE appearance_id IS NOT NULL;

DROP TRIGGER identity_decision_no_update;
UPDATE identity_decision
SET entity_id = CASE entity_kind
      WHEN 'artist'           THEN entity_id * 8 + 1
      WHEN 'recording'        THEN entity_id * 8 + 2
      WHEN 'release'          THEN entity_id * 8 + 4
      WHEN 'track_appearance' THEN entity_id * 8 + 5
      ELSE entity_id
    END,
    target_entity_id = CASE WHEN target_entity_id IS NOT NULL THEN
      CASE entity_kind
        WHEN 'artist'           THEN target_entity_id * 8 + 1
        WHEN 'recording'        THEN target_entity_id * 8 + 2
        WHEN 'release'          THEN target_entity_id * 8 + 4
        WHEN 'track_appearance' THEN target_entity_id * 8 + 5
        ELSE target_entity_id
      END
    END
WHERE entity_id IS NOT NULL;
UPDATE identity_decision
SET evidence_json = json_set(
  evidence_json,
  '$.withheld.recording',
  CAST(json_extract(evidence_json, '$.withheld.recording') AS INTEGER) * 8 + 2
)
WHERE json_type(evidence_json, '$.withheld.recording') = 'integer';
CREATE TRIGGER identity_decision_no_update
BEFORE UPDATE ON identity_decision
BEGIN
  SELECT RAISE(ABORT, 'identity_decision is immutable');
END;

-- Remap FTS5 search_text rowids to match remapped track_appearance.id.
CREATE TEMP TABLE _mig_search_text (
  id      INTEGER PRIMARY KEY,
  title   TEXT,
  artist  TEXT,
  album   TEXT
);
INSERT INTO _mig_search_text (id, title, artist, album)
SELECT rowid * 8 + 5, title, artist, album FROM search_text;
DELETE FROM search_text;
INSERT INTO search_text (rowid, title, artist, album)
SELECT id, title, artist, album FROM _mig_search_text;
DROP TABLE _mig_search_text;

-- Retire legacy answer*, metadata_edit, identity_exclusion, and
-- alias_observation tables.
DROP TABLE answer_rule_item;
DROP TABLE answer_rule;
DROP TABLE answer_dependency;
DROP TABLE answer_join;
DROP TABLE answer_redirect;
DROP TABLE answer_value;
DROP TABLE answer;
DROP TABLE metadata_edit;
DROP TABLE identity_exclusion;
DROP TABLE alias_observation;
