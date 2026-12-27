//! Reading the rows of a view: what each row says now.
//!
//! Each kind is read in a few statements over the whole window, never one
//! a row, each by an index: a primary key, or one of those the library's
//! migration adds for these reads, named where they are used.

use std::collections::HashMap;

use ritornel_contract::{
    AlbumRef, AlbumTile, ArtistRow, CopyRole, Credit, Format, Id, Quality, TrackCopy, TrackRow,
};
use ritornel_store::shown_cover;
use rusqlite::Connection;

use super::{discography, for_each_in};
use crate::Error;

fn id(bytes: [u8; 16]) -> Id {
    Id::from_bytes(bytes)
}

fn count(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

/// The credits with these keys: their text, and their artists in order, by
/// the public ID of the artist each is now.
fn credits(connection: &Connection, keys: &[i64]) -> Result<HashMap<i64, Credit>, Error> {
    let mut credits: HashMap<i64, Credit> = HashMap::new();
    for_each_in(
        connection,
        "SELECT id, display_text FROM artist_credit WHERE id IN ({})",
        keys,
        |row| {
            credits.insert(
                row.get(0)?,
                Credit {
                    text: row.get(1)?,
                    artist_ids: Vec::new(),
                },
            );
            Ok(())
        },
    )?;
    // By `artist_credit_name (artist_credit_id, position)`, an index.
    for_each_in(
        connection,
        "SELECT acn.artist_credit_id, ca.public_uuid
         FROM artist_credit_name acn
         LEFT JOIN entity_successor sa ON sa.entity_id = acn.artist_id
         JOIN artist ca ON ca.id = coalesce(sa.successor_id, acn.artist_id)
         WHERE acn.artist_credit_id IN ({})
         ORDER BY acn.artist_credit_id, acn.position",
        keys,
        |row| {
            if let Some(credit) = credits.get_mut(&row.get::<_, i64>(0)?) {
                credit.artist_ids.push((id(row.get(1)?)).into());
            }
            Ok(())
        },
    )?;
    Ok(credits)
}

// ---------------------------------------------------------------- artists

/// One of an artist's records, as the Albums list shows it.
struct ArtistTile {
    /// The release it shows.
    release: i64,
    /// The year it first came out.
    year: Option<i64>,
    /// Its title, as it is filed.
    title_key: String,
    /// Its cover.
    art: Option<[u8; 16]>,
}

/// Joins `p`, the picture that release `r` shows, if it shows one.
pub(super) const COVER_JOIN: &str = concat!(
    "LEFT JOIN artwork_display ad
           ON ad.subject_kind = 'album_cover' AND ad.entity_id = r.id
         LEFT JOIN image p ON p.id = ",
    shown_cover!("r", "ad")
);

/// Artists' own records as the Albums list shows them, by the artists in
/// `{}`. Most releases are listed: without statistics SQLite could otherwise
/// scan them all rather than look up each artist's shelf.
pub(super) fn own_records_sql() -> String {
    format!(
        "SELECT s.artist_id, r.id, r.sort_year, r.plain_title, p.public_uuid
         FROM artist_tile_shelf s
         JOIN release r ON r.tile_key = s.tile_key AND likely(r.listed = 1)
         {COVER_JOIN}
         WHERE s.artist_id IN ({{}}) AND s.shelf < {}",
        discography::APPEARS_ON
    )
}

pub(super) fn artists(
    connection: &Connection,
    keys: &[i64],
) -> Result<Vec<Option<ArtistRow>>, Error> {
    let mut found: HashMap<i64, (Id, Option<String>, Option<String>)> = HashMap::new();
    for_each_in(
        connection,
        "SELECT id, public_uuid, display_name, display_sort_name FROM artist
         WHERE id IN ({})
           AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = artist.id)",
        keys,
        |row| {
            found.insert(row.get(0)?, (id(row.get(1)?), row.get(2)?, row.get(3)?));
            Ok(())
        },
    )?;
    let live: Vec<i64> = keys
        .iter()
        .copied()
        .filter(|key| found.contains_key(key))
        .collect();

    let mut records: HashMap<i64, Vec<ArtistTile>> = HashMap::new();
    for_each_in(connection, &own_records_sql(), &live, |row| {
        records.entry(row.get(0)?).or_default().push(ArtistTile {
            release: row.get(1)?,
            year: row.get(2)?,
            title_key: row.get(3)?,
            art: row.get(4)?,
        });
        Ok(())
    })?;

    // Their portraits: what a listener chose, which may be none, or else that of a
    // picture folder, or else one that was downloaded.
    let mut portraits: HashMap<i64, Option<Id>> = HashMap::new();
    for_each_in(
        connection,
        "SELECT a.id, p.public_uuid FROM artist a
         LEFT JOIN artwork_display ad ON ad.subject_kind = 'artist_portrait' AND ad.entity_id = a.id
         LEFT JOIN artist_image ap ON ap.artist_id = a.id AND ap.kind = 'portrait'
         LEFT JOIN image p ON p.id = CASE WHEN ad.override_own = 1 THEN ad.image_id
           ELSE coalesce(ap.image_id, ad.image_id) END
         WHERE a.id IN ({}) AND (p.id IS NOT NULL OR ad.override_own = 1)",
        &live,
        |row| {
            portraits.insert(row.get(0)?, row.get::<_, Option<_>>(1)?.map(id));
            Ok(())
        },
    )?;

    // How many tracks the records they show have, by
    // `track_release`.
    let shown: Vec<i64> = records
        .values()
        .flat_map(|records| records.iter().map(|tile| tile.release))
        .collect();
    let tracks = track_counts(connection, &shown)?;

    Ok(keys
        .iter()
        .map(|key| {
            let (artist_id, name, sort_name) = found.get(key)?;
            let tiles = records.get(key);
            let album_count = tiles.map_or(0, Vec::len) as u64;
            let track_count = tiles.map_or(0, |tiles| {
                tiles
                    .iter()
                    .map(|tile| tracks.get(&tile.release).map_or(0, |(count, _)| *count))
                    .sum()
            });
            // Their portrait, else their earliest record that has a cover:
            // by the year it first came out, then by title, then by which
            // came into the library first. A listener who wants no portrait
            // gets no cover in its place.
            let portrait = portraits.get(key).copied();
            let cover = || {
                tiles.and_then(|tiles| {
                    tiles
                        .iter()
                        .filter(|tile| tile.art.is_some())
                        .min_by(|a, b| {
                            a.year
                                .unwrap_or(i64::MAX)
                                .cmp(&b.year.unwrap_or(i64::MAX))
                                .then_with(|| a.title_key.cmp(&b.title_key))
                                .then(a.release.cmp(&b.release))
                        })
                        .and_then(|tile| tile.art.map(id))
                })
            };
            Some(ArtistRow {
                play_count: None,
                artist_id: (*artist_id).into(),
                name: name.clone(),
                sort_name: sort_name.clone(),
                album_count,
                track_count,
                image_id: portrait.unwrap_or_else(cover).map(Into::into),
                portrait: portrait.flatten().is_some(),
            })
        })
        .collect())
}

