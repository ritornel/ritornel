//! Maintains `listener_recording_state`, `album_play_totals`, `track.plays`,
//! and `release.plays` in sync with derived plays and durable ratings/loves.

use rusqlite::{Connection, OptionalExtension};

use crate::Error;

/// Recomputes and diffs `listener_recording_state`, `album_play_totals`,
/// `track.plays`, and `release.plays` inside an active write transaction,
/// retaining zero/tombstone rows when previously active entries reset.
pub(crate) fn sync_all(connection: &Connection, rev: i64) -> Result<(), Error> {
    sync_recording_state(connection, rev)?;
    sync_album_totals(connection, rev)?;
    sync_catalog_play_columns(connection)?;
    Ok(())
}

fn sync_recording_state(connection: &Connection, rev: i64) -> Result<(), Error> {
    connection.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS _desired_rec_state (
           listener_id          INTEGER NOT NULL,
           recording_id         INTEGER NOT NULL,
           plays                INTEGER NOT NULL,
           last_played_at_ms    INTEGER,
           last_played_date_ymd INTEGER,
           rating               INTEGER,
           loved_sources        INTEGER NOT NULL,
           PRIMARY KEY (listener_id, recording_id)
         );
         DELETE FROM _desired_rec_state;",
    )?;

    connection.execute_batch(
        "WITH play_agg AS (
           SELECT listener_id, recording_id,
                  count(*) AS plays,
                  max(event_at_ms) AS last_at,
                  (SELECT p2.local_date_ymd FROM play_event p2
                   WHERE p2.listener_id = p1.listener_id
                     AND p2.recording_id = p1.recording_id
                     AND p2.counts = 1 AND p2.excluded = 0
                     AND p2.event_at_ms IS NOT NULL
                   ORDER BY p2.event_at_ms DESC, p2.local_date_ymd IS NULL, p2.id DESC
                   LIMIT 1) AS last_date
           FROM play_event p1
           WHERE counts = 1 AND excluded = 0 AND recording_id IS NOT NULL
           GROUP BY listener_id, recording_id
         ),
         resolved_ratings AS (
           SELECT lr.id, lr.listener_id, lr.kind, lr.value, lr.cleared,
                  coalesce(lr.endpoint_id, -1) AS src,
                  coalesce(lr.source_item_id, -lr.recording_id) AS subj,
                  coalesce(sra.successor_id, a.recording_id, srr.successor_id, lr.recording_id)
                    AS recording_id
           FROM listener_rating lr
           LEFT JOIN placement a ON a.source_item_id = lr.source_item_id
           LEFT JOIN entity_successor sra ON sra.entity_id = a.recording_id
           LEFT JOIN entity_successor srr ON srr.entity_id = lr.recording_id
         ),
         latest_rating AS (
           SELECT listener_id, recording_id, value, cleared,
                  row_number() OVER (
                    PARTITION BY listener_id, recording_id
                    ORDER BY id DESC
                  ) AS rn
           FROM resolved_ratings
           WHERE kind = 'rating' AND src < 0 AND recording_id IS NOT NULL
         ),
         rating_agg AS (
           SELECT listener_id, recording_id,
                  CASE WHEN cleared = 0 THEN value END AS rating
           FROM latest_rating WHERE rn = 1
         ),
         latest_loves AS (
           SELECT listener_id, recording_id, cleared,
                  row_number() OVER (
                    PARTITION BY listener_id, recording_id, src, subj
                    ORDER BY id DESC
                  ) AS rn
           FROM resolved_ratings
           WHERE kind = 'love' AND recording_id IS NOT NULL
         ),
         love_agg AS (
           SELECT listener_id, recording_id, count(*) AS loved_sources
           FROM latest_loves
           WHERE rn = 1 AND cleared = 0
           GROUP BY listener_id, recording_id
         ),
         all_keys AS (
           SELECT listener_id, recording_id FROM play_agg
           UNION
           SELECT listener_id, recording_id FROM rating_agg WHERE rating IS NOT NULL
           UNION
           SELECT listener_id, recording_id FROM love_agg
         )
         INSERT INTO _desired_rec_state
           (listener_id, recording_id, plays, last_played_at_ms, last_played_date_ymd,
            rating, loved_sources)
         SELECT k.listener_id, k.recording_id,
                coalesce(p.plays, 0),
                p.last_at,
                p.last_date,
                r.rating,
                coalesce(l.loved_sources, 0)
         FROM all_keys k
         LEFT JOIN play_agg p
           ON p.listener_id = k.listener_id AND p.recording_id = k.recording_id
         LEFT JOIN rating_agg r
           ON r.listener_id = k.listener_id AND r.recording_id = k.recording_id
         LEFT JOIN love_agg l
           ON l.listener_id = k.listener_id AND l.recording_id = k.recording_id
         JOIN recording rec ON rec.id = k.recording_id;",
    )?;

    connection.execute(
        "UPDATE listener_recording_state
         SET plays = 0, last_played_at_ms = NULL, last_played_date_ymd = NULL,
             rating = NULL, loved_sources = 0, updated_at_revision = ?1, rev = ?1
         WHERE NOT EXISTS (
           SELECT 1 FROM _desired_rec_state d
           WHERE d.listener_id = listener_recording_state.listener_id
             AND d.recording_id = listener_recording_state.recording_id
         )
           AND (plays <> 0 OR last_played_at_ms IS NOT NULL
                OR last_played_date_ymd IS NOT NULL
                OR rating IS NOT NULL OR loved_sources <> 0)",
        [rev],
    )?;

    connection.execute(
        "INSERT INTO listener_recording_state
           (listener_id, recording_id, plays, last_played_at_ms, last_played_date_ymd,
            rating, loved_sources, updated_at_revision, rev)
         SELECT listener_id, recording_id, plays, last_played_at_ms, last_played_date_ymd,
                rating, loved_sources, ?1, ?1
         FROM _desired_rec_state WHERE true
         ON CONFLICT (listener_id, recording_id) DO UPDATE SET
           plays = excluded.plays,
           last_played_at_ms = excluded.last_played_at_ms,
           last_played_date_ymd = excluded.last_played_date_ymd,
           rating = excluded.rating,
           loved_sources = excluded.loved_sources,
           updated_at_revision = excluded.updated_at_revision,
           rev = excluded.rev
         WHERE listener_recording_state.plays <> excluded.plays
            OR listener_recording_state.last_played_at_ms IS NOT excluded.last_played_at_ms
            OR listener_recording_state.last_played_date_ymd IS NOT excluded.last_played_date_ymd
            OR listener_recording_state.rating IS NOT excluded.rating
            OR listener_recording_state.loved_sources <> excluded.loved_sources",
        [rev],
    )?;

    Ok(())
}

