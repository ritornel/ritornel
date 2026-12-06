-- Each row describes one old decision. Answers keep their IDs. The remaining
-- decisions are numbered in source order within each kind, including withdrawals.
CREATE TEMP TABLE expected_curation_decision (
    id INTEGER PRIMARY KEY, public_uuid BLOB, kind TEXT, decision_origin TEXT, actor_kind TEXT,
    actor_session_uuid BLOB, record TEXT, withdraws_id INTEGER, decided_at_ms INTEGER, rev INTEGER
);

CREATE TEMP VIEW rule_items AS
SELECT r.answer_id, i.side, json_group_array(i.source_item_id ORDER BY i.source_item_id) AS items
FROM answer_rule r JOIN answer_rule_item i ON i.rule_id=r.id GROUP BY r.answer_id,i.side;

INSERT INTO expected_curation_decision
SELECT a.id, a.public_id,
    CASE a.verb WHEN 'apart' THEN 'keep_apart' WHEN 'undo' THEN 'withdraw' ELSE a.verb END,
    iif(a.actor_kind='rule','rule','actor'), nullif(a.actor_kind,'rule'),
    iif(a.actor_kind='rule',NULL,a.actor_session_pid),
    CASE a.verb
    WHEN 'confirm' THEN json_object(
        'proposalKind', a.kind, 'proposalId', uuid_text(a.proposal_public_id),
        'proposalFingerprint', a.proposal_fingerprint, 'candidate', a.candidate,
        'values', json((SELECT json_group_array(json_object(
            'item',source_item_id,'field',field,'ordinal',ordinal,'value',value,'origin',origin)
            ORDER BY id) FROM answer_value WHERE answer_id=a.id)),
        'joins', CASE WHEN EXISTS (SELECT 1 FROM answer_join WHERE answer_id=a.id)
            THEN json_object('album',(SELECT album_mbid FROM answer_join WHERE answer_id=a.id LIMIT 1),
                'releases',json((SELECT json_group_array(row_id*8+4 ORDER BY row_id)
                    FROM answer_join WHERE answer_id=a.id AND entity='release')),
                'groups',json((SELECT json_group_array(row_id*8+3 ORDER BY row_id)
                    FROM answer_join WHERE answer_id=a.id AND entity='release_group'))) END,
        'dependsOn',json((SELECT json_group_array(depends_on_answer_id ORDER BY depends_on_answer_id)
            FROM answer_dependency WHERE answer_id=a.id)),
        'layoutVersion',a.layout_version,'readerVersion',a.reader_version,
        'proposerVersion',a.proposer_version,'evidence',json(a.evidence_json))
    WHEN 'undo' THEN json_object('evidence',json(a.evidence_json))
    WHEN 'apart' THEN json_object('about',coalesce(r.about,'album'),
        'left',json(coalesce(l.items,'[]')), 'right',json(coalesce(rr.items,'[]')),
        'layoutVersion',a.layout_version,'readerVersion',a.reader_version,
        'proposerVersion',a.proposer_version,'evidence',json(a.evidence_json))
    ELSE json_object('proposalKind',a.kind,'proposalId',uuid_text(a.proposal_public_id),
        'proposalFingerprint',a.proposal_fingerprint,
        'candidate',iif(a.verb='decline',coalesce(r.candidate,a.candidate),NULL),
        'about',iif(a.verb='stop_asking',r.about,NULL),'items',json(coalesce(l.items,'[]')),
        'layoutVersion',a.layout_version,'readerVersion',a.reader_version,
        'proposerVersion',a.proposer_version,'evidence',json(a.evidence_json)) END,
    a.undoes_answer_id,a.answered_at_ms,a.rev
FROM answer a LEFT JOIN answer_rule r ON r.answer_id=a.id
LEFT JOIN rule_items l ON l.answer_id=a.id AND l.side=0
LEFT JOIN rule_items rr ON rr.answer_id=a.id AND rr.side=1 ORDER BY a.id;

INSERT INTO expected_curation_decision
SELECT NULL, unhex(printf('00000000000040008001%012x',id)), 'metadata_edit','actor',
    actor_kind,actor_session_pid,json_object(
        'entityKind',iif(entity_kind='track_appearance','track',entity_kind),
        'entityId',entity_id*8+CASE entity_kind WHEN 'artist' THEN 1 WHEN 'recording' THEN 2
            WHEN 'release_group' THEN 3 WHEN 'release' THEN 4 WHEN 'track_appearance' THEN 5 END,
        'field',field,'value',value),NULL,edited_at_ms,rev