/// How many tracks each of these releases has, and how long they are.
pub(super) fn track_counts(
    connection: &Connection,
    releases: &[i64],
) -> Result<HashMap<i64, (u64, u64)>, Error> {
    let mut counts = HashMap::new();
    for_each_in(
        connection,
        "SELECT release_id, count(*), total(display_duration_ms) FROM track
         WHERE release_id IN ({}) AND filed_title IS NOT NULL
         GROUP BY release_id",
        releases,
        |row| {
            let duration: f64 = row.get(2)?;
            counts.insert(
                row.get::<_, i64>(0)?,
                (count(row.get(1)?), duration.max(0.0) as u64),
            );
            Ok(())
        },
    )?;
    Ok(counts)
}

// ---------------------------------------------------------------- albums

struct ShownRelease {
    public_id: Id,
    title: Option<String>,
    year: Option<i64>,
    credit: Option<i64>,
    art: Option<Id>,
}

pub(super) fn albums(
    connection: &Connection,
    keys: &[i64],
) -> Result<Vec<Option<AlbumTile>>, Error> {
    albums_as(connection, keys, &HashMap::new())
}

/// The same, where a tile in `as_release` shows that release of its group.
pub(super) fn albums_as(
    connection: &Connection,
    keys: &[i64],
    as_release: &HashMap<i64, i64>,
) -> Result<Vec<Option<AlbumTile>>, Error> {
    let groups: Vec<i64> = keys.iter().copied().filter(|key| *key > 0).collect();
    let expanded: Vec<i64> = keys
        .iter()
        .filter(|key| **key < 0)
        .map(|key| -key)
        .collect();

    // The groups: their public IDs, and the year each first came out.
    let mut group_rows: HashMap<i64, (Id, Option<i64>)> = HashMap::new();
    for_each_in(
        connection,
        "SELECT id, public_uuid, display_first_year FROM release_group
         WHERE id IN ({})",
        &groups,
        |row| {
            group_rows.insert(row.get(0)?, (id(row.get(1)?), row.get(2)?));
            Ok(())
        },
    )?;
    // The releases of groups shown expanded.
    let mut release_rows: HashMap<i64, (Id, i64)> = HashMap::new();
    for_each_in(
        connection,
        "SELECT id, public_uuid, release_group_id FROM release
         WHERE id IN ({}) AND tile_key IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = release.id)",
        &expanded,
        |row| {
            release_rows.insert(row.get(0)?, (id(row.get(1)?), row.get(2)?));
            Ok(())
        },
    )?;
    // Count live versions in both collapsed and expanded groups.
    let all_groups: Vec<i64> = groups
        .iter()
        .copied()
        .chain(release_rows.values().map(|(_, group)| *group))
        .collect();
    let mut versions: HashMap<i64, u64> = HashMap::new();
    for_each_in(
        connection,
        "SELECT release_group_id, count(*) FROM release
         WHERE release_group_id IN ({}) AND tile_key IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = release.id)
         GROUP BY release_group_id",
        &all_groups,
        |row| {
            versions.insert(row.get(0)?, count(row.get(1)?));
            Ok(())
        },
    )?;

    // Explicit edition pages can also request a hidden version of a collapsed tile.
    let mut tile_releases = super::listed_releases(connection, &groups)?;
    let asked = groups
        .iter()
        .filter_map(|key| as_release.get_key_value(key));
    tile_releases.extend(asked);
    tile_releases.extend(release_rows.keys().map(|&key| (-key, key)));
    let shown_keys: Vec<i64> = tile_releases.values().copied().collect();
    let mut shown: HashMap<i64, ShownRelease> = HashMap::new();
    for_each_in(
        connection,
        &format!(
            "SELECT r.id, r.display_title, r.display_year, r.display_artist_credit_id,
                    p.public_uuid, r.public_uuid AS release_uuid
             FROM release r {COVER_JOIN}
             WHERE r.id IN ({{}})"
        ),
        &shown_keys,
        |row| {
            shown.insert(
                row.get(0)?,
                ShownRelease {
                    public_id: id(row.get("release_uuid")?),
                    title: row.get(1)?,
                    year: row.get(2)?,
                    credit: row.get(3)?,
                    art: row.get::<_, Option<[u8; 16]>>(4)?.map(id),
                },
            );
            Ok(())
        },
    )?;
    let credit_keys: Vec<i64> = shown
        .values()
        .filter_map(|release| release.credit)
        .collect();
    let credits = credits(connection, &credit_keys)?;
    // Their tracks, once, for how many and how long, and for their copies,
    // by `track_release`.
    let mut release_of: HashMap<i64, i64> = HashMap::new();
    let mut tracks: HashMap<i64, (u64, u64)> = HashMap::new();
    for_each_in(
        connection,
        "SELECT id, release_id, display_duration_ms FROM track
         WHERE release_id IN ({}) AND filed_title IS NOT NULL",
        &shown_keys,
        |row| {
            let release: i64 = row.get(1)?;
            let duration: Option<i64> = row.get(2)?;
            release_of.insert(row.get(0)?, release);
            let entry = tracks.entry(release).or_default();
            entry.0 += 1;
            entry.1 += count(duration.unwrap_or(0));
            Ok(())
        },
    )?;
    let qualities = qualities(connection, &release_of)?;

    Ok(keys
        .iter()
        .map(|key| {
            let release_key = tile_releases.get(key)?;
            let release = shown.get(release_key)?;
            let (album, year, group) = if *key < 0 {
                let (release_id, group) = release_rows.get(&-key)?;
                (
                    AlbumRef::Release {
                        id: (*release_id).into(),
                    },
                    release.year,
                    *group,
                )
            } else {
                let (group_id, first_year) = group_rows.get(key)?;
                (
                    AlbumRef::ReleaseGroup {
                        id: (*group_id).into(),
                    },
                    first_year.or(release.year),
                    *key,
                )
            };
            let (track_count, duration_ms) = tracks.get(release_key).copied().unwrap_or((0, 0));
            Some(AlbumTile {
                play_count: None,
                album,
                shown_release_id: Some(release.public_id.into()),
                title: release.title.clone(),
                artist_credit: release
                    .credit
                    .and_then(|credit| credits.get(&credit).cloned()),
                year,
                track_count,
                duration_ms,
                version_count: versions.get(&group).copied().unwrap_or(1),
                image_id: release.art.map(Into::into),
                quality: qualities.get(release_key).cloned(),
            })
        })
        .collect())
}

