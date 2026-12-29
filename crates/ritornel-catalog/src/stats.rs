//! `library.stats`: what the library holds and what the scans made of it.
//! Until there is anything to browse with, this is how the owner sees what
//! a scan produced.
//!
//! An entity is counted only if a file that is not retired is bound to it:
//! a recording or an appearance that every file has left is still a row,
//! and is not counted.

use ritornel_contract::{Count, LibraryStats};
use ritornel_store::shown_cover;
use rusqlite::Connection;

use crate::{Catalog, Error};

/// The files by whether they are retired and by their codec, those that are most first.
const FILES: &str =
    "SELECT si.retired_at_ms IS NOT NULL AS is_retired, aa.codec, count(*) AS files,
       sum(si.size_bytes) AS bytes, count(si.missing_since_ms) AS missing,
       count(sr.id) - count(sr.audio_asset_id) AS unreadable,
       count(iif(si.current_recording_id IS NULL, sr.audio_asset_id, NULL)) AS unresolved,
       sum(f.has_mbid) AS with_mbid
FROM source_item si
LEFT JOIN source_item_revision sr ON sr.id = si.current_revision_id
LEFT JOIN audio_asset aa ON aa.id = sr.audio_asset_id
LEFT JOIN source_item_facts f ON f.revision_id = si.current_revision_id
WHERE si.item_kind = 'file'
GROUP BY is_retired, aa.codec ORDER BY files DESC, aa.codec";

/// What is counted of the files that are not retired and are bound, as rows of a
/// field of [`LibraryStats`], a name within it, and a count. It is one statement
/// because working out those files and what they are bound to is most of the cost.
/// `CROSS JOIN` reads the few groups or files at hand first, not a whole table.
const BOUND: &str = concat!(
    "WITH live AS MATERIALIZED (
  SELECT a.recording_id AS recording, a.track_id AS appearance, a.method, a.needs_review,
         si.current_revision_id AS revision
  FROM placement a JOIN source_item si ON si.id = a.source_item_id
  WHERE si.retired_at_ms IS NULL AND si.item_kind = 'file'),
apps AS MATERIALIZED (
  SELECT DISTINCT coalesce(sta.successor_id, live.appearance) AS id
  FROM live
  LEFT JOIN entity_successor sta ON sta.entity_id = live.appearance
  WHERE live.appearance IS NOT NULL),
rels AS MATERIALIZED (
  SELECT DISTINCT coalesce(srel.successor_id, ta.release_id) AS id FROM apps
  JOIN track ta ON ta.id = apps.id
  LEFT JOIN entity_successor srel ON srel.entity_id = ta.release_id
  WHERE ta.release_id IS NOT NULL),
grps AS MATERIALIZED (
  SELECT DISTINCT rel.release_group_id AS id FROM rels JOIN release rel ON rel.id = rels.id)
SELECT 'artists' AS field, NULL AS name,
       count(DISTINCT coalesce(sa.successor_id, n.artist_id)) AS count
  FROM artist_credit_name n
  LEFT JOIN entity_successor sa ON sa.entity_id = n.artist_id
  WHERE n.artist_credit_id IN (
    SELECT ta.display_artist_credit_id FROM apps JOIN track ta ON ta.id = apps.id
    UNION SELECT rel.display_artist_credit_id FROM rels JOIN release rel ON rel.id = rels.id)
UNION ALL SELECT 'release_groups', NULL, count(*) FROM grps
UNION ALL SELECT 'releases', NULL, count(*) FROM rels
UNION ALL SELECT 'recordings', NULL, count(DISTINCT coalesce(sr.successor_id, live.recording))
  FROM live LEFT JOIN entity_successor sr ON sr.entity_id = live.recording
UNION ALL SELECT 'tracks', NULL, count(*) FROM apps
UNION ALL SELECT 'loose_tracks', NULL, count(*) FROM apps JOIN track ta ON ta.id = apps.id
  WHERE ta.release_id IS NULL
UNION ALL SELECT 'decisions', method, count(*) FROM live GROUP BY method
UNION ALL SELECT 'needs_review', NULL, sum(needs_review) FROM live
UNION ALL SELECT 'kinds', g.display_primary_type, count(*)
  FROM grps CROSS JOIN release_group g ON g.id = grps.id
  WHERE g.display_primary_type IS NOT NULL GROUP BY g.display_primary_type
UNION ALL SELECT 'groups_with_first_year', NULL, count(g.display_first_year)
  FROM grps CROSS JOIN release_group g ON g.id = grps.id
-- From a tag: a file of one of its releases carries an original date that holds a year.
UNION ALL SELECT 'groups_with_first_year_from_tag', NULL, count(DISTINCT rel.release_group_id)
  FROM live
  CROSS JOIN source_item_facts f ON f.revision_id = live.revision
  CROSS JOIN track ta ON ta.id = live.appearance
  CROSS JOIN release rel ON rel.id = ta.release_id
  CROSS JOIN release_group g ON g.id = rel.release_group_id
  WHERE f.has_original_date_year = 1 AND g.display_first_year IS NOT NULL