FROM metadata_edit ORDER BY id;

INSERT INTO expected_curation_decision
SELECT NULL,unhex(printf('00000000000040008002%012x',m.id)),'withdraw','actor',
    coalesce(l.client_kind,m.actor_kind),
    iif(l.client_kind IS NULL,m.actor_session_pid,l.client_session_pid),
    '{}',edit.id,m.withdrawn_at_ms,m.rev
FROM metadata_edit m JOIN expected_curation_decision edit
    ON edit.public_uuid=unhex(printf('00000000000040008001%012x',m.id))
LEFT JOIN library_revision l ON l.rev=m.rev WHERE m.withdrawn_at_ms IS NOT NULL ORDER BY m.id;

INSERT INTO expected_curation_decision
SELECT NULL,unhex(printf('00000000000040008003%012x',id)),'exclude','actor',
    actor_kind,actor_session_pid,json_object('sourceItemId',source_item_id,
    'recordingId',recording_id*8+2,'reason',reason),NULL,created_at_ms,rev
FROM identity_exclusion ORDER BY id;

INSERT INTO expected_curation_decision
SELECT NULL,unhex(printf('00000000000040008004%012x',o.id)),'alias','actor',
    d.actor_kind,d.actor_session_pid,json_object('scope',o.scope,'nameA',o.name_a,'nameB',o.name_b,
    'spellingA',o.spelling_a,'spellingB',o.spelling_b,'normalizerVersion',o.normalizer_version),
    NULL,o.observed_at_ms,o.rev
FROM alias_observation o JOIN identity_decision d ON d.id=o.decision_id
WHERE d.actor_kind<>'resolver' ORDER BY o.id;

INSERT INTO expected_curation_decision
SELECT NULL,unhex(printf('00000000000040008005%012x',x.entity_id)),'entity_merge',
    iif(d.actor_kind='resolver','resolver','actor'),
    CASE WHEN d.id IS NULL THEN coalesce(l.client_kind,'person') ELSE nullif(d.actor_kind,'resolver') END,
    CASE WHEN d.id IS NULL THEN l.client_session_pid WHEN d.actor_kind<>'resolver' THEN d.actor_session_pid END,
    json_object('entityKind',x.kind,'fromEntityId',x.entity_id,'toEntityId',x.redirect_id),
    NULL,coalesce(d.decided_at_ms,l.committed_at_ms,0),coalesce(d.rev,x.rev)
FROM catalog_entities x LEFT JOIN library_revision l ON l.rev=x.rev
LEFT JOIN identity_decision d ON d.id=(SELECT max(id) FROM identity_decision
    WHERE action='merge' AND entity_kind=x.old_kind AND entity_id=x.old_id AND target_entity_id=x.old_redirect)
WHERE x.old_redirect<>x.old_id AND (x.kind='artist' OR NOT EXISTS (
    SELECT 1 FROM answer_redirect ar WHERE ar.entity=x.old_kind AND ar.row_id=x.old_id
    AND ar.to_id=x.old_redirect AND NOT EXISTS (SELECT 1 FROM answer WHERE undoes_answer_id=ar.answer_id)))
ORDER BY x.entity_id;

INSERT INTO expected_curation_decision
SELECT NULL,unhex(printf('00000000000040008006%012x',r.id)),'release_group_choice','actor','person',NULL,
    json_object('releaseId',r.id*8+4,'releaseGroupId',r.chosen_release_group_id*8+3),
    NULL,coalesce(l.committed_at_ms,0),r.rev
FROM release r LEFT JOIN library_revision l USING(rev) WHERE chosen_release_group_id IS NOT NULL ORDER BY r.id;

INSERT INTO expected_curation_decision
SELECT NULL,unhex(printf('00000000000040008007%012x',g.id)),'group_presentation','actor','person',NULL,
    json_object('releaseGroupId',g.id*8+3,'presentation',g.presentation),NULL,coalesce(l.committed_at_ms,0),g.rev
FROM release_group g LEFT JOIN library_revision l USING(rev) WHERE presentation IS NOT NULL ORDER BY g.id;

INSERT INTO expected_curation_decision
SELECT NULL,unhex(printf('00000000000040008008%012x',g.id)),'group_preferred_release','actor','person',NULL,
    json_object('releaseGroupId',g.id*8+3,'releaseId',g.preferred_release_id*8+4),
    NULL,coalesce(l.committed_at_ms,0),g.rev
FROM release_group g LEFT JOIN library_revision l USING(rev) WHERE preferred_release_id IS NOT NULL ORDER BY g.id;