/// How good a format is, best last: lossless before lossy, then more bits,
/// a higher rate, a higher bit rate.
fn grade(format: &Format) -> (bool, u32, u32, u32) {
    (
        format.lossless,
        format.bit_depth.unwrap_or(0),
        format.sample_rate_hz,
        format.bitrate_kbps.unwrap_or(0),
    )
}

/// The best copy across each release's tracks, and whether they differ,
/// from its appearances, given as the release each is on.
pub(super) fn qualities(
    connection: &Connection,
    release_of: &HashMap<i64, i64>,
) -> Result<HashMap<i64, Quality>, Error> {
    let appearances: Vec<i64> = release_of.keys().copied().collect();
    let mut formats: HashMap<i64, Vec<Format>> = HashMap::new();
    for_each_formats(connection, &appearances, |appearance, _, _, format| {
        if let Some(release) = release_of.get(&appearance) {
            formats.entry(*release).or_default().push(format);
        }
    })?;
    Ok(formats
        .into_iter()
        .filter_map(|(release, formats)| {
            let varies = formats
                .first()
                .is_some_and(|first| formats.iter().any(|other| other != first));
            let best = formats.into_iter().max_by_key(grade)?;
            Some((release, Quality { best, varies }))
        })
        .collect())
}

/// Hands `each` the current copy of each of these appearances that the
/// library has read: the appearance, the server and kind of root it is in,
/// and its format, by `placement_track`.
fn for_each_formats(
    connection: &Connection,
    appearances: &[i64],
    mut each: impl FnMut(i64, Id, CopyRole, Format),
) -> Result<(), Error> {
    let has_placement: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'placement')",
        [],
        |r| r.get(0),
    )?;
    if !has_placement {
        return Ok(());
    }
    for_each_in(
        connection,
        "SELECT asg.track_id, srv.public_uuid, lr.kind, aa.codec, aa.lossless,
                aa.bit_depth, aa.sample_rate_hz, aa.bitrate_kbps
         FROM placement asg
         JOIN source_item si ON si.id = asg.source_item_id
         JOIN source_item_revision sr ON sr.id = si.current_revision_id
         JOIN audio_asset aa ON aa.id = sr.audio_asset_id
         JOIN source src ON src.id = si.source_id
         JOIN source lr ON lr.id = src.root_id
         JOIN server srv ON srv.id = lr.server_id
         WHERE si.retired_at_ms IS NULL
           AND si.missing_since_ms IS NULL
           AND asg.track_id IN ({})",
        appearances,
        |row| {
            let kind: String = row.get(2)?;
            let format = Format {
                codec: row.get(3)?,
                lossless: row.get(4)?,
                bit_depth: row.get(5)?,
                sample_rate_hz: row.get(6)?,
                bitrate_kbps: row.get(7)?,
            };
            let role = if kind == "cache" {
                CopyRole::Derived
            } else {
                CopyRole::Master
            };
            each(row.get(0)?, id(row.get(1)?), role, format);
            Ok(())
        },
    )
}

