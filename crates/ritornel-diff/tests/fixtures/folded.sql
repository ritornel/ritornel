-- Sparse IDs deliberately overlap across the three source namespaces.
INSERT INTO library_root VALUES (42,randomblob(16),1,'More','master',1,0,101,2);
INSERT INTO source_instance VALUES (42,randomblob(16),'folder','More',42,101,2);
INSERT INTO picture_folder VALUES (1,randomblob(16),1,'First',101,2),(42,randomblob(16),1,'Second',102,2);
INSERT INTO picture VALUES (19,randomblob(16),x'1829','image/png',2,3,32,2);
INSERT INTO artist_picture(artist_id,kind,picture_id,folder_id,path,matched_by,rev)
VALUES (1,'portrait',19,42,'portrait.png','name',2);

-- The current evidence can be older than another revision. Keep the bytes, including NULs.
INSERT INTO sidecar VALUES (7,1,'disc/rip.log',NULL,3,6,NULL,101,7);
INSERT INTO sidecar_revision VALUES (71,7,zeroblob(32),x'fffe00',103,5),(84,7,randomblob(32),x'ff0020',110,7);
UPDATE sidecar SET current_revision_id=71 WHERE id=7;
INSERT INTO lookup_response VALUES (76,'musicbrainz','disc','disc-1','',200,'  {  }  ',zeroblob(32),4,1);
INSERT INTO source_item_revision(id,source_item_id,revision_no,payload_hash,payload_json,observed_at_ms,rev)
VALUES (99,1,2,x'99','{ "container":"ogg", "audio":{"opus_output_gain_q8":-64}, "error":{"kind":"io","message":"read error"}}',5,2);
INSERT INTO revision_replay_gain VALUES (1,-2.75,0.5,NULL,NULL,8),(99,NULL,NULL,NULL,NULL,2);

INSERT INTO history_observation(id,endpoint_id,source_key,kind,listener_id,captured_at_utc_ms,
                                received_at_utc_ms,zone_basis,payload_json,rev)
VALUES (611,2,x'1122','correction',1,10,10,'none','{"reason":"new match"}',7);
INSERT INTO observation_correction(observation_id,verb,target_endpoint_id,note,rev)
VALUES (611,'set_recording',1,'new match',7);
INSERT INTO correction_recording VALUES (611,1,1,1,7);

INSERT INTO revision_picture VALUES (72,1,19,4,'folder_image','cover.png',NULL,2);

-- Some revisions have only the permanent identity, and some get it from the receipt.
INSERT INTO library_command(command_id,request_fingerprint,method,result_json,rev,created_at_ms)
SELECT coalesce(command_id,zeroblob(16)),zeroblob(32),method,'{"ok":true}',rev,committed_at_ms
FROM library_revision WHERE rev IN (1,4);
