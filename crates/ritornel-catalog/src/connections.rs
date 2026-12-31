//! How well the library knows the people that an album credits, from its other albums.
//! It only decides who goes first of people that nothing else puts in an order. See
//! "On the page" in docs/internals/album-credits.md.
//!
//! What a stored document says is in no column, so whom each album credits is kept in
//! memory by the revision of its documents, and only what has changed is read again.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Mutex, MutexGuard};

use ritornel_domain::credits::PersonSignals;
use ritornel_domain::identify::Identifier;
use ritornel_store::list_catalog_revisions;
use rusqlite::Connection;

use crate::artist_ids::{ArtistReader, RELEASE};
use crate::artwork_store::{ARTIST, LINKS_FROM, PersonId};
use crate::credit_store::{Choices, Subject, document_text, matches, stored_choices};
use crate::resolver_task::rows;
use crate::{Error, Id};

/// A release of the library with the album that it is of, by their rows.
type Release = (i64, i64);

/// Whom the stored documents credit, as of one state of the library.
#[derive(Debug, Default)]
pub(crate) struct Connections(Mutex<Known>);

#[derive(Debug, Default)]
struct Known {
    /// The library revision that this is of.
    at: Option<u64>,
    /// The albums that are matched, by what they are matched to.
    albums: BTreeMap<Identifier, Album>,
    /// The members of each group, by its MusicBrainz ID, with the revision of its document.
    groups: BTreeMap<String, (i64, Vec<String>)>,
}

#[derive(Debug, Default)]
struct Album {
    /// The documents that its credits are from, each with its revision.
    documents: Vec<(Subject, i64)>,
    /// Whoever those credit.
    people: BTreeSet<PersonId>,
    /// The MusicBrainz IDs of the artists that the release is by.
    artists: BTreeSet<String>,
    /// The releases of the library that are matched to it and on the wall.
    releases: Vec<Release>,
}

impl Connections {
    /// How well the library knows each of these people, who may go by several IDs, apart
    /// from the album of `release` and whatever else is by any of its artists.
    pub(crate) fn of(
        &self,
        connection: &Connection,
        artists: ArtistReader,
        release: Id,
        people: &[BTreeSet<PersonId>],
    ) -> Result<Vec<PersonSignals>, Error> {
        let mut known = self.known()?;
        known.refresh(connection, artists)?;
        known.signals(connection, release, people)
    }

    /// What is known so far. A panic may have left it half made: it is dropped then, and
    /// all of it is read again.
    fn known(&self) -> Result<MutexGuard<'_, Known>, Error> {
        if let Err(mut poisoned) = self.0.lock() {
            **poisoned.get_mut() = Known::default();
            self.0.clear_poison();
        }
        let known = self.0.lock();
        known.map_err(|_| Error::Corrupt("the lock of whom albums credit is poisoned"))
    }
}

impl Known {
    fn refresh(&mut self, connection: &Connection, artists: ArtistReader) -> Result<(), Error> {
        let (revision, _) = list_catalog_revisions(connection)?;
        if self.at == Some(revision) {
            return Ok(());
        }
        // Until all of it is read, it is of no state.
        self.at = None;
        let documents: BTreeMap<Subject, i64> = rows(
            connection,
            "SELECT source, scheme, value, rev FROM credit_document WHERE outcome = 'found'",
            |row| {
                let (scheme, value) = (row.get("scheme")?, row.get("value")?);
                let of = Subject {
                    source: row.get("source")?,
                    id: Identifier { scheme, value },
                };
                Ok((of, row.get("rev")?))
            },
        )?
        .into_iter()
        .collect();
        self.read_groups(connection, artists, &documents)?;

        let mut on_wall: BTreeMap<i64, i64> = rows(
            connection,
            "SELECT id, release_group_id FROM release WHERE tile_key IS NOT NULL",
            |row| Ok((row.get("id")?, row.get("release_group_id")?)),
        )?
        .into_iter()
        .collect();
        let mut matched: BTreeMap<Identifier, Vec<Release>> = BTreeMap::new();
        for (row, ids) in matches(connection)? {
            if let Some((to, album)) = ids.to().zip(on_wall.remove(&row)) {
                matched.entry(to.clone()).or_default().push((row, album));
            }
        }
        let mut choices = stored_choices(connection)?;
        let sources: BTreeSet<&str> = documents.keys().map(|of| &*of.source).collect();
        let mut before = std::mem::take(&mut self.albums);
        for (to, releases) in matched {
            let chosen = choices.remove(&to).unwrap_or_default();
            let of = documents_of(&to, chosen, &sources, &documents);
            let mut album = before.remove(&to).unwrap_or_default();
            if album.documents != of {
                album = Album::read(connection, artists, of)?;
            }
            album.releases = releases;
            self.albums.insert(to, album);
        }
        self.at = Some(revision);
        Ok(())
    }