UNION ALL SELECT 'releases_with_cover', NULL, count(*)
  FROM rels JOIN release rel ON rel.id = rels.id
  LEFT JOIN artwork_display ad ON ad.subject_kind = 'album_cover' AND ad.entity_id = rel.id
  WHERE ",
    shown_cover!("rel", "ad"),
    " IS NOT NULL
ORDER BY field, count DESC, name"
);

fn count(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

fn stats(connection: &Connection) -> Result<LibraryStats, Error> {
    let transaction = connection.unchecked_transaction()?;
    let connection: &Connection = &transaction;
    let one = |sql: &str| -> Result<u64, Error> {
        Ok(count(connection.query_row(sql, [], |row| row.get(0))?))
    };
    let mut stats = LibraryStats {
        library_revision: one("SELECT rev FROM library_meta WHERE id = 1")?,
        images: one("SELECT count(*) FROM image")?,
        ..LibraryStats::default()
    };

    let mut statement = connection.prepare(FILES)?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let number = |column: &str| -> Result<u64, Error> {
            Ok(count(row.get::<_, Option<_>>(column)?.unwrap_or(0)))
        };
        let files = number("files")?;
        if row.get("is_retired")? {
            stats.files_retired += files;
            continue;
        }
        stats.files += files;
        stats.file_bytes += number("bytes")?;
        stats.files_missing += number("missing")?;
        stats.files_unreadable += number("unreadable")?;
        stats.unresolved += number("unresolved")?;
        stats.files_with_musicbrainz_id += number("with_mbid")?;
        if let Some(name) = row.get("codec")? {
            stats.codecs.push(Count { name, count: files });
        }
    }
    if stats.files_unreadable > 0 {
        let mut statement = connection.prepare(
            "SELECT sr.scan_error_kind || ': ' || sr.scan_error_message AS name, count(*) AS files
             FROM source_item si JOIN source_item_revision sr ON sr.id = si.current_revision_id
             WHERE si.item_kind = 'file' AND si.retired_at_ms IS NULL
               AND sr.audio_asset_id IS NULL
             GROUP BY name ORDER BY files DESC, name LIMIT 8",
        )?;
        let reasons = statement.query_map([], |row| {
            let name: Option<String> = row.get("name")?;
            Ok(Count {
                name: name.unwrap_or_else(|| "unknown".to_owned()),
                count: count(row.get("files")?),
            })
        })?;
        stats.unreadable_reasons = reasons.collect::<Result<_, _>>()?;
    }

    let mut statement = connection.prepare(BOUND)?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let field: String = row.get("field")?;
        let found = count(row.get::<_, Option<_>>("count")?.unwrap_or(0));
        match field.as_str() {
            "artists" => stats.artists = found,
            "release_groups" => stats.release_groups = found,
            "releases" => stats.releases = found,
            "recordings" => stats.recordings = found,
            "tracks" => stats.tracks = found,
            "loose_tracks" => stats.loose_tracks = found,
            "needs_review" => stats.needs_review = found,
            "groups_with_first_year" => stats.groups_with_first_year = found,
            "groups_with_first_year_from_tag" => stats.groups_with_first_year_from_tag = found,
            "releases_with_cover" => stats.releases_with_cover = found,
            "decisions" => stats.decisions.push(Count {
                name: row.get("name")?,
                count: found,
            }),
            "kinds" => {
                stats.groups_with_kind += found;
                stats.kinds.push(Count {
                    name: row.get("name")?,
                    count: found,
                });
            }
            _ => return Err(rusqlite::Error::InvalidColumnName(field).into()),
        }
    }
    Ok(stats)
}

impl Catalog {
    /// What the library holds, counted in one read transaction.
    pub fn stats(&self) -> Result<LibraryStats, Error> {
        self.read(stats)
    }
}

#[cfg(test)]
mod tests {
    use ritornel_store::migrate;
    use rusqlite::Connection;

    #[test]
    fn files_in_force_are_worked_out_once() {
        let mut connection = Connection::open_in_memory().unwrap();
        migrate::run(
            &mut connection,
            migrate::LIBRARY,
            &ritornel_store::SystemClock,
        )
        .unwrap();
        let explained = format!("EXPLAIN QUERY PLAN {}", super::BOUND);
        let mut statement = connection.prepare(&explained).unwrap();
        let steps = statement.query_map([], |row| row.get("detail")).unwrap();
        let steps: Vec<String> = steps.collect::<Result<_, _>>().unwrap();
        for set in ["live", "apps", "rels", "grps"] {
            let made = format!("MATERIALIZE {set}");
            assert_eq!(
                steps.iter().filter(|step| **step == made).count(),
                1,
                "{steps:#?}"
            );
        }
        // `a` is `placement`.
        let reads = |step: &&String| step.split(' ').nth(1) == Some("a");
        assert_eq!(steps.iter().filter(reads).count(), 1, "{steps:#?}");
    }
}
