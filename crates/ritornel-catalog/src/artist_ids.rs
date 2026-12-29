//! The MusicBrainz ID to use for an artist's pictures. A release credit can supply
//! a missing tag for artwork alone. It never joins artists in the catalog.

use std::collections::{BTreeMap, BTreeSet};

use ritornel_domain::identify::{Identifier, is_placeholder_artist};
pub use ritornel_domain::library::CreditedArtist;
use ritornel_domain::normalize::normalize;
use rusqlite::Connection;

use crate::artwork_store::{ARTIST, PersonId};
use crate::credit_store::{matches, unpacked};
use crate::match_row::cover_match;
use crate::{Error, Id, SuggestedCovers};

/// The scheme of a release at MusicBrainz.
pub const RELEASE: &str = "musicbrainz:release";

/// The engine reads its stored credit format and validates MusicBrainz IDs.
#[derive(Clone, Copy, Debug)]
pub struct ArtistReader {
    /// Whether an ID is well formed.
    pub is_mbid: fn(&str) -> bool,
    /// Whether the ID stands for nobody in particular.
    pub is_placeholder: fn(&str) -> bool,
    /// One entry per release artist, including those with no usable ID.
    pub read: fn(&str) -> Vec<CreditedArtist>,
    /// The verified Discogs artist number stored inside an artist-links document.
    pub read_discogs: fn(&str) -> Option<u64>,
    /// Whoever a document about a release credits with a part in it.
    pub people: fn(&str) -> Vec<PersonId>,
    /// The MusicBrainz IDs of those who belong or belonged to a group, from its
    /// artist-links document. Guests are not among them.
    pub members: fn(&str) -> Vec<String>,
}

fn identifier(value: String) -> Identifier {
    Identifier {
        scheme: ARTIST.to_owned(),
        value,
    }
}

/// One candidate per release. Count both credits before excluding placeholders.
fn candidate<'a>(name: &str, sole: bool, artists: &'a [CreditedArtist]) -> Option<&'a str> {
    if is_placeholder_artist(name) {
        return None;
    }
    let name = normalize(name);
    let same = |other: &str| normalize(other) == name;
    let mut ids = artists.iter().filter_map(|artist| {
        let id = artist.mbid.as_deref()?;
        (sole && artists.len() == 1
            || same(&artist.name)
            || artist.own_name.as_deref().is_some_and(same))
        .then_some(id)
    });
    let first = ids.next()?;
    ids.all(|id| id == first).then_some(first)
}

const PREDECESSORS: &str = "SELECT ?1 UNION ALL
    SELECT entity_id FROM entity_successor WHERE successor_id = ?1 AND kind = 'artist'";

/// Every ID in the tags of an artist and of their predecessors, whichever of them is used.
/// It is read for thousands in a row: `+?` as in `album` in `artwork_store.rs`.
pub(crate) fn tagged(db: &Connection, artist: Id) -> Result<Vec<Identifier>, Error> {
    let mut keys = db.prepare_cached(
        "SELECT k.key_value FROM artist a
         LEFT JOIN entity_successor s ON s.successor_id = a.id AND s.kind = 'artist'
         JOIN artist_key k ON k.artist_id IN (a.id, s.entity_id)
         WHERE a.public_uuid = +?1 AND k.key_kind = 'mbid'",
    )?;
    let keys = keys.query_map([artist.as_bytes()], |row| row.get::<_, String>("key_value"))?;
    let ids = keys.map(|value| Ok(Identifier::given(ARTIST, &value?)));
    ids.collect()
}

/// The local album credit, with the canonical artist's name and the size of the
/// original credit, even when only one of the parts is being looked up.
const PARTS: &str = "SELECT r.id AS release, a.id AS artist, coalesce(a.display_name, '') AS name,
    NOT EXISTS (SELECT 1 FROM artist_credit_name other
                WHERE other.artist_credit_id = p.artist_credit_id AND other.id <> p.id) AS sole
    FROM artist_credit_name p JOIN release r ON r.display_artist_credit_id = p.artist_credit_id
    LEFT JOIN entity_successor s ON s.entity_id = p.artist_id
    JOIN artist a ON a.id = coalesce(s.successor_id, p.artist_id)
    WHERE NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = r.id)
      AND r.tile_key IS NOT NULL";

const DOCUMENTS: &str = "SELECT value, document_zstd FROM credit_document
    WHERE source = 'musicbrainz' AND scheme = 'musicbrainz:release' AND outcome = 'found'";

impl ArtistReader {
    /// Prefer the artist's own tag, then those of their predecessors. Only an
    /// artist without one needs the credits of their albums.
    pub(crate) fn artist_mbid(
        self,
        db: &Connection,
        artist: i64,
    ) -> Result<Option<Identifier>, Error> {
        let mut keys = db.prepare_cached(&format!(
            "SELECT key_value FROM artist_key
             WHERE key_kind = 'mbid' AND artist_id IN ({PREDECESSORS})
             ORDER BY artist_id <> ?1, id"
        ))?;
        let mut placeholder = false;
        for value in keys.query_map([artist], |row| row.get::<_, String>("key_value"))? {
            let value = value?.to_ascii_lowercase();
            if (self.is_placeholder)(&value) {
                placeholder = true;
            } else if (self.is_mbid)(&value) {
                return Ok(Some(identifier(value)));
            }
        }
        if placeholder {
            return Ok(None);
        }
        let mut ids = BTreeMap::new();
        self.fill_missing(db, Some(artist), &mut ids, BTreeSet::new())?;
        Ok(ids.remove(&artist))
    }