// ---------------------------------------------------------------- songs

struct Appearance {
    public_id: Id,
    recording: i64,
    recording_id: Id,
    release_id: Option<Id>,
    title: Option<String>,
    credit: Option<i64>,
    album_title: Option<String>,
    disc: Option<i64>,
    track: Option<i64>,
    year: Option<i64>,
    duration_ms: Option<i64>,
    added_at: Option<i64>,
}

pub(super) fn songs(connection: &Connection, keys: &[i64]) -> Result<Vec<Option<TrackRow>>, Error> {
    let mut found: HashMap<i64, Appearance> = HashMap::new();
    for_each_in(
        connection,
        "SELECT ta.id, ta.public_uuid, crc.id, crc.public_uuid, r.public_uuid, ta.display_title,
                ta.display_artist_credit_id, r.display_title, ta.display_disc_number,
                ta.display_track_number, r.display_year, ta.display_duration_ms,
                ta.display_added_at_ms
         FROM track ta
         LEFT JOIN entity_successor sr ON sr.entity_id = ta.recording_id
         JOIN recording crc ON crc.id = coalesce(sr.successor_id, ta.recording_id)
         LEFT JOIN release r ON r.id = ta.release_id
         WHERE ta.id IN ({}) AND ta.filed_title IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = ta.id)",
        keys,
        |row| {
            found.insert(
                row.get(0)?,
                Appearance {
                    public_id: id(row.get(1)?),
                    recording: row.get(2)?,
                    recording_id: id(row.get(3)?),
                    release_id: row.get::<_, Option<[u8; 16]>>(4)?.map(id),
                    title: row.get(5)?,
                    credit: row.get(6)?,
                    album_title: row.get(7)?,
                    disc: row.get(8)?,
                    track: row.get(9)?,
                    year: row.get(10)?,
                    duration_ms: row.get(11)?,
                    added_at: row.get(12)?,
                },
            );
            Ok(())
        },
    )?;
    let credit_keys: Vec<i64> = found.values().filter_map(|song| song.credit).collect();
    let credits = credits(connection, &credit_keys)?;

    // Plays: the first listener's ("Queries" in docs/internals/history.md).
    let recordings: Vec<i64> = found.values().map(|song| song.recording).collect();
    let mut plays: HashMap<i64, (u64, Option<i64>)> = HashMap::new();
    let mut said: HashMap<i64, ritornel_store::ratings::Said> = HashMap::new();
    let listener: Option<i64> =
        connection.query_row("SELECT min(id) FROM listener", [], |row| row.get(0))?;
    if let Some(listener) = listener {
        for chunk in recordings.chunks(super::CHUNK) {
            let sql = format!(
                "SELECT recording_id, plays, last_played_at_ms, rating, loved
                 FROM listener_recording_state
                 WHERE listener_id = ? AND recording_id IN ({})",
                super::placeholders(chunk.len())
            );
            let mut statement = connection.prepare(&sql)?;
            let parameters = std::iter::once(listener).chain(chunk.iter().copied());
            let mut rows = statement.query(rusqlite::params_from_iter(parameters))?;
            while let Some(row) = rows.next()? {
                let rec: i64 = row.get(0)?;
                plays.insert(rec, (count(row.get(1)?), row.get(2)?));
                let (rating, loved) = (row.get(3)?, row.get::<_, i64>(4)? != 0);
                said.insert(rec, ritornel_store::ratings::Said { rating, loved });
            }
        }
    }

    let live: Vec<i64> = keys
        .iter()
        .copied()
        .filter(|key| found.contains_key(key))
        .collect();
    let mut copies: HashMap<i64, Vec<TrackCopy>> = HashMap::new();
    for_each_formats(connection, &live, |appearance, server, role, format| {
        copies.entry(appearance).or_default().push(TrackCopy {
            server_id: server.into(),
            role,
            format,
        });
    })?;

    Ok(keys
        .iter()
        .map(|key| {
            let song = found.get(key)?;
            let (play_count, last_played_at) =
                plays.get(&song.recording).copied().unwrap_or((0, None));
            let said = said.get(&song.recording).copied().unwrap_or_default();
            Some(TrackRow {
                track_id: song.public_id.into(),
                recording_id: song.recording_id.into(),
                release_id: song.release_id.map(Into::into),
                title: song.title.clone(),
                artist_credit: song.credit.and_then(|credit| credits.get(&credit).cloned()),
                album_title: song.album_title.clone(),
                disc: song.disc,
                track: song.track,
                year: song.year,
                duration_ms: song.duration_ms,
                play_count,
                last_played_at_ms: last_played_at,
                added_at_ms: song.added_at,
                copies: copies.remove(key).unwrap_or_default(),
                rating: said.rating.and_then(|value| u32::try_from(value).ok()),
                loved: said.loved,
            })
        })
        .collect())
}
