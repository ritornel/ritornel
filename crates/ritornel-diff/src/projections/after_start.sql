-- Every v0.1 catalog row by public UUID, with where a redirect chain ends.
CREATE TEMP TABLE old_entity (
    uuid BLOB PRIMARY KEY, kind TEXT NOT NULL, old_id INTEGER NOT NULL, successor BLOB
) WITHOUT ROWID;
INSERT INTO old_entity
SELECT x.public_id,'artist',x.id,iif(x.redirect_to_id IS NULL,NULL,c.public_id)
FROM v1.artist x JOIN v1.artist c ON c.id=x.canonical_id
UNION ALL SELECT x.public_id,'recording',x.id,iif(x.redirect_to_id IS NULL,NULL,c.public_id)
FROM v1.recording x JOIN v1.recording c ON c.id=x.canonical_id
UNION ALL SELECT public_id,'release_group',id,NULL FROM v1.release_group
UNION ALL SELECT x.public_id,'release',x.id,iif(x.redirect_to_id IS NULL,NULL,c.public_id)
FROM v1.release x JOIN v1.release c ON c.id=x.canonical_id
UNION ALL SELECT x.public_id,'track',x.id,iif(x.redirect_to_id IS NULL,NULL,c.public_id)
FROM v1.track_appearance x JOIN v1.track_appearance c ON c.id=x.canonical_id;

-- What v0.1 showed: a file still bound to a track; a collapsed record shows one release,
-- and its tracks show unless that release has their recording.
CREATE TEMP TABLE live_track (id INTEGER PRIMARY KEY);
INSERT OR IGNORE INTO live_track SELECT a.appearance_id FROM v1.assignment a
JOIN v1.source_item s ON s.id=a.source_item_id
WHERE a.superseded_at_ms ISNULL AND a.appearance_id NOTNULL
AND s.item_kind='file' AND s.retired_at_ms ISNULL;

CREATE TEMP VIEW shown AS
SELECT r.id,g.presentation IS 'expanded' OR r.id IS g.display_release_id AS shown
FROM v1.release r JOIN v1.release_group g ON g.id=r.release_group_id;

CREATE TEMP VIEW listed_release AS
SELECT r.public_id AS uuid,EXISTS (SELECT 1 FROM v1.track_appearance t
    JOIN live_track l ON l.id=t.id WHERE t.release_id=r.id) AND s.shown AS listed
FROM v1.release r JOIN shown s ON s.id=r.id;

CREATE TEMP VIEW listed_track AS
SELECT t.public_id AS uuid,t.id IN live_track AND (t.release_id ISNULL OR s.shown
    OR NOT EXISTS (SELECT 1 FROM v1.track_appearance o JOIN live_track l ON l.id=o.id
        JOIN v1.release r ON r.id=o.release_id JOIN v1.release_group g ON g.id=r.release_group_id
        WHERE o.recording_id=t.recording_id AND o.release_id=g.display_release_id
        AND g.id=(SELECT release_group_id FROM v1.release WHERE id=t.release_id))) AS listed
FROM v1.track_appearance t LEFT JOIN shown s ON s.id=t.release_id;

CREATE TEMP VIEW listed_artist AS
SELECT a.public_id AS uuid,EXISTS (SELECT 1 FROM v1.release r
    JOIN v1.artist_credit_name n ON n.artist_credit_id=r.display_artist_credit_id
    WHERE n.artist_id=a.id AND EXISTS (SELECT 1 FROM v1.track_appearance t
        JOIN live_track l ON l.id=t.id WHERE t.release_id=r.id)) AS listed
FROM v1.artist a;

-- What a v0.1 play, heard name, current assignment, listing or live credit reached, by kind
-- and v0.1 ID.
CREATE TEMP TABLE occupied (kind TEXT, old_id INTEGER, PRIMARY KEY (kind, old_id)) WITHOUT ROWID;
INSERT OR IGNORE INTO occupied
SELECT 'recording',recording_id FROM v1.play_event WHERE recording_id NOTNULL
UNION ALL SELECT 'track',appearance_id FROM v1.play_event WHERE appearance_id NOTNULL
UNION ALL SELECT 'release',t.release_id FROM v1.play_event p
    JOIN v1.track_appearance t ON t.id=p.appearance_id WHERE t.release_id NOTNULL
UNION ALL SELECT 'release_group',r.release_group_id FROM v1.play_event p
    JOIN v1.track_appearance t ON t.id=p.appearance_id JOIN v1.release r ON r.id=t.release_id
UNION ALL SELECT 'artist',h.artist_id FROM v1.heard_artist h WHERE h.artist_id NOTNULL
UNION ALL SELECT 'artist',h.library_artist_id FROM v1.heard_artist h
    WHERE h.library_artist_id NOTNULL
UNION ALL SELECT 'release_group',h.release_group_id FROM v1.heard_album h
    WHERE h.release_group_id NOTNULL
UNION ALL SELECT 'release_group',h.library_group_id FROM v1.heard_album h
    WHERE h.library_group_id NOTNULL
UNION ALL SELECT 'recording',recording_id FROM v1.assignment
    WHERE superseded_at_ms ISNULL AND recording_id NOTNULL
UNION ALL SELECT 'track',appearance_id FROM v1.assignment
    WHERE superseded_at_ms ISNULL AND appearance_id NOTNULL
UNION ALL SELECT 'release',t.release_id FROM v1.assignment a
    JOIN v1.track_appearance t ON t.id=a.appearance_id
    WHERE a.superseded_at_ms ISNULL AND t.release_id NOTNULL