    /// All listed artists, with the same tag precedence as a single read.
    pub(crate) fn all(self, db: &Connection) -> Result<BTreeMap<i64, Identifier>, Error> {
        let mut ids = BTreeMap::new();
        let mut blocked = BTreeSet::new();
        let mut keys = db.prepare_cached(
            "SELECT a.id AS artist, k.key_value FROM artist_key k
             LEFT JOIN entity_successor s ON s.entity_id = k.artist_id
             JOIN artist a ON a.id = coalesce(s.successor_id, k.artist_id)
             WHERE a.listed = 1 AND k.key_kind = 'mbid'
             ORDER BY k.artist_id <> a.id, k.id",
        )?;
        let mut rows = keys.query([])?;
        while let Some(row) = rows.next()? {
            let value = row.get::<_, String>("key_value")?.to_ascii_lowercase();
            let artist = row.get("artist")?;
            if (self.is_placeholder)(&value) {
                blocked.insert(artist);
            } else if (self.is_mbid)(&value) {
                ids.entry(artist).or_insert_with(|| identifier(value));
            }
        }
        self.fill_missing(db, None, &mut ids, blocked)?;
        Ok(ids)
    }

    /// Group the local parts by the matched release. A batch reads the documents
    /// once, even for a shared credit or several copies of one release.
    fn fill_missing(
        self,
        db: &Connection,
        artist: Option<i64>,
        known: &mut BTreeMap<i64, Identifier>,
        mut blocked: BTreeSet<i64>,
    ) -> Result<(), Error> {
        let mut parts = BTreeMap::<String, Vec<(i64, String, bool)>>::new();
        let (filter, matched) = if artist.is_some() {
            (format!("p.artist_id IN ({PREDECESSORS})"), None)
        } else {
            ("a.listed = 1".to_owned(), Some(matches(db)?))
        };
        let mut query = db.prepare_cached(&format!("{PARTS} AND {filter}"))?;
        let mut rows = query.query(rusqlite::params_from_iter(artist))?;
        while let Some(row) = rows.next()? {
            let local = row.get("artist")?;
            if known.contains_key(&local) || blocked.contains(&local) {
                continue;
            }
            let release = row.get("release")?;
            let single;
            let ids = if let Some(all) = &matched {
                all.get(&release)
            } else {
                single = cover_match(db, release, SuggestedCovers(false))?.ids;
                Some(&single)
            };
            if let Some(id) = ids.and_then(|ids| ids.edition.as_ref())
                && id.scheme == RELEASE
            {
                parts.entry(id.value.clone()).or_default().push((
                    local,
                    row.get("name")?,
                    row.get("sole")?,
                ));
            }
        }
        if parts.is_empty() {
            return Ok(());
        }
        let values = serde_json::to_string(&parts.keys().collect::<Vec<_>>())?;
        let mut docs = db.prepare_cached(&format!(
            "{DOCUMENTS} AND value IN (SELECT value FROM json_each(?1))"
        ))?;
        let mut rows = docs.query([values])?;
        let mut candidates = BTreeMap::<i64, BTreeSet<String>>::new();
        while let Some(row) = rows.next()? {
            let value: String = row.get("value")?;
            let artists = (self.read)(&unpacked(row.get("document_zstd")?));
            for (artist, name, sole) in parts.remove(&value).unwrap_or_default() {
                // A compilation and a solo credit cannot identify the same local artist.
                if sole && artists.iter().any(|artist| artist.placeholder) {
                    blocked.insert(artist);
                } else if let Some(id) = candidate(&name, sole, &artists) {
                    candidates.entry(artist).or_default().insert(id.to_owned());
                }
            }
        }
        for (artist, ids) in candidates {
            if ids.len() == 1 && !blocked.contains(&artist) {
                known.extend(ids.into_iter().map(|id| (artist, identifier(id))));
            }
        }
        Ok(())
    }
}

/// The reverse lookup for choices. A listener's MusicBrainz ID can name more
/// than one local artist. Build the index only for a choice that needs it.
pub(crate) struct ArtistIndex {
    reader: ArtistReader,
    rows: Option<BTreeMap<String, BTreeSet<i64>>>,
}

impl ArtistIndex {
    pub(crate) fn new(reader: ArtistReader) -> Self {
        Self { reader, rows: None }
    }

    pub(crate) fn rows(&mut self, db: &Connection, mbid: &str) -> Result<Vec<i64>, Error> {
        if self.rows.is_none() {
            let mut index = BTreeMap::<String, BTreeSet<i64>>::new();
            for (artist, id) in self.reader.all(db)? {
                index.entry(id.value).or_default().insert(artist);
            }
            // A choice by an earlier tag follows a merge even when another tag wins.
            let mut keys = db.prepare_cached(
                "SELECT k.key_value, coalesce(s.successor_id, k.artist_id) AS artist
                 FROM artist_key k LEFT JOIN entity_successor s ON s.entity_id = k.artist_id
                 WHERE k.key_kind = 'mbid'",
            )?;
            let mut rows = keys.query([])?;
            while let Some(row) = rows.next()? {
                let id = row.get::<_, String>("key_value")?.to_ascii_lowercase();
                index.entry(id).or_default().insert(row.get("artist")?);
            }
            self.rows = Some(index);
        }
        let mbid = mbid.to_ascii_lowercase();
        let rows = self.rows.as_ref().and_then(|all| all.get(&mbid));
        Ok(rows.into_iter().flatten().copied().collect())
    }
}