    fn read_groups(
        &mut self,
        connection: &Connection,
        artists: ArtistReader,
        documents: &BTreeMap<Subject, i64>,
    ) -> Result<(), Error> {
        let mut before = std::mem::take(&mut self.groups);
        let is_artist = |of: &Subject| of.source == LINKS_FROM && of.id.scheme == ARTIST;
        for (of, rev) in documents.iter().filter(|(of, _)| is_artist(of)) {
            let id = of.id.value.to_ascii_lowercase();
            let known = before.remove(&id);
            let group = match known.filter(|(at, _)| at == rev) {
                Some(known) => known,
                None => (*rev, (artists.members)(&document_text(connection, of)?)),
            };
            self.groups.insert(id, group);
        }
        Ok(())
    }

    fn signals(
        &self,
        connection: &Connection,
        release: Id,
        people: &[BTreeSet<PersonId>],
    ) -> Result<Vec<PersonSignals>, Error> {
        let excluded = self.beside(connection, release)?;
        let mut bands: HashMap<&str, Vec<&str>> = HashMap::new();
        for (group, (_, members)) in &self.groups {
            for member in members {
                bands.entry(member).or_default().push(group);
            }
        }
        // Whoever of these people has an album once it is by the artist with an ID.
        let mut by: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
        for (at, ids) in people.iter().enumerate() {
            for id in ids {
                if let PersonId::MusicBrainz(id) = id {
                    let id = id.to_string();
                    for band in bands.get(&*id).into_iter().flatten() {
                        by.entry((*band).to_owned()).or_default().insert(at);
                    }
                    by.entry(id).or_default().insert(at);
                }
            }
        }
        // The albums of each person, by their place, where there are any.
        let mut own: BTreeMap<usize, BTreeSet<i64>> = BTreeMap::new();
        let mut add = |artist: &String, (release, album): Release| {
            for at in by.get(artist).into_iter().flatten() {
                if !excluded.contains(&release) {
                    own.entry(*at).or_default().insert(album);
                }
            }
        };
        for (artist, release) in tagged_with(connection, by.keys())? {
            add(&artist, release);
        }
        for album in self.albums.values() {
            for artist in &album.artists {
                album.releases.iter().for_each(|of| add(artist, *of));
            }
        }
        let mut credited: BTreeMap<usize, BTreeSet<i64>> = BTreeMap::new();
        let mut without: HashMap<PersonId, Vec<usize>> = HashMap::new();
        for (at, ids) in people
            .iter()
            .enumerate()
            .filter(|(at, _)| !own.contains_key(at))
        {
            for id in ids {
                without.entry(*id).or_default().push(at);
            }
        }
        for album in self.albums.values() {
            let releases = album
                .releases
                .iter()
                .filter(|(of, _)| !excluded.contains(of));
            let albums: Vec<i64> = releases.map(|(_, album)| *album).collect();
            if albums.is_empty() {
                continue;
            }
            for at in album
                .people
                .iter()
                .filter_map(|id| without.get(id))
                .flatten()
            {
                credited.entry(*at).or_default().extend(&albums);
            }
        }
        let count = |of: &BTreeMap<usize, BTreeSet<i64>>, at: usize| {
            let albums = of.get(&at).map_or(0, BTreeSet::len);
            u32::try_from(albums).unwrap_or(u32::MAX)
        };
        let signals = (0..people.len()).map(|at| PersonSignals {
            artist_albums: count(&own, at),
            credited_albums: count(&credited, at),
            has_portrait: false,
        });
        Ok(signals.collect())
    }