fn sync_album_totals(connection: &Connection, rev: i64) -> Result<(), Error> {
    connection.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS _desired_album_totals (
           listener_id          INTEGER NOT NULL,
           tile_key             INTEGER NOT NULL,
           plays                INTEGER NOT NULL,
           last_played_at_ms    INTEGER,
           last_played_date_ymd INTEGER,
           PRIMARY KEY (listener_id, tile_key)
         );
         DELETE FROM _desired_album_totals;",
    )?;

    connection.execute_batch(
        "WITH tile_plays AS (
           SELECT DISTINCT pe.listener_id,
                  CASE WHEN rg.presentation = 'expanded' THEN -rel.id
                       ELSE rel.release_group_id END AS tile_key,
                  pe.id AS play_id,
                  pe.event_at_ms,
                  pe.local_date_ymd
           FROM play_event pe
           JOIN track ta ON ta.recording_id = pe.recording_id
           JOIN release rel ON rel.id = ta.release_id
           JOIN release_group rg ON rg.id = rel.release_group_id
           WHERE pe.counts = 1 AND pe.excluded = 0 AND pe.recording_id IS NOT NULL
             AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = ta.id)
             AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = rel.id)
         ),
         ranked AS (
           SELECT listener_id, tile_key, event_at_ms, local_date_ymd,
                  row_number() OVER (
                    PARTITION BY listener_id, tile_key
                    ORDER BY event_at_ms IS NULL, event_at_ms DESC,
                             local_date_ymd IS NULL, play_id DESC
                  ) AS rn
           FROM tile_plays
         ),
         agg AS (
           SELECT listener_id, tile_key, count(*) AS plays, max(event_at_ms) AS last_at
           FROM tile_plays
           GROUP BY listener_id, tile_key
         )
         INSERT INTO _desired_album_totals
           (listener_id, tile_key, plays, last_played_at_ms, last_played_date_ymd)
         SELECT a.listener_id, a.tile_key, a.plays, a.last_at, r.local_date_ymd
         FROM agg a
         LEFT JOIN ranked r
           ON r.listener_id = a.listener_id AND r.tile_key = a.tile_key
          AND r.rn = 1 AND r.event_at_ms IS NOT NULL;",
    )?;

    connection.execute(
        "UPDATE album_play_totals
         SET plays = 0, last_played_at_ms = NULL, last_played_date_ymd = NULL,
             updated_at_revision = ?1, rev = ?1
         WHERE NOT EXISTS (
           SELECT 1 FROM _desired_album_totals d
           WHERE d.listener_id = album_play_totals.listener_id
             AND d.tile_key = album_play_totals.tile_key
         )
           AND (plays <> 0 OR last_played_at_ms IS NOT NULL OR last_played_date_ymd IS NOT NULL)",
        [rev],
    )?;

    connection.execute(
        "INSERT INTO album_play_totals
           (listener_id, tile_key, plays, last_played_at_ms, last_played_date_ymd,
            updated_at_revision, rev)
         SELECT listener_id, tile_key, plays, last_played_at_ms, last_played_date_ymd, ?1, ?1
         FROM _desired_album_totals WHERE true
         ON CONFLICT (listener_id, tile_key) DO UPDATE SET
           plays = excluded.plays,
           last_played_at_ms = excluded.last_played_at_ms,
           last_played_date_ymd = excluded.last_played_date_ymd,
           updated_at_revision = excluded.updated_at_revision,
           rev = excluded.rev
         WHERE album_play_totals.plays <> excluded.plays
            OR album_play_totals.last_played_at_ms IS NOT excluded.last_played_at_ms
            OR album_play_totals.last_played_date_ymd IS NOT excluded.last_played_date_ymd",
        [rev],
    )?;

    Ok(())
}