UNION ALL SELECT 'release_group',r.release_group_id FROM v1.assignment a
    JOIN v1.track_appearance t ON t.id=a.appearance_id JOIN v1.release r ON r.id=t.release_id
    WHERE a.superseded_at_ms ISNULL
UNION ALL SELECT 'artist',x.id FROM v1.artist x JOIN listed_artist l ON l.uuid=x.public_id
    WHERE l.listed
UNION ALL SELECT 'release',x.id FROM v1.release x JOIN listed_release l ON l.uuid=x.public_id
    WHERE l.listed
UNION ALL SELECT 'track',x.id FROM v1.track_appearance x
    JOIN listed_track l ON l.uuid=x.public_id WHERE l.listed
UNION ALL SELECT 'artist',n.artist_id FROM v1.artist_credit_name n
    WHERE n.artist_credit_id IN (SELECT t.display_artist_credit_id FROM v1.track_appearance t
        JOIN live_track l ON l.id=t.id
    UNION SELECT c.display_artist_credit_id FROM v1.track_appearance t
        JOIN live_track l ON l.id=t.id JOIN v1.recording c ON c.id=t.recording_id
    UNION SELECT c.display_artist_credit_id FROM v1.assignment a
        JOIN v1.source_item s ON s.id=a.source_item_id JOIN v1.recording c ON c.id=a.recording_id
        WHERE a.superseded_at_ms ISNULL AND s.item_kind='file' AND s.retired_at_ms ISNULL
    UNION SELECT r.display_artist_credit_id FROM v1.release r WHERE EXISTS (
        SELECT 1 FROM v1.track_appearance t JOIN live_track l ON l.id=t.id
        WHERE t.release_id=r.id));

-- First start may supersede an entity v0.1 had already emptied: nothing above reached it, and
-- v0.2 neither places nor lists it. Any other successor v0.1 did not have is a failure.
CREATE TEMP VIEW added_successor AS
SELECT s.entity_id AS id,e.kind,s.successor_id,
    o.uuid NOTNULL
    AND NOT EXISTS (SELECT 1 FROM occupied WHERE kind=e.kind AND old_id=o.old_id)
    AND NOT EXISTS (SELECT 1 FROM v2.placement p
        WHERE s.entity_id IN (p.recording_id,p.track_id,p.release_id,p.release_group_id))
    AND coalesce((SELECT listed FROM v2.artist WHERE id=s.entity_id),
        (SELECT listed FROM v2.release WHERE id=s.entity_id),
        (SELECT listed FROM v2.track WHERE id=s.entity_id),0)=0 AS empty
FROM v2.entity_successor s JOIN v2.entity e ON e.id=s.entity_id
LEFT JOIN old_entity o ON o.uuid=e.public_uuid WHERE o.successor ISNULL;

-- A heard name is its library entity's UUID, or its key under its artist's identity. hex(NULL)
-- is '', so a name never falls through to a hex of nothing.
CREATE TEMP VIEW v1_heard_artist AS
SELECT h.id,CASE WHEN h.artist_id NOTNULL
    THEN hex((SELECT public_id FROM v1.artist WHERE id=h.artist_id))
    ELSE json_array(h.name_key) END AS ident,
    h.name,hex((SELECT public_id FROM v1.artist WHERE id=h.library_artist_id)) AS library
FROM v1.heard_artist h;
CREATE TEMP VIEW v1_heard_album AS
SELECT h.id,CASE WHEN h.release_group_id NOTNULL
    THEN hex((SELECT public_id FROM v1.release_group WHERE id=h.release_group_id))
    ELSE json_array((SELECT ident FROM v1_heard_artist WHERE id=h.heard_artist_id),h.name_key)
    END AS ident,
    h.name,hex((SELECT public_id FROM v1.release_group WHERE id=h.library_group_id)) AS library
FROM v1.heard_album h;
CREATE TEMP VIEW v2_heard_artist AS
SELECT h.id,CASE WHEN h.artist_id NOTNULL
    THEN hex((SELECT public_uuid FROM v2.entity WHERE id=h.artist_id))
    ELSE json_array(h.name_key) END AS ident,
    h.name,hex((SELECT public_uuid FROM v2.entity WHERE id=h.library_artist_id)) AS library
FROM v2.heard_artist h;
CREATE TEMP VIEW v2_heard_album AS
SELECT h.id,CASE WHEN h.release_group_id NOTNULL
    THEN hex((SELECT public_uuid FROM v2.entity WHERE id=h.release_group_id))
    ELSE json_array((SELECT ident FROM v2_heard_artist WHERE id=h.heard_artist_id),h.name_key)
    END AS ident,
    h.name,hex((SELECT public_uuid FROM v2.entity WHERE id=h.library_group_id)) AS library
FROM v2.heard_album h;

-- The kind v0.2 gives each v0.1 observation.
CREATE TEMP VIEW old_observation AS
SELECT o.id,CASE WHEN o.kind='listen' THEN 'capture'
    WHEN o.kind='import' AND o.id IN (SELECT observation_id FROM v1.observation_import_stream)
    THEN 'stream_import'
    WHEN o.kind='import' THEN 'scrobble_import'
    WHEN o.id IN (SELECT observation_id FROM v1.observation_device_counter) THEN 'device_counter'
    ELSE o.kind END AS kind
FROM v1.history_observation o;