    /// The releases of the album that this one is of, and all by any of its artists: by
    /// whoever the library has them as, and by their MusicBrainz ID, as
    /// [`signals`](Self::signals) counts them.
    fn beside(&self, connection: &Connection, release: Id) -> Result<BTreeSet<i64>, Error> {
        let mut same = connection.prepare_cached(
            "SELECT other.id FROM release r JOIN release other USING (release_group_id)
             WHERE r.public_uuid = ?1",
        )?;
        let same = same.query_map([release.as_bytes()], |row| row.get("id"))?;
        let mut beside: BTreeSet<i64> = same.collect::<Result<_, _>>()?;
        let is_same = |album: &&Album| album.releases.iter().any(|(of, _)| beside.contains(of));
        let matched = self.albums.values().filter(is_same);
        let mut ids: BTreeSet<String> = matched.flat_map(|of| &of.artists).cloned().collect();
        let mut artists = connection.prepare_cached(
            "SELECT DISTINCT coalesce(s.successor_id, p.artist_id) AS artist
             FROM release r
             JOIN artist_credit_name p ON p.artist_credit_id = r.display_artist_credit_id
             LEFT JOIN entity_successor s ON s.entity_id = p.artist_id
             WHERE r.public_uuid = ?1",
        )?;
        let artists = artists.query_map([release.as_bytes()], |row| row.get("artist"))?;
        let artists = artists.collect::<Result<Vec<i64>, _>>()?;
        ids.extend(tags_of(connection, &artists)?);
        let named = releases_by(connection, &artists)?.into_iter();
        beside.extend(named.map(|(_, (of, _))| of));
        let tagged = tagged_with(connection, ids.iter())?.into_iter();
        beside.extend(tagged.map(|(_, (of, _))| of));
        let albums = self.albums.values();
        let albums = albums.filter(|of| !of.artists.is_disjoint(&ids));
        beside.extend(albums.flat_map(|of| &of.releases).map(|(of, _)| *of));
        Ok(beside)
    }
}

impl Album {
    fn read(
        connection: &Connection,
        artists: ArtistReader,
        documents: Vec<(Subject, i64)>,
    ) -> Result<Self, Error> {
        let mut album = Self::default();
        for (of, _) in &documents {
            let text = document_text(connection, of)?;
            album.people.extend((artists.people)(&text));
            if of.id.scheme == RELEASE {
                let by = (artists.read)(&text).into_iter();
                album.artists.extend(by.filter_map(|artist| artist.mbid));
            }
        }
        album.documents = documents;
        Ok(album)
    }
}

/// The documents about what an album is matched to, and about what was chosen for it.
fn documents_of(
    to: &Identifier,
    chosen: Choices,
    sources: &BTreeSet<&str>,
    documents: &BTreeMap<Subject, i64>,
) -> Vec<(Subject, i64)> {
    let of = |source: &str, id: Identifier| Subject {
        source: source.to_owned(),
        id,
    };
    let matched = sources.iter().map(|source| of(source, to.clone()));
    let chosen = chosen.into_iter().flat_map(|(source, (choice, _))| {
        let documents = choice.documents.into_iter();
        documents.map(move |id| Subject {
            source: source.clone(),
            id,
        })
    });
    let all: BTreeSet<Subject> = matched.chain(chosen).collect();
    let all = all.into_iter();
    all.filter_map(|of| documents.get(&of).map(|rev| (of.clone(), *rev)))
        .collect()
}

/// The releases by the artists whose tags have one of these MusicBrainz IDs.
fn tagged_with<'a>(
    connection: &Connection,
    mbids: impl Iterator<Item = &'a String>,
) -> Result<Vec<(String, Release)>, Error> {
    let mbids: Vec<_> = mbids.collect();
    if mbids.is_empty() {
        return Ok(Vec::new());
    }
    let mut tagged = connection.prepare_cached(TAGGED_WITH)?;
    let tagged = tagged.query_map([serde_json::to_string(&mbids)?], |row| {
        Ok((row.get("artist")?, row.get("key_value")?))
    })?;
    let mut ids: BTreeMap<i64, Vec<String>> = BTreeMap::new();
    for found in tagged {
        let (artist, mbid) = found?;
        ids.entry(artist).or_default().push(mbid);
    }
    let artists: Vec<i64> = ids.keys().copied().collect();
    let releases = releases_by(connection, &artists)?.into_iter();
    let releases = releases.flat_map(|(artist, release)| {
        let ids = ids.get(&artist).into_iter().flatten();
        ids.map(move |id| (id.clone(), release))
    });
    Ok(releases.collect())
}

