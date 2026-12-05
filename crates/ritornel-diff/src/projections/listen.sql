SELECT o.payload_json,l.queued_appearance_id,l.audio_asset_id,json_object(
    'playedOnServer',uuid_text(s.public_id),'actorSession',uuid_text(l.actor_session_pid),
    'sourceRevision',l.source_revision_no,'copyKind',l.copy_kind,
    'startedAtMs',l.started_at_utc_ms,'endedAtMs',l.ended_at_utc_ms,
    'startedMonoMs',l.started_mono_ms,'endedMonoMs',l.ended_mono_ms,'boot',uuid_text(l.boot_id),
    'startReason',l.start_reason,'continues',uuid_text(l.continues_source_key),
    'startPositionMs',l.start_position_ms,'endPositionMs',l.end_position_ms,
    'maxPositionMs',l.max_position_ms,'trackDurationMs',l.track_duration_ms,'msPlayed',l.ms_played,
    'heardRanges',json(l.heard_ranges_json),'heardRangesApproximate',json(iif(l.heard_ranges_approximate,'true',NULL)),
    'seekCount',l.seek_count,'pauseCount',l.pause_count,'endReason',l.end_reason,
    'contextKind',l.context_kind,'contextRef',uuid_text(l.context_ref),
    'shuffle',json(iif(l.shuffle,'true','false')),'deviceKind',l.device_kind,'via',l.via)
FROM history_observation o LEFT JOIN observation_listen l ON l.observation_id=o.id
LEFT JOIN server s ON s.id=l.played_on_server_id WHERE o.kind='listen';