fn sync_catalog_play_columns(connection: &Connection) -> Result<(), Error> {
    let listener: Option<i64> = connection
        .query_row("SELECT min(id) FROM listener", [], |row| row.get(0))
        .optional()?
        .flatten();
    let Some(listener) = listener else {
        return Ok(());
    };
    connection.execute(
        "UPDATE track
         SET plays = coalesce(
           (SELECT lrs.plays FROM listener_recording_state lrs
            WHERE lrs.listener_id = ?1 AND lrs.recording_id = track.recording_id),
           0
         )
         WHERE plays IS NOT coalesce(
           (SELECT lrs.plays FROM listener_recording_state lrs
            WHERE lrs.listener_id = ?1 AND lrs.recording_id = track.recording_id),
           0
         )",
        [listener],
    )?;
    connection.execute(
        "UPDATE release
         SET plays = coalesce(
           (SELECT apt.plays FROM album_play_totals apt
            WHERE apt.listener_id = ?1 AND apt.tile_key = release.tile_key),
           0
         )
         WHERE tile_key IS NOT NULL
           AND plays IS NOT coalesce(
             (SELECT apt.plays FROM album_play_totals apt
              WHERE apt.listener_id = ?1 AND apt.tile_key = release.tile_key),
             0
           )",
        [listener],
    )?;
    Ok(())
}
