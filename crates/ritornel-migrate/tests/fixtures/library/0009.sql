-- Rows added to the library of 0002.sql once it is at schema 9: what people,
-- agents, rules and the resolver had said by then, in every table that
-- records who said each row, and the rows that hang off them.

INSERT INTO library_revision (rev, command_id, method, client_session_pid, client_kind, committed_at_ms)
VALUES
  (4, X'f4f4f4f4f4f4f4f4f4f4f4f4f4f4f4f4', 'ratings.set', X'5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a', 'person', 1794776430000),
  (5, X'f5f5f5f5f5f5f5f5f5f5f5f5f5f5f5f5', 'corrections.confirm', X'5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a', 'person', 1794776440000),
  (6, X'f6f6f6f6f6f6f6f6f6f6f6f6f6f6f6f6', 'corrections.undo', X'5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a', 'person', 1794776450000),
  (7, X'f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7', 'corrections.decline', X'6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b', 'agent', 1794776460000);

UPDATE library_meta SET rev = 7 WHERE id = 1;

INSERT INTO metadata_edit (id, entity_kind, entity_id, field, value, ordinal, actor_kind, actor_session_pid, edited_at_ms, withdrawn_at_ms, rev)
VALUES
  (1, 'recording', 1, 'title', 'Paper Kite', 0, 'person', NULL, 1794776430000, 1794776431000, 4),
  (4, 'recording', 1, 'title', 'Paper Kites (Demo)', 0, 'person', X'5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a', 1794776431000, NULL, 4),
  (9, 'release', 2, 'title', 'Harbour Fog', 0, 'agent', X'6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b', 1794776432000, NULL, 4);

INSERT INTO identity_decision (id, action, source_item_id, entity_kind, entity_id, target_entity_id, method, resolver_version, normalizer_version, score, runner_up_gap, penalty_vector_json, evidence_json, needs_review, actor_kind, actor_session_pid, rationale, decided_at_ms, rev)
VALUES
  (4, 'merge', NULL, 'artist', 3, 1, 'user', 2, 1, NULL, NULL, NULL, '{"claims":[]}', 0, 'person', X'5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a', 'the same band', 1794776430000, 4),
  (7, 'unbind', 3, NULL, NULL, NULL, 'user', 2, 1, NULL, NULL, NULL, '{}', 1, 'agent', NULL, 'a live take', 1794776432000, 4),
  (8, 'bind', 3, NULL, NULL, NULL, 'scrobble_text', 1, 1, 0.25, 0.5, '{"title":0.25}', '{"matcher":1}', 1, 'resolver', NULL, NULL, 1794776433000, 4);

UPDATE artist_key SET decision_id = 4 WHERE artist_id = 1;

INSERT INTO identity_exclusion (id, source_item_id, recording_id, actor_kind, actor_session_pid, reason, created_at_ms, rev)
VALUES
  (2, 3, 2, 'person', X'5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a', 'not this one', 1794776430000, 4),
  (5, 1, 2, 'agent', NULL, NULL, 1794776432000, 4);

INSERT INTO listener_rating (id, listener_id, recording_id, source_item_id, kind, value, cleared, endpoint_id, actor_kind, actor_session_pid, rated_at_ms, rev)
VALUES
  (3, 1, 2, NULL, 'rating', 60, 0, NULL, 'person', X'5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a', 1794776430000, 4),
  (4, 1, 2, NULL, 'rating', NULL, 1, NULL, 'agent', X'6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b', 1794776432000, 4),
  (6, 1, NULL, 3, 'love', NULL, 0, 3, NULL, NULL, 1794776410000, 4);

INSERT INTO answer (id, public_id, verb, kind, proposal_public_id, proposal_fingerprint, candidate, undoes_answer_id, actor_kind, actor_session_pid, answered_at_ms, layout_version, reader_version, proposer_version, evidence_json, before_json, rev)
VALUES
  (1, X'a0a0a0a0a0a0a0a0a0a0a0a0a0a0a001', 'confirm', 'album', X'b0b0b0b0b0b0b0b0b0b0b0b0b0b0b001', 'shown once', 'group-1', NULL, 'person', X'5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a', 1794776440000, 1, 1, 1, '{}', '{}', 5),
  (2, X'a0a0a0a0a0a0a0a0a0a0a0a0a0a0a002', 'confirm', 'edition', X'b0b0b0b0b0b0b0b0b0b0b0b0b0b0b002', 'shown twice', 'release-1', NULL, 'person', NULL, 1794776441000, 1, 1, 1, '{}', '{}', 5);

INSERT INTO answer_value (id, answer_id, source_item_id, field, ordinal, value, origin, withdrawn_by_answer_id, rev)
VALUES
  (1, 1, 1, 'album', 0, 'Tin Weather', 'catalogue', NULL, 5),
  (2, 2, 1, 'date', 0, '2020-03-01', 'catalogue', NULL, 5);

INSERT INTO answer_redirect (id, answer_id, entity, row_id, to_id, rev) VALUES (1, 1, 'release', 2, 1, 5);
INSERT INTO answer_join (id, answer_id, entity, row_id, album_mbid, rev) VALUES (1, 1, 'release', 2, 'group-1', 5);
INSERT INTO answer_dependency (id, answer_id, depends_on_answer_id, rev) VALUES (1, 2, 1, 5);

INSERT INTO answer (id, public_id, verb, kind, proposal_public_id, proposal_fingerprint, candidate, undoes_answer_id, actor_kind, actor_session_pid, answered_at_ms, layout_version, reader_version, proposer_version, evidence_json, before_json, rev)
VALUES
  (5, X'a0a0a0a0a0a0a0a0a0a0a0a0a0a0a005', 'undo', NULL, NULL, NULL, NULL, 2, 'person', X'5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a', 1794776450000, 1, 1, 1, '{}', '{}', 6),
  (6, X'a0a0a0a0a0a0a0a0a0a0a0a0a0a0a006', 'decline', 'album', X'b0b0b0b0b0b0b0b0b0b0b0b0b0b0b006', 'shown', 'group-2', NULL, 'agent', X'6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b', 1794776460000, 1, 1, 1, '{}', '{}', 7),
  (7, X'a0a0a0a0a0a0a0a0a0a0a0a0a0a0a007', 'apart', NULL, NULL, NULL, NULL, NULL, 'rule', NULL, 1794776461000, 1, 1, 1, '{}', '{}', 7);

UPDATE answer_value SET withdrawn_by_answer_id = 5, rev = 6 WHERE id = 2;

INSERT INTO answer_rule (id, answer_id, kind, candidate, about, withdrawn_by_answer_id, rev)
VALUES
  (1, 6, 'not_candidate', 'group-2', NULL, NULL, 7),
  (2, 7, 'apart', NULL, 'album', NULL, 7);

-- Zones set at two revisions, and a listener who has set none.
INSERT INTO listener_zone_period (id, listener_id, zone_name, valid_from_ms, valid_to_ms, rev)
VALUES (2, 1, 'Europe/London', 1794776400000, NULL, 4);

INSERT INTO listener (id, public_id, name, rev)
VALUES (2, X'a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2', 'Another Listener', 4);