/// The MusicBrainz IDs in the tags of these artists, and of whoever was joined to one.
fn tags_of(connection: &Connection, artists: &[i64]) -> Result<BTreeSet<String>, Error> {
    let mut tags = connection.prepare_cached(TAGS_OF)?;
    let tags = tags.query_map([serde_json::to_string(artists)?], |row| {
        row.get("key_value")
    })?;
    Ok(tags.collect::<Result<_, _>>()?)
}

/// The releases on the wall that are by these artists, or by whoever was joined to one.
fn releases_by(connection: &Connection, artists: &[i64]) -> Result<Vec<(i64, Release)>, Error> {
    if artists.is_empty() {
        return Ok(Vec::new());
    }
    let mut releases = connection.prepare_cached(RELEASES_BY)?;
    let releases = releases.query_map([serde_json::to_string(artists)?], |row| {
        let release = (row.get("id")?, row.get("release_group_id")?);
        Ok((row.get("artist")?, release))
    })?;
    Ok(releases.collect::<Result<_, _>>()?)
}

/// The joins are crossed to keep their order: without statistics SQLite would go through
/// every key.
const TAGGED_WITH: &str = "SELECT k.key_value, coalesce(s.successor_id, k.artist_id) AS artist
     FROM json_each(?1) wanted
     CROSS JOIN artist_key k ON k.key_kind = 'mbid' AND k.key_value = wanted.value
     LEFT JOIN entity_successor s ON s.entity_id = k.artist_id";

const TAGS_OF: &str = "WITH wanted (named) AS (
       SELECT value FROM json_each(?1)
       UNION ALL
       SELECT entity_id FROM json_each(?1)
       CROSS JOIN entity_successor ON successor_id = value AND kind = 'artist'
     )
     SELECT DISTINCT k.key_value FROM wanted
     CROSS JOIN artist_key k ON k.artist_id = named AND k.key_kind = 'mbid'";

const RELEASES_BY: &str = "WITH wanted (artist, named) AS (
       SELECT value, value FROM json_each(?1)
       UNION ALL
       SELECT successor_id, entity_id FROM json_each(?1)
       CROSS JOIN entity_successor ON successor_id = value AND kind = 'artist'
     )
     SELECT DISTINCT artist, r.id, r.release_group_id
     FROM wanted
     CROSS JOIN artist_credit_name p ON p.artist_id = named
     JOIN release r ON r.display_artist_credit_id = p.artist_credit_id
     WHERE r.tile_key IS NOT NULL";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panic_leaves_nothing_behind_and_later_reads_are_kept() {
        let connections = Connections::default();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut known = connections.known().unwrap();
            known.at = Some(1);
            panic!("halfway");
        }));
        assert!(panicked.is_err());
        assert_eq!(connections.known().unwrap().at, None);
        connections.known().unwrap().at = Some(2);
        assert_eq!(connections.known().unwrap().at, Some(2));
    }

    /// A page is read often, so none of this may go through all releases, credits or keys.
    #[test]
    fn artists_and_their_releases_are_found_by_indexes() {
        let connection = Connection::open_in_memory().unwrap();
        // The tables of its search index come with the index, and cannot be made again.
        for statement in include_str!("../../../schema/library.sql").split("\n\n") {
            let _ = connection.execute_batch(statement);
        }
        let by_name = [
            "entity_successor_successor",
            "artist_credit_name_artist",
            "release_display_artist_credit",
        ];
        for (query, indexes) in [
            (RELEASES_BY, &by_name[..]),
            // By the kind alone it would go through every tag.
            (TAGGED_WITH, &["(key_kind=? AND key_value=?)"]),
            (TAGS_OF, &["entity_successor_successor", "artist_key"]),
        ] {
            let mut plan = connection
                .prepare(&format!("EXPLAIN QUERY PLAN {query}"))
                .unwrap();
            let steps = plan.query_map(["[1]"], |row| row.get::<_, String>("detail"));
            let steps: Vec<String> = steps.unwrap().collect::<Result<_, _>>().unwrap();
            for index in indexes {
                assert!(steps.iter().any(|of| of.contains(index)), "{steps:#?}");
            }
            let scans = steps.iter().filter(|of| of.starts_with("SCAN"));
            let is_of_input = |of: &&String| of.contains("json_each") || of.contains("wanted");
            assert_eq!(scans.filter(|of| !is_of_input(of)).count(), 0, "{steps:#?}");
        }
    }
}
