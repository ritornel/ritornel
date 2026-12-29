//! Pictures from online services, as `library.db` stores them: what each source
//! said when it was asked, the pictures it offered, and which of them shows for an
//! album, an artist or somebody credited. The server asks the sources, and
//! [`Covers`](crate::covers::Covers) has the bytes. See docs/internals/artwork.md.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;

use ritornel_contract::{ArtworkSource, ArtworkSubject, ArtworkTarget};
use ritornel_domain::artwork::{ArtworkRole, KeyKind, OwnArt, Picture, may_show};
use ritornel_domain::identify::Identifier;
use ritornel_store::{InvalidationSet, WriteScope, folder_portrait, small_own_cover};
use rusqlite::{Connection, OptionalExtension, named_params};

use crate::artist_ids::{ArtistIndex, ArtistReader, tagged};
use crate::artwork_decisions::{awaits_offer, has_artist_choice, project_choices};
use crate::covers::{FetchedPicture, HAS_A_FILE, image_id, image_row};
use crate::credit_store::{MatchIds, cover_matches};
use crate::curation_store::release_row;
use crate::identification::public_id;
use crate::library_store::Write;
use crate::list::pages::group_and_release;
use crate::list::{canonical_id, discography};
use crate::match_row::cover_match;
use crate::resolver_task::rows;
use crate::{ArtworkRules, Catalog, Error, Id, WriteRequest};

/// The BLAKE3 hash of a picture's bytes: its `image.content_hash`.
pub(crate) type ContentHash = [u8; 32];

/// The scheme of an artist's MusicBrainz ID.
pub const ARTIST: &str = "musicbrainz:artist";

/// The scheme of an artist's ID at Discogs.
pub const DISCOGS_ARTIST: &str = "discogs:artist";

/// The source that says what an artist is and links to.
pub(crate) const LINKS_FROM: &str = "musicbrainz";

/// Somebody that an album credits, by one ID at a service. They are no part of the
/// library, whether it has an artist of that ID or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PersonId {
    /// Their MusicBrainz ID.
    MusicBrainz(Id),
    /// Their number at Discogs, where nobody else knows them.
    Discogs(u64),
}

impl PersonId {
    /// The ID, as a service has it.
    fn identifier(self) -> Identifier {
        let (scheme, value) = match self {
            Self::MusicBrainz(id) => (ARTIST, id.to_string()),
            Self::Discogs(number) => (DISCOGS_ARTIST, number.to_string()),
        };
        Identifier {
            scheme: scheme.to_owned(),
            value,
        }
    }
}

/// With its scheme, which is what their pictures are stored by.
impl fmt::Display for PersonId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Identifier { scheme, value } = self.identifier();
        write!(f, "{scheme}:{value}")
    }
}

/// What a picture is of, and what it is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ArtworkOf {
    /// The cover of a release.
    Cover(Id),
    /// The portrait of an artist of the library.
    Portrait(Id),
    /// The header of an artist of the library.
    Header(Id),
    /// The portrait of somebody credited.
    Person(PersonId),
}

impl ArtworkOf {
    /// What the picture is for.
    pub fn role(self) -> ArtworkRole {
        match self {
            Self::Cover(_) => ArtworkRole::Cover,
            Self::Portrait(_) => ArtworkRole::Portrait,
            Self::Header(_) => ArtworkRole::Header,
            Self::Person(_) => ArtworkRole::Person,
        }
    }

    /// The release or the artist, unless this is of somebody credited.
    pub fn library_id(self) -> Option<Id> {
        match self {
            Self::Cover(id) | Self::Portrait(id) | Self::Header(id) => Some(id),
            Self::Person(_) => None,
        }
    }

    /// What its rows are stored by: the public ID, or that of somebody credited with
    /// its scheme.
    pub fn key(self) -> String {
        match self {
            Self::Cover(id) | Self::Portrait(id) | Self::Header(id) => id.to_string(),
            Self::Person(person) => person.to_string(),
        }
    }

    /// What a listener chooses a picture for. None is chosen for somebody credited.
    pub fn target(self) -> Option<ArtworkTarget> {
        match self {
            Self::Cover(id) => Some(ArtworkTarget::AlbumCover {
                release_id: id.into(),
            }),
            Self::Portrait(id) => Some(ArtworkTarget::ArtistPortrait {
                artist_id: id.into(),
            }),
            Self::Header(id) => Some(ArtworkTarget::ArtistHeader {
                artist_id: id.into(),
            }),
            Self::Person(_) => None,
        }
    }
}

impl From<ArtworkTarget> for ArtworkOf {
    fn from(target: ArtworkTarget) -> Self {
        match target {
            ArtworkTarget::AlbumCover { release_id } => Self::Cover(release_id.into()),
            ArtworkTarget::ArtistPortrait { artist_id } => Self::Portrait(artist_id.into()),
            ArtworkTarget::ArtistHeader { artist_id } => Self::Header(artist_id.into()),
        }
    }
}

/// The same by its row, which is the one that it became part of where it did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SubjectRow {
    pub(crate) role: ArtworkRole,
    pub(crate) id: i64,
}

impl SubjectRow {
    /// The cover of the release of this row.
    pub(crate) fn cover(release: i64) -> Self {
        Self {
            role: ArtworkRole::Cover,
            id: release,
        }
    }

    /// Somebody credited has none.
    pub(crate) fn find(connection: &Connection, of: ArtworkOf) -> Result<Self, Error> {
        let no_such = || Error::NotFound("no such artist");
        let id = of.library_id().ok_or_else(no_such)?;
        let id = if of.role() == ArtworkRole::Cover {
            release_row(connection, id)?
        } else {
            canonical_id(connection, "artist", id)?.ok_or_else(no_such)?
        };
        Ok(Self {
            role: of.role(),
            id,
        })
    }

    /// What `artwork.offers` is asked about, if the library has it.
    pub(crate) fn asked(
        connection: &Connection,
        subject: ArtworkSubject,
    ) -> Result<Option<Self>, Error> {
        let (role, artist) = match subject {
            ArtworkSubject::AlbumCover { album } => {
                let found = group_and_release(connection, album)?;
                return Ok(found.map(|(_, release)| Self::cover(release)));
            }
            ArtworkSubject::ArtistPortrait { artist_id } => (ArtworkRole::Portrait, artist_id),
            ArtworkSubject::ArtistHeader { artist_id } => (ArtworkRole::Header, artist_id),
        };
        let found = canonical_id(connection, "artist", artist.into())?;
        Ok(found.map(|id| Self { role, id }))
    }

    /// What it is, by its public ID.
    pub(crate) fn of(self, connection: &Connection) -> Result<ArtworkOf, Error> {
        let id = public_id(connection, self.id)?;
        match self.role {
            ArtworkRole::Cover => Ok(ArtworkOf::Cover(id)),
            ArtworkRole::Portrait => Ok(ArtworkOf::Portrait(id)),
            ArtworkRole::Header => Ok(ArtworkOf::Header(id)),
            ArtworkRole::Person => Err(Error::Corrupt("somebody credited has a row")),
        }
    }

    /// The picture that it has of its own: the art of an album's files, or the
    /// portrait of an artist in a picture folder. Nothing has a header of its own.
    pub(crate) fn own_image(self, connection: &Connection) -> Result<Option<i64>, Error> {
        let sql = match self.role {
            ArtworkRole::Cover => "SELECT display_image_id AS image FROM release WHERE id = ?1",
            ArtworkRole::Portrait => concat!("SELECT ", folder_portrait!("?1"), " AS image"),
            ArtworkRole::Header | ArtworkRole::Person => return Ok(None),
        };
        let own = connection
            .prepare_cached(sql)?
            .query_row([self.id], |row| row.get("image"))
            .optional()?;
        Ok(own.flatten())
    }

    /// What that says of whether another is looked for.
    pub(crate) fn own_art(self, connection: &Connection) -> Result<OwnArt, Error> {
        let Some(own) = self.own_image(connection)? else {
            return Ok(OwnArt::None);
        };
        if self.role != ArtworkRole::Cover {
            return Ok(OwnArt::Usable);
        }
        let size: (Option<u32>, Option<u32>) = connection
            .prepare_cached("SELECT width, height FROM image WHERE id = ?1")?
            .query_row([own], |row| Ok((row.get("width")?, row.get("height")?)))?;
        Ok(OwnArt::of_cover(size.0.zip(size.1)))
    }
}

/// What is known of the portraits of people credited on an album.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PersonPortraits {
    /// Portraits to display, each with where it comes from.
    pub shown: BTreeMap<PersonId, (Id, ArtworkSource)>,
    /// Portraits borrowed from a library artist or another verified credit.
    pub reused: BTreeSet<PersonId>,
    /// People who must not show a portrait and must not be looked up: either a
    /// library artist whose portrait was explicitly hidden (`override_own = 1`
    /// with no image) or a subject whose verified MusicBrainz kind forbids one.
    pub suppressed: BTreeSet<PersonId>,
}

/// What the rows about the pictures of a subject have for it.
struct Stored {
    role: &'static str,
    /// Its public ID, or that of somebody credited with its scheme.
    key: String,
    /// The row of what the library has.
    entity: Option<i64>,
}

impl Stored {
    fn find(connection: &Connection, of: ArtworkOf) -> Result<Self, Error> {
        if of.library_id().is_some() {
            return Self::of_row(connection, SubjectRow::find(connection, of)?);
        }
        Ok(Self {
            role: of.role().name(),
            key: of.key(),
            entity: None,
        })
    }

    fn of_row(connection: &Connection, subject: SubjectRow) -> Result<Self, Error> {
        Ok(Self {
            role: subject.role.name(),
            key: public_id(connection, subject.id)?.to_string(),
            entity: Some(subject.id),
        })
    }
}

/// What a source was asked by.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AskedBy {
    /// The key of the source.
    pub source: String,
    /// What kind of key it was asked by.
    pub kind: KeyKind,
    /// The key itself: an ID, a barcode or names.
    pub value: String,
}

/// What a source said when it was asked for pictures of something.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtworkAnswer {
    /// What they are of, as it was when the source was asked. Where the key
    /// [comes from its match](KeyKind::depends_on_match), the answer counts only while
    /// that is in force.
    pub of: SubjectState,
    /// What the source was asked by.
    pub by: AskedBy,
    /// Whether the key names a release that is all cassettes.
    pub cassette_only: bool,
    /// The pictures that it has, in its own order. None is an answer.
    pub offers: Vec<ArtworkOffer>,
}

/// A picture that a source has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtworkOffer {
    /// The source's own name for this one picture.
    pub reference: String,
    /// Where it is downloaded from, if that is known.
    pub address: Option<String>,
    /// Stored dimensions after cropping, or the offer dimensions while pending.
    pub size: Option<(u32, u32)>,
    /// The line to show with it, where the source asks for one, and the page that
    /// it links to, if it has one. Neither is empty.
    pub credit: Option<(String, Option<String>)>,
}

/// Which offer is meant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferId {
    /// What it is of.
    pub of: ArtworkOf,
    /// What the source was asked by.
    pub by: AskedBy,
    /// The source's own name for the picture.
    pub reference: String,
}

/// An album or an artist, as far as its pictures are looked for by it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubjectState {
    /// What it is, and what the pictures are for.
    pub of: ArtworkOf,
    /// What it is known by.
    pub known_by: KnownBy,
    /// The picture of its own that it has, which a listener put there.
    pub own_art: OwnArt,
}

/// What an album or an artist is known by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KnownBy {
    /// An album.
    Album {
        /// Its artist, as the library shows it. May be empty.
        artist: String,
        /// Its title, as the library shows it. May be empty.
        title: String,
        /// Its match in force. It has no ID where there is none.
        matched: CoverMatch,
    },
    /// An artist, by their MusicBrainz ID if they have one, or somebody credited, by
    /// the ID that they are kept by. They are never looked for by name.
    Artist(Option<Identifier>),
}

/// The match that the covers of an album are looked for by.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CoverMatch {
    /// What it is matched to. There is no ID where it is not.
    pub ids: MatchIds,
    /// Whether that is only a suggestion, which counts here where the settings say so. Only
    /// the sources that [take those](ritornel_domain::artwork::takes_suggestion) are asked by
    /// one, and whatever they have may be of another edition.
    pub is_suggested: bool,
}

impl SubjectState {
    /// Whether it is an album that has no more than a suggested match.
    pub fn is_suggested(&self) -> bool {
        matches!(&self.known_by, KnownBy::Album { matched, .. } if matched.is_suggested)
    }

    /// Whether what is found of it by such a key may be of another edition.
    pub fn is_edition_unsure(&self, by: KeyKind) -> bool {
        by.is_edition_unsure() || self.is_suggested()
    }

    /// The ID at a service that it goes by: what an album is matched to, or that of an
    /// artist or of somebody credited.
    pub fn matched(&self) -> Option<&Identifier> {
        match &self.known_by {
            KnownBy::Album { matched, .. } => matched.ids.to(),
            KnownBy::Artist(id) => id.as_ref(),
        }
    }
}

/// What MusicBrainz said of an artist, as `ritornel-engine` stores it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredLinks {
    /// It, in the stored form.
    pub body: String,
    /// When, in Unix milliseconds.
    pub asked_at_ms: i64,
}

/// An answer, as it is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredAnswer {
    /// What the source was asked by.
    pub by: AskedBy,
    /// When, in Unix milliseconds.
    pub asked_at_ms: i64,
    /// The pictures that it has, in its own order.
    pub offers: Vec<StoredOffer>,
}

/// An offer, as it is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredOffer {
    /// What the source said.
    pub offer: ArtworkOffer,
    /// How far its download is.
    pub picture: Picture,
    /// The ID of the picture, once it is stored.
    pub image: Option<Id>,
}

/// The downloaded picture that shows for something.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShownPicture {
    /// The key of its source.
    pub source: String,
    /// The source's own name for it, which it keeps where the source has a larger copy.
    pub reference: String,
    /// Its ID.
    pub image: Id,
    /// Whether it is said that it may be of another edition.
    pub edition_unsure: bool,
}

impl ShownPicture {
    /// Whether it is the stored picture of this offer of `source`.
    pub fn is_of(&self, source: &str, of: &StoredOffer) -> bool {
        self.source == source
            && self.reference == of.offer.reference
            && of.image == Some(self.image)
    }
}

/// An album or an artist, and all that is stored of its pictures for one role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtworkRecord {
    /// What it is.
    pub of: SubjectState,
    /// All IDs that it goes by: its match, or those in the tags of the artist and of
    /// whoever was joined to them.
    pub ids: BTreeSet<Identifier>,
    /// What sources said about it.
    pub answers: Vec<StoredAnswer>,
    /// The downloaded picture that shows.
    pub shown: Option<ShownPicture>,
    /// Whether a listener said what shows.
    pub is_chosen: bool,
    /// What MusicBrainz said of the artist, if it was asked.
    pub links: Option<StoredLinks>,
}

/// How an offer's status is stored. [`Picture::NotNow`] is not: it is how a run of
/// the server has it.
const STATUSES: [(&str, Picture); 3] = [
    ("pending", Picture::Pending),
    ("stored", Picture::Stored),
    ("dropped", Picture::Dropped),
];

/// What the picture of a listener's pick is stored by, in place of the name of a
/// [`KeyKind`]. The cache or a file has it, whether a source still offers it or not. No
/// other read of the offers has it, so it is no tile and no cover to fall back on.
pub(crate) const PICKED: &str = "picked";

/// What `artwork_display` has for the source and the reference of a picture where a listener
/// said that a subject's own is to show. No source has this key.
pub(crate) const OWN: &str = "own";

/// The offers of a subject that wait for the same download as the one of row `?1`: a
/// service may tell of one picture by several keys. One without an address waits for
/// none, and as NULL equals nothing it is not among them.
const SAME_PICTURE: &str = "status = 'pending'
    AND (subject_kind, subject_key, source, reference, address) IN (
      SELECT subject_kind, subject_key, source, reference, address
      FROM artwork_offer WHERE rowid = ?1)";

/// The release of this row, with its match.
///
/// This and [`record_with_links`] run for each of thousands. Their joins are by `+?`, as
/// SQLite would compile one by a plain `?` again each time it comes from the cache.
fn album(
    connection: &Connection,
    release: i64,
    matched: CoverMatch,
) -> Result<SubjectState, Error> {
    let own_art = SubjectRow::cover(release).own_art(connection)?;
    let album = connection
        .prepare_cached(
            "SELECT r.public_uuid, coalesce(c.display_text, '') AS artist,
                    coalesce(r.display_title, '') AS title
             FROM release r LEFT JOIN artist_credit c ON c.id = r.display_artist_credit_id
             WHERE r.id = +?1",
        )?
        .query_row([release], |row| {
            Ok(SubjectState {
                of: ArtworkOf::Cover(Id::from_bytes(row.get("public_uuid")?)),
                known_by: KnownBy::Album {
                    artist: row.get("artist")?,
                    title: row.get("title")?,
                    matched,
                },
                own_art,
            })
        })?;
    Ok(album)
}

/// What the subject of this row is now.
pub(crate) fn state_now(
    connection: &Connection,
    subject: SubjectRow,
    rules: ArtworkRules,
) -> Result<SubjectState, Error> {
    if subject.role == ArtworkRole::Cover {
        let matched = cover_match(connection, subject.id, rules.suggested)?;
        return album(connection, subject.id, matched);
    }
    Ok(SubjectState {
        of: subject.of(connection)?,
        known_by: KnownBy::Artist(rules.artists.artist_mbid(connection, subject.id)?),
        own_art: subject.own_art(connection)?,
    })
}

/// The same by what it is. Somebody credited is only what their ID says.
fn state_of(
    connection: &Connection,
    of: ArtworkOf,
    rules: ArtworkRules,
) -> Result<SubjectState, Error> {
    let ArtworkOf::Person(person) = of else {
        let subject = SubjectRow::find(connection, of)?;
        return state_now(connection, subject, rules);
    };
    Ok(SubjectState {
        of,
        known_by: KnownBy::Artist(Some(person.identifier())),
        own_art: OwnArt::None,
    })
}

/// Whether a subject still is all that it was when a source was asked for pictures of
/// it, or a picture was asked for: it has got no picture of its own since that changes
/// what is looked for, and it has the same names and match. What a listener chose
/// meanwhile changes none of that.
fn is_still(
    connection: &Connection,
    state: &SubjectState,
    rules: ArtworkRules,
) -> Result<bool, Error> {
    match state_of(connection, state.of, rules) {
        Ok(now) => Ok(now == *state),
        Err(Error::NotFound(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// All that is stored of the pictures of this subject, as it is now.
pub(crate) fn record(connection: &Connection, of: SubjectState) -> Result<ArtworkRecord, Error> {
    let links = match &of.known_by {
        KnownBy::Artist(Some(id)) => links(connection, id)?,
        KnownBy::Album { .. } | KnownBy::Artist(None) => None,
    };
    record_with_links(connection, of, links)
}

fn ids_of(connection: &Connection, of: &SubjectState) -> Result<BTreeSet<Identifier>, Error> {
    let mut ids: BTreeSet<Identifier> = match &of.known_by {
        KnownBy::Album { matched, .. } => {
            let MatchIds { edition, album } = &matched.ids;
            edition.iter().chain(album).cloned().collect()
        }
        KnownBy::Artist(id) => id.iter().cloned().collect(),
    };
    if let ArtworkOf::Portrait(artist) | ArtworkOf::Header(artist) = of.of {
        ids.extend(tagged(connection, artist)?);
    }
    Ok(ids)
}

fn record_with_links(
    connection: &Connection,
    of: SubjectState,
    links: Option<StoredLinks>,
) -> Result<ArtworkRecord, Error> {
    let stored_by = (of.of.role().name(), of.of.key());
    let mut answers: Vec<StoredAnswer> = Vec::new();
    let mut stored = connection.prepare_cached(
        "SELECT l.source, l.key_kind, l.lookup_key, l.asked_at_ms, o.reference, o.address,
                coalesce(p.width, o.width) AS width,
                coalesce(p.height, o.height) AS height,
                o.credit_line, o.credit_url, o.status, p.public_uuid
         FROM artwork_lookup l
         LEFT JOIN artwork_offer o USING (subject_kind, subject_key, source, key_kind, lookup_key)
         LEFT JOIN image p ON p.id = o.image_id
         WHERE l.subject_kind = +?1 AND l.subject_key = +?2
         ORDER BY l.source, l.key_kind, l.lookup_key, o.source_order",
    )?;
    let mut stored = stored.query((stored_by.0, &stored_by.1))?;
    while let Some(row) = stored.next()? {
        let kind: String = row.get("key_kind")?;
        // A pick's, or one of a later version, which asks by what this one does not.
        let Some(kind) = KeyKind::from_name(&kind) else {
            continue;
        };
        let by = AskedBy {
            source: row.get("source")?,
            kind,
            value: row.get("lookup_key")?,
        };
        if answers.last().is_none_or(|last| last.by != by) {
            answers.push(StoredAnswer {
                by,
                asked_at_ms: row.get("asked_at_ms")?,
                offers: Vec::new(),
            });
        }
        let Some(reference) = row.get("reference")? else {
            continue;
        };
        let size: (Option<u32>, Option<u32>) = (row.get("width")?, row.get("height")?);
        let line: Option<String> = row.get("credit_line")?;
        let url = row.get("credit_url")?;
        let offer = ArtworkOffer {
            reference,
            address: row.get("address")?,
            size: size.0.zip(size.1),
            credit: line.map(|line| (line, url)),
        };
        let status: String = row.get("status")?;
        let status = STATUSES.iter().find(|(name, _)| *name == status);
        let (_, picture) = status.ok_or(Error::Corrupt("the status of a picture's offer"))?;
        let picture = match picture {
            // There is nowhere to download it from.
            Picture::Pending if offer.address.is_none() => Picture::Dropped,
            picture => *picture,
        };
        if let Some(answer) = answers.last_mut() {
            answer.offers.push(StoredOffer {
                offer,
                picture,
                image: row.get::<_, Option<_>>("public_uuid")?.map(Id::from_bytes),
            });
        }
    }
    let display = connection
        .prepare_cached(
            "SELECT d.override_own, d.source, d.reference, d.edition_unsure, p.public_uuid
             FROM artwork_display d LEFT JOIN image p ON p.id = d.image_id AND d.source <> ?3
             WHERE d.subject_kind = +?1 AND d.subject_key = +?2",
        )?
        .query_row((stored_by.0, stored_by.1, OWN), |row| {
            let shown = match row.get::<_, Option<_>>("public_uuid")? {
                None => None,
                Some(image) => Some(ShownPicture {
                    source: row.get("source")?,
                    reference: row.get("reference")?,
                    image: Id::from_bytes(image),
                    edition_unsure: row.get("edition_unsure")?,
                }),
            };
            Ok((row.get("override_own")?, shown))
        })
        .optional()?;
    let (is_chosen, shown) = display.unwrap_or_default();
    Ok(ArtworkRecord {
        ids: ids_of(connection, &of)?,
        links,
        of,
        answers,
        shown,
        is_chosen,
    })
}

/// A match supplies the album's cover and may identify its album artists.
pub(crate) fn settle_release(
    write: &Write<'_>,
    release: i64,
    rules: ArtworkRules,
) -> Result<(), Error> {
    settle(write, SubjectRow::cover(release), rules)?;
    settle_artists(write, [release], rules)
}

/// Recheck both roles in the transaction that changed a match or its credits.
/// Without a display or a listener choice there is nothing to write.
pub(crate) fn settle_artists(
    write: &Write<'_>,
    releases: impl IntoIterator<Item = i64>,
    rules: ArtworkRules,
) -> Result<(), Error> {
    let db = write.connection();
    let mut parts = db.prepare_cached(
        "SELECT coalesce(s.successor_id, p.artist_id) AS artist
         FROM release r JOIN artist_credit_name p ON p.artist_credit_id = r.display_artist_credit_id
         LEFT JOIN entity_successor s ON s.entity_id = p.artist_id
         WHERE r.id = ?1",
    )?;
    let mut artists = BTreeSet::new();
    for release in releases {
        for id in parts.query_map([release], |row| row.get::<_, i64>("artist"))? {
            artists.insert(id?);
        }
    }
    if artists.is_empty() {
        return Ok(());
    }
    let mut displayed = db.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM artwork_display
         WHERE entity_id = ?1 AND override_own = 0 AND subject_kind = ?2) AS shown",
    )?;
    for id in artists {
        for role in [ArtworkRole::Portrait, ArtworkRole::Header] {
            if displayed.query_row((id, role.name()), |row| row.get("shown"))? {
                settle(write, SubjectRow { role, id }, rules)?;
            }
        }
    }
    if has_artist_choice(db)? {
        project_choices(write, rules.artists)?;
    }
    Ok(())
}

/// Clears what shows for a subject where no source offers it any more, and
/// else says of it what those that do say. An offer that was found by a match
/// counts only while that match is in force, and may be another edition's while that is
/// only suggested. What a listener picked is left as it is. Nothing takes the place of a
/// cover here: [`ArtworkPolicy`](ritornel_domain::artwork::ArtworkPolicy) picks the next
/// one, and [`Covers`](crate::covers::Covers) knows whether its bytes are held.
pub(crate) fn settle(
    write: &Write<'_>,
    subject: SubjectRow,
    rules: ArtworkRules,
) -> Result<(), Error> {
    let connection = write.connection();
    let goes_by = if subject.role == ArtworkRole::Cover {
        cover_match(connection, subject.id, rules.suggested)?
    } else {
        let id = rules.artists.artist_mbid(connection, subject.id)?;
        id.map(by_id).unwrap_or_default()
    };
    let of = Stored::of_row(connection, subject)?;
    settle_by(write, &of, goes_by)
}

/// Whoever goes by one ID, in the form of a match.
fn by_id(id: Identifier) -> CoverMatch {
    CoverMatch {
        ids: MatchIds {
            edition: Some(id),
            album: None,
        },
        is_suggested: false,
    }
}

/// Which invalidation domain a display change for `subject_kind` belongs to.
fn display_invalidation(subject_kind: &str) -> InvalidationSet {
    if subject_kind == ArtworkRole::Person.name() {
        InvalidationSet::CREDITS
    } else {
        InvalidationSet::ARTWORK
    }
}

/// The same for what goes by these IDs now.
fn settle_by(
    write: &Write<'_>,
    of: &Stored,
    CoverMatch { ids, is_suggested }: CoverMatch,
) -> Result<(), Error> {
    let connection = write.connection();
    let (edition_scheme, edition) = ids.edition.map(|id| (id.scheme, id.value)).unzip();
    let (album_scheme, album) = ids.album.map(|id| (id.scheme, id.value)).unzip();
    let by_match = "(l.match_scheme, l.match_value) IN (
             VALUES (:edition_scheme, :edition), (:album_scheme, :album))";
    let [by_release, by_group] = [KeyKind::Release, KeyKind::ReleaseGroup].map(KeyKind::name);
    // What was found by the release was stored for a match that may have been suggested then
    // and is accepted now, or the other way round. All else says the same of both.
    connection.execute(
        &format!(
            "UPDATE artwork_offer AS o SET edition_unsure = :suggested, rev = :rev
             FROM artwork_lookup l
             WHERE o.subject_kind = :kind AND o.subject_key = :key
               AND o.key_kind = '{by_release}' AND o.edition_unsure <> :suggested
               AND (l.subject_kind, l.subject_key, l.source, l.key_kind, l.lookup_key)
                 = (o.subject_kind, o.subject_key, o.source, o.key_kind, o.lookup_key)
               AND {by_match}"
        ),
        named_params! {
            ":kind": of.role, ":key": of.key, ":suggested": is_suggested,
            ":edition_scheme": edition_scheme, ":edition": edition,
            ":album_scheme": album_scheme, ":album": album, ":rev": write.rev(),
        },
    )?;
    let offers = format!(
        "FROM artwork_offer o
         JOIN artwork_lookup l USING (subject_kind, subject_key, source, key_kind, lookup_key)
         WHERE o.subject_kind = d.subject_kind AND o.subject_key = d.subject_key
           AND o.key_kind <> '{PICKED}'
           AND (o.image_id, o.source, o.reference) = (d.image_id, d.source, d.reference)
           AND (l.match_scheme IS NULL OR ({by_match}
             AND (NOT :suggested OR o.key_kind IN ('{by_release}', '{by_group}'))))"
    );
    let said = format!("(SELECT min(o.edition_unsure), o.credit_line, o.credit_url {offers})");
    let shows = "d.subject_kind = :kind AND d.subject_key = :key
           AND d.image_id IS NOT NULL AND d.override_own = 0";
    let cleared = connection.execute(
        &format!(
            "DELETE FROM artwork_display AS d
             WHERE {shows} AND NOT EXISTS (SELECT 1 {offers})"
        ),
        named_params! {
            ":kind": of.role, ":key": of.key, ":suggested": is_suggested,
            ":edition_scheme": edition_scheme, ":edition": edition,
            ":album_scheme": album_scheme, ":album": album,
        },
    )?;
    let updated = connection.execute(
        &format!(
            "UPDATE artwork_display AS d
             SET (edition_unsure, credit_line, credit_url) = {said}, rev = :rev
             WHERE {shows} AND (edition_unsure, credit_line, credit_url) IS NOT {said}"
        ),
        named_params! {
            ":kind": of.role, ":key": of.key, ":suggested": is_suggested,
            ":edition_scheme": edition_scheme, ":edition": edition,
            ":album_scheme": album_scheme, ":album": album, ":rev": write.rev(),
        },
    )?;
    if cleared + updated > 0 {
        write.touch(display_invalidation(of.role));
    }
    Ok(())
}

/// Clears the covers that show by themselves for albums that have got a small one of their
/// own since, which gives way to none that is [small too or misshapen](may_show). Says
/// whether there were any.
pub(crate) fn clear_unfit_over_own(connection: &Connection) -> Result<bool, Error> {
    let mut unfit: Vec<(i64, Option<_>, Option<_>)> = rows(
        connection,
        concat!(
            "SELECT d.entity_id, p.width, p.height
             FROM artwork_display d
             JOIN release r ON r.id = d.entity_id JOIN image p ON p.id = d.image_id
             WHERE d.subject_kind = 'album_cover' AND d.override_own = 0 AND ",
            small_own_cover!("r")
        ),
        |row| Ok((row.get("entity_id")?, row.get("width")?, row.get("height")?)),
    )?;
    unfit.retain(|(_, width, height)| {
        !may_show(ArtworkRole::Cover, width.zip(*height), OwnArt::Small)
    });
    for (release, ..) in &unfit {
        connection.execute(
            "DELETE FROM artwork_display WHERE subject_kind = 'album_cover' AND entity_id = ?1",
            [release],
        )?;
    }
    Ok(!unfit.is_empty())
}

/// Deletes the pictures of these rows that nothing in the library has any more.
pub(crate) fn prune(connection: &Connection, images: &BTreeSet<i64>) -> Result<(), Error> {
    let mut unused = connection.prepare_cached(
        "DELETE FROM image AS p
         WHERE p.id = ?1
           AND NOT EXISTS (SELECT 1 FROM artwork_offer WHERE image_id = p.id)
           AND NOT EXISTS (SELECT 1 FROM artwork_display WHERE image_id = p.id)
           AND NOT EXISTS (SELECT 1 FROM revision_image WHERE image_id = p.id)
           AND NOT EXISTS (SELECT 1 FROM artist_image WHERE image_id = p.id)
           AND NOT EXISTS (SELECT 1 FROM release WHERE display_image_id = p.id)",
    )?;
    for image in images {
        unused.execute([image])?;
    }
    Ok(())
}

/// Takes away what was found by a match of a release that is refused now, by the
/// IDs of that release at the service and of its album. What was found by the
/// release's names stays.
pub(crate) fn forget_found_by<'a>(
    write: &Write<'_>,
    release: i64,
    refused: impl Iterator<Item = &'a Identifier>,
    rules: ArtworkRules,
) -> Result<(), Error> {
    let connection = write.connection();
    let mut images = BTreeSet::new();
    for id in refused {
        let of = (release, &id.scheme, &id.value);
        let mut stored = connection.prepare_cached(
            "SELECT o.image_id FROM artwork_lookup l
             JOIN artwork_offer o USING (subject_kind, subject_key, source, key_kind, lookup_key)
             WHERE l.entity_id = ?1 AND l.match_scheme = ?2 AND l.match_value = ?3
               AND o.image_id IS NOT NULL",
        )?;
        for image in stored.query_map(of, |row| row.get::<_, i64>("image_id"))? {
            images.insert(image?);
        }
        // Its offers go with it.
        connection.execute(
            "DELETE FROM artwork_lookup
             WHERE entity_id = ?1 AND match_scheme = ?2 AND match_value = ?3",
            of,
        )?;
    }
    settle_release(write, release, rules)?;
    prune(connection, &images)?;
    Ok(())
}

/// The row of an offer in this state.
pub(crate) fn offer_row(
    connection: &Connection,
    of: &OfferId,
    status: &str,
) -> Result<Option<i64>, Error> {
    let subject = Stored::find(connection, of.of)?;
    let row = connection
        .prepare_cached(
            "SELECT rowid AS row FROM artwork_offer
             WHERE subject_kind = ?1 AND subject_key = ?2 AND source = ?3
               AND key_kind = ?4 AND lookup_key = ?5 AND reference = ?6 AND status = ?7",
        )?
        .query_row(
            (
                subject.role,
                subject.key,
                &of.by.source,
                of.by.kind.name(),
                &of.by.value,
                &of.reference,
                status,
            ),
            |row| row.get("row"),
        )
        .optional()?;
    Ok(row)
}

/// The row of an offer that waits for its picture, while its subject is what it was
/// when the picture was asked for.
fn waiting_row(
    connection: &Connection,
    (state, rules): (&SubjectState, ArtworkRules),
    of: &OfferId,
) -> Result<Option<i64>, Error> {
    if !is_still(connection, state, rules)? {
        return Ok(None);
    }
    offer_row(connection, of, "pending")
}

/// Whether the picture of the stored offer of this row [may show](may_show) by itself, by
/// what its subject has of its own now.
fn may_show_now(connection: &Connection, offer: i64) -> Result<bool, Error> {
    let (kind, entity, width, height) = connection
        .prepare_cached(
            "SELECT o.subject_kind, o.entity_id, p.width, p.height
             FROM artwork_offer o JOIN image p ON p.id = o.image_id
             WHERE o.rowid = ?1",
        )?
        .query_row([offer], |row| {
            Ok((
                row.get::<_, String>("subject_kind")?,
                row.get::<_, Option<i64>>("entity_id")?,
                row.get::<_, Option<u32>>("width")?,
                row.get("height")?,
            ))
        })?;
    let role = ArtworkRole::from_name(&kind).ok_or(Error::Corrupt("artwork role"))?;
    let own = match (role, entity) {
        (ArtworkRole::Cover, Some(id)) => SubjectRow::cover(id).own_art(connection)?,
        _ => OwnArt::None,
    };
    Ok(may_show(role, width.zip(height), own))
}

/// Has the stored offer of this row show for its subject, unless a listener said
/// what does or it may not without one. Says whether that changed anything.
pub(crate) fn show(write: &Write<'_>, offer: i64) -> Result<bool, Error> {
    if !may_show_now(write.connection(), offer)? {
        return Ok(false);
    }
    let kind: Option<String> = write
        .connection()
        .query_row(
            "INSERT INTO artwork_display
               (subject_kind, subject_key, entity_id, image_id, source, reference,
                edition_unsure, credit_line, credit_url, shown_at_ms, rev)
             SELECT subject_kind, subject_key, entity_id, image_id, source, reference,
                    edition_unsure, credit_line, credit_url, ?2, ?3
             FROM artwork_offer WHERE rowid = ?1
             ON CONFLICT (subject_kind, subject_key) DO UPDATE SET
               image_id = excluded.image_id, source = excluded.source,
               reference = excluded.reference, edition_unsure = excluded.edition_unsure,
               credit_line = excluded.credit_line, credit_url = excluded.credit_url,
               shown_at_ms = excluded.shown_at_ms, rev = excluded.rev
             WHERE override_own = 0
               AND (image_id, source, reference, edition_unsure, credit_line, credit_url)
                 IS NOT (excluded.image_id, excluded.source, excluded.reference,
                         excluded.edition_unsure, excluded.credit_line, excluded.credit_url)
             RETURNING subject_kind",
            (offer, write.now_ms(), write.rev()),
            |row| row.get("subject_kind"),
        )
        .optional()?;
    let Some(kind) = kind else {
        return Ok(false);
    };
    write.touch(display_invalidation(&kind));
    Ok(true)
}

/// Writes an answer in place of the one that this key had. An offer that is in both
/// keeps its picture and its size, unless its address is another: then it waits for
/// that one.
fn write_answer(write: &Write<'_>, answer: &ArtworkAnswer) -> Result<(), Error> {
    let (connection, rev, now) = (write.connection(), write.rev(), write.now_ms());
    let of = Stored::find(connection, answer.of.of)?;
    let (role, subject) = (of.role, &of.key);
    let by = &answer.by;
    let kind = by.kind.name();
    // By the release where there is one, also for what its album found: a refusal
    // always names that, and may not know of the album.
    let matched = answer.of.matched();
    let matched = matched.filter(|_| by.kind.depends_on_match());
    let (scheme, value) = matched.map(|of| (&of.scheme, &of.value)).unzip();
    let outcome = if answer.offers.is_empty() {
        "not_there"
    } else {
        "there"
    };
    connection.execute(
        "INSERT INTO artwork_lookup
           (subject_kind, subject_key, entity_id, source, key_kind, lookup_key, outcome,
            match_scheme, match_value, asked_at_ms, rev)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT (subject_kind, subject_key, source, key_kind, lookup_key) DO UPDATE SET
           outcome = excluded.outcome, match_scheme = excluded.match_scheme,
           match_value = excluded.match_value, asked_at_ms = excluded.asked_at_ms,
           rev = excluded.rev",
        (
            role, subject, of.entity, &by.source, kind, &by.value, outcome, scheme, value, now, rev,
        ),
    )?;
    let asked_by = (role, subject, &by.source, kind, &by.value);
    let images: BTreeSet<i64> = connection
        .prepare_cached(
            "SELECT image_id FROM artwork_offer
             WHERE (subject_kind, subject_key, source, key_kind, lookup_key) = (?1, ?2, ?3, ?4, ?5)
               AND image_id IS NOT NULL",
        )?
        .query_map(asked_by, |row| row.get("image_id"))?
        .collect::<Result<_, _>>()?;
    let mut offered = connection.prepare_cached(
        "INSERT INTO artwork_offer
           (subject_kind, subject_key, entity_id, source, key_kind, lookup_key, reference,
            source_order, address, width, height, credit_line, credit_url, edition_unsure,
            cassette_only, status, updated_at_ms, rev)
         VALUES (:role, :subject, :entity, :source, :kind, :key, :reference, :order,
                 :address, :width, :height, :line, :url, :unsure, :cassette, 'pending', :now, :rev)
         ON CONFLICT (subject_kind, subject_key, source, key_kind, lookup_key, reference)
         DO UPDATE SET
           status = CASE WHEN address IS excluded.address THEN status ELSE 'pending' END,
           image_id = CASE WHEN address IS excluded.address THEN image_id END,
           source_order = excluded.source_order, address = excluded.address,
           width = CASE WHEN address IS excluded.address
             THEN coalesce(excluded.width, width) ELSE excluded.width END,
           height = CASE WHEN address IS excluded.address
             THEN coalesce(excluded.height, height) ELSE excluded.height END,
           credit_line = excluded.credit_line, credit_url = excluded.credit_url,
           edition_unsure = excluded.edition_unsure,
           cassette_only = excluded.cassette_only, updated_at_ms = excluded.updated_at_ms,
           rev = excluded.rev",
    )?;
    for (order, offer) in (0_i64..).zip(&answer.offers) {
        let (width, height) = offer.size.unzip();
        let (line, url) = offer.credit.clone().unzip();
        offered.execute(named_params! {
            ":role": role, ":subject": subject, ":entity": of.entity, ":source": by.source,
            ":kind": kind,
            ":key": by.value, ":reference": offer.reference, ":order": order,
            ":address": offer.address, ":width": width, ":height": height, ":line": line,
            ":url": url, ":unsure": answer.of.is_edition_unsure(by.kind),
            ":cassette": answer.cassette_only, ":now": now, ":rev": rev,
        })?;
    }
    // What another key found already is not downloaded again. The picture that an artist
    // has by a pick may be none to show without it.
    connection.execute(
        "UPDATE artwork_offer AS o SET (status, image_id, width, height)
           = (s.status, s.image_id, coalesce(s.width, o.width), coalesce(s.height, o.height))
         FROM artwork_offer s
         WHERE (o.subject_kind, o.subject_key, o.source, o.key_kind, o.lookup_key)
             = (?1, ?2, ?3, ?4, ?5)
           AND o.status = 'pending' AND s.status <> 'pending'
           AND (s.key_kind <> ?6 OR s.subject_kind = 'album_cover')
           AND (s.subject_kind, s.subject_key, s.source, s.reference)
             = (o.subject_kind, o.subject_key, o.source, o.reference)
           AND s.address IS o.address",
        (role, subject, &by.source, kind, &by.value, PICKED),
    )?;
    let references: Vec<_> = answer.offers.iter().map(|offer| &offer.reference).collect();
    let references = serde_json::to_string(&references)?;
    connection.execute(
        "DELETE FROM artwork_offer
         WHERE subject_kind = ?1 AND subject_key = ?2 AND source = ?3
           AND key_kind = ?4 AND lookup_key = ?5
           AND reference NOT IN (SELECT value FROM json_each(?6))",
        (role, subject, &by.source, kind, &by.value, &references),
    )?;
    let goes_by = match &answer.of.known_by {
        KnownBy::Album { matched, .. } => matched.clone(),
        KnownBy::Artist(id) => id.clone().map(by_id).unwrap_or_default(),
    };
    settle_by(write, &of, goes_by)?;
    prune(connection, &images)?;
    Ok(())
}

/// The links of one or many artists, once per distinct ID.
pub(crate) fn artist_links(
    connection: &Connection,
    scheme: &str,
    ids: &[&str],
) -> Result<BTreeMap<String, StoredLinks>, Error> {
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut stored = connection.prepare_cached(
        "SELECT value, CAST(zstd_decompress(document_zstd) AS TEXT) AS body, fetched_at_ms
         FROM credit_document WHERE source = ?1 AND scheme = ?2 AND outcome = 'found'
           AND value IN (SELECT value FROM json_each(?3))",
    )?;
    let rows = stored.query_map((LINKS_FROM, scheme, serde_json::to_string(ids)?), |row| {
        let links = StoredLinks {
            body: row.get("body")?,
            asked_at_ms: row.get("fetched_at_ms")?,
        };
        Ok((row.get("value")?, links))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn links(connection: &Connection, id: &Identifier) -> Result<Option<StoredLinks>, Error> {
    Ok(artist_links(connection, &id.scheme, &[&id.value])?.remove(&id.value))
}

/// Unambiguous verified MusicBrainz links that point to any Discogs ID in `wanted`.
/// A Discogs ID claimed by more than one MusicBrainz artist is omitted.
fn verified_discogs_links(
    connection: &Connection,
    artists: ArtistReader,
    wanted: &BTreeSet<u64>,
) -> Result<BTreeMap<u64, (String, StoredLinks)>, Error> {
    if wanted.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut stored = connection.prepare_cached(
        "SELECT value, CAST(zstd_decompress(document_zstd) AS TEXT) AS body, fetched_at_ms
         FROM credit_document
         WHERE source = ?1 AND scheme = ?2 AND outcome = 'found'",
    )?;
    let mut rows = stored.query((LINKS_FROM, ARTIST))?;
    let mut found: BTreeMap<u64, Option<(String, StoredLinks)>> = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let body: String = row.get("body")?;
        let Some(discogs) = (artists.read_discogs)(&body) else {
            continue;
        };
        if !wanted.contains(&discogs) {
            continue;
        }
        let mbid = row.get::<_, String>("value")?.to_ascii_lowercase();
        let entry = StoredLinks {
            body,
            asked_at_ms: row.get("fetched_at_ms")?,
        };
        match found.get_mut(&discogs) {
            None => {
                found.insert(discogs, Some((mbid, entry)));
            }
            Some(existing) if existing.as_ref().is_some_and(|(id, _)| *id != mbid) => {
                *existing = None;
            }
            Some(_) => {}
        }
    }
    Ok(found
        .into_iter()
        .filter_map(|(id, value)| Some((id, value?)))
        .collect())
}

/// State of a library artist's portrait for reuse in album credits.
enum ArtistPortrait {
    Shown(Id, ArtworkSource),
    Hidden,
    None,
}

/// The portrait currently shown for a library artist row, honouring `override_own`
/// (including an explicit hide with `image_id IS NULL`), then picture-folder portrait,
/// then downloaded `artist_portrait`.
fn artist_portrait_shown(connection: &Connection, artist: i64) -> Result<ArtistPortrait, Error> {
    let mut statement = connection.prepare_cached(concat!(
        "SELECT ad.override_own AS is_override,
                CASE WHEN ad.override_own = 1 THEN p_disp.public_uuid
                     ELSE coalesce(p_fold.public_uuid, p_disp.public_uuid) END AS public_uuid,
                CASE WHEN ad.override_own = 1 THEN ad.source
                     WHEN p_fold.id IS NOT NULL THEN 'folder'
                     ELSE ad.source END AS source,
                CASE WHEN ad.override_own = 1 THEN ad.credit_line
                     WHEN p_fold.id IS NOT NULL THEN NULL
                     ELSE ad.credit_line END AS credit_line,
                CASE WHEN ad.override_own = 1 THEN ad.credit_url
                     WHEN p_fold.id IS NOT NULL THEN NULL
                     ELSE ad.credit_url END AS credit_url
         FROM artist a
         LEFT JOIN artwork_display ad
           ON ad.subject_kind = 'artist_portrait' AND ad.entity_id = a.id
         LEFT JOIN image p_disp ON p_disp.id = ad.image_id
         LEFT JOIN image p_fold ON p_fold.id = ",
        folder_portrait!("a.id"),
        " WHERE a.id = ?1"
    ))?;
    let shown = statement
        .query_row([artist], |row| {
            let is_override: Option<bool> = row.get("is_override")?;
            let Some(uuid) = row.get::<_, Option<[u8; 16]>>("public_uuid")? else {
                return Ok(if is_override == Some(true) {
                    ArtistPortrait::Hidden
                } else {
                    ArtistPortrait::None
                });
            };
            let source = ArtworkSource {
                source: row.get("source")?,
                credit: row.get("credit_line")?,
                credit_url: row.get("credit_url")?,
            };
            Ok(ArtistPortrait::Shown(Id::from_bytes(uuid), source))
        })
        .optional()?;
    Ok(shown.unwrap_or(ArtistPortrait::None))
}

/// Canonical library artist rows tagged directly with `mbid` in `artist_key`.
fn tagged_artist_rows(connection: &Connection, mbid: &str) -> Result<Vec<i64>, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT DISTINCT coalesce(s.successor_id, k.artist_id) AS artist
         FROM artist_key k
         LEFT JOIN entity_successor s ON s.entity_id = k.artist_id AND s.kind = 'artist'
         WHERE k.key_kind = 'mbid' AND k.key_value = ?1
         ORDER BY artist",
    )?;
    let rows = statement.query_map([mbid.to_ascii_lowercase()], |row| row.get("artist"))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Whether any library artist row that has a portrait or explicit hide lacks an
/// `mbid` tag in `artist_key`, requiring derived-MBID lookup via [`ArtistIndex`].
fn has_untagged_artist_portrait(connection: &Connection) -> Result<bool, Error> {
    Ok(connection
        .prepare_cached(
            "SELECT EXISTS (
               SELECT 1 FROM (
                 SELECT coalesce(s.successor_id, ad.entity_id) AS artist_id
                 FROM artwork_display ad
                 LEFT JOIN entity_successor s ON s.entity_id = ad.entity_id AND s.kind = 'artist'
                 WHERE ad.subject_kind = 'artist_portrait' AND ad.entity_id IS NOT NULL
                 UNION
                 SELECT coalesce(s.successor_id, ai.artist_id) AS artist_id
                 FROM artist_image ai
                 LEFT JOIN entity_successor s ON s.entity_id = ai.artist_id AND s.kind = 'artist'
                 WHERE ai.kind = 'portrait'
                 EXCEPT
                 SELECT coalesce(s.successor_id, k.artist_id) AS artist_id
                 FROM artist_key k
                 LEFT JOIN entity_successor s ON s.entity_id = k.artist_id AND s.kind = 'artist'
                 WHERE k.key_kind = 'mbid'
               )
             ) AS has_untagged",
        )?
        .query_row([], |row| row.get("has_untagged"))?)
}

/// The portraits that show for these people, with where each comes from, plus any
/// people suppressed by an explicit library-artist hide or a verified MusicBrainz
/// kind that forbids a portrait. Reuses an existing library artist portrait matched
/// via verified MBID or an unambiguous verified MusicBrainz -> Discogs link before
/// falling back to `person_portrait` rows.
pub(crate) fn person_portraits(
    connection: &Connection,
    artists: ArtistReader,
    people: &BTreeSet<PersonId>,
    may_have: impl Fn(&StoredLinks) -> bool,
) -> Result<PersonPortraits, Error> {
    if people.is_empty() {
        return Ok(PersonPortraits::default());
    }
    let mbid_strings: Vec<String> = people
        .iter()
        .filter_map(|person| match person {
            PersonId::MusicBrainz(id) => Some(id.to_string()),
            PersonId::Discogs(_) => None,
        })
        .collect();
    let mbid_refs: Vec<&str> = mbid_strings.iter().map(String::as_str).collect();
    let mb_links = artist_links(connection, ARTIST, &mbid_refs)?;
    let discogs_ids: BTreeSet<u64> = people
        .iter()
        .filter_map(|person| match person {
            PersonId::Discogs(num) => Some(*num),
            PersonId::MusicBrainz(_) => None,
        })
        .collect();
    let discogs_links = verified_discogs_links(connection, artists, &discogs_ids)?;
    let mut index = ArtistIndex::new(artists);
    let check_derived = (!mbid_strings.is_empty() || !discogs_links.is_empty())
        && has_untagged_artist_portrait(connection)?;
    let mut one = connection.prepare_cached(
        "SELECT p.public_uuid, d.source, d.credit_line, d.credit_url
         FROM artwork_display d JOIN image p ON p.id = d.image_id
         WHERE d.subject_kind = 'person_portrait' AND d.subject_key = ?1",
    )?;
    let mut person_display = |subject_key: &str| -> Result<Option<(Id, ArtworkSource)>, Error> {
        let shown = one.query_row([subject_key], |row| {
            let source = ArtworkSource {
                source: row.get("source")?,
                credit: row.get("credit_line")?,
                credit_url: row.get("credit_url")?,
            };
            Ok((Id::from_bytes(row.get("public_uuid")?), source))
        });
        Ok(shown.optional()?)
    };
    let mut portraits = PersonPortraits::default();
    for person in people {
        let (verified_mbid, stored_links) = match person {
            PersonId::MusicBrainz(id) => {
                let mbid = id.to_string();
                let stored = mb_links.get(&mbid);
                (Some(mbid), stored)
            }
            PersonId::Discogs(num) => match discogs_links.get(num) {
                Some((mbid, stored)) => (Some(mbid.clone()), Some(stored)),
                None => (None, None),
            },
        };
        if stored_links.is_some_and(|stored| !may_have(stored)) {
            let stale_row = matches!(person, PersonId::MusicBrainz(_))
                && person_display(&person.to_string())?.is_some();
            if !stale_row {
                portraits.suppressed.insert(*person);
            }
            continue;
        }
        if let Some(mbid) = &verified_mbid {
            let mut artist_rows = tagged_artist_rows(connection, mbid)?;
            if check_derived {
                for row in index.rows(connection, mbid)? {
                    if !artist_rows.contains(&row) {
                        artist_rows.push(row);
                    }
                }
            }
            let mut library_portrait = ArtistPortrait::None;
            for artist_row in artist_rows {
                match artist_portrait_shown(connection, artist_row)? {
                    ArtistPortrait::Hidden => {
                        library_portrait = ArtistPortrait::Hidden;
                        break;
                    }
                    ArtistPortrait::Shown(art, source) => {
                        if matches!(library_portrait, ArtistPortrait::None) {
                            library_portrait = ArtistPortrait::Shown(art, source);
                        }
                    }
                    ArtistPortrait::None => {}
                }
            }
            match library_portrait {
                ArtistPortrait::Hidden => {
                    portraits.suppressed.insert(*person);
                    continue;
                }
                ArtistPortrait::Shown(art, source) => {
                    portraits.reused.insert(*person);
                    portraits.shown.insert(*person, (art, source));
                    continue;
                }
                ArtistPortrait::None => {}
            }
        }
        let own_key = person.to_string();
        let shown = match person_display(&own_key)? {
            Some(shown) => Some(shown),
            None => match (person, &verified_mbid) {
                (PersonId::Discogs(_), Some(mbid)) => {
                    let portrait = person_display(&format!("{ARTIST}:{mbid}"))?;
                    if portrait.is_some() {
                        portraits.reused.insert(*person);
                    }
                    portrait
                }
                _ => None,
            },
        };
        if let Some(shown) = shown {
            portraits.shown.insert(*person, shown);
        }
    }
    Ok(portraits)
}

/// Has no portrait show for somebody credited.
pub(crate) fn hide_person(write: &Write<'_>, person: PersonId) -> Result<(), Error> {
    let hidden = write.connection().execute(
        "DELETE FROM artwork_display
         WHERE subject_kind = 'person_portrait' AND subject_key = ?1",
        [person.to_string()],
    )?;
    if hidden > 0 {
        write.touch(InvalidationSet::CREDITS);
    }
    Ok(())
}

/// The artists that a picture is wanted for: see [`Catalog::artwork_wanted`].
fn artists_wanted(connection: &Connection, role: ArtworkRole) -> Result<Vec<i64>, Error> {
    let mut wanted = connection.prepare_cached(concat!(
        "SELECT a.id FROM artist a
         LEFT JOIN (
           SELECT s.artist_id, sum(r.plays) AS plays, max(r.added_at_ms) AS added_at_ms
           FROM artist_tile_shelf s JOIN release r ON r.tile_key = s.tile_key AND r.listed = 1
           WHERE s.shelf < ?2 GROUP BY s.artist_id) own ON own.artist_id = a.id
         WHERE a.listed = 1
           AND NOT EXISTS (
             SELECT 1 FROM artwork_display d
             WHERE d.subject_kind = ?1 AND d.entity_id = a.id AND d.override_own = 1)
           AND (?1 <> 'artist_portrait' OR ",
        folder_portrait!("a.id"),
        " IS NULL)
         ORDER BY coalesce(own.plays, 0) DESC, own.added_at_ms DESC, a.id DESC"
    ))?;
    let wanted = wanted.query_map((role.name(), discography::APPEARS_ON), |row| row.get("id"))?;
    Ok(wanted.collect::<Result<_, _>>()?)
}

impl Catalog {
    /// Runs `work` as one write of what is stored of these pictures. It says itself where
    /// that changes which one shows, as [`InvalidationSet::ARTWORK`] (or
    /// [`InvalidationSet::CREDITS`] for a credited person's portrait). The catalog
    /// reads none of it, so its revision stays. `None` where `work` found nothing
    /// to change, and nothing is written.
    pub(crate) fn write_artwork(
        &self,
        work: impl FnOnce(&Write<'_>) -> Result<Option<String>, Error> + Send + 'static,
    ) -> Result<Option<String>, Error> {
        let request = WriteRequest {
            method: "library.artwork",
            command: None,
            client: None,
        };
        let scoped = request
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE)
            .search_when_marked();
        match self.write(scoped, |write| work(write)?.ok_or(Error::Unchanged)) {
            Ok(written) => Ok(Some(written.result_json)),
            Err(Error::Unchanged) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// What a picture is wanted for in this role, with what is stored of each: the
    /// most played first, and of those played alike the one that came into the
    /// library last. Those that have a picture of their own, unless it is a small cover, or
    /// that a listener said what shows for, are left out, and so are artists without a
    /// MusicBrainz ID. Nobody is wanted for being credited.
    pub fn artwork_wanted(&self, role: ArtworkRole) -> Result<Vec<ArtworkRecord>, Error> {
        self.read_snapshot(|connection| {
            let mut records = Vec::new();
            if role == ArtworkRole::Person {
                return Ok(records);
            }
            if role != ArtworkRole::Cover {
                let mut mbids = self.artwork.artists.all(connection)?;
                let wanted = artists_wanted(connection, role)?;
                let ids: Vec<_> = wanted
                    .iter()
                    .filter_map(|id| mbids.get(id))
                    .map(|id| id.value.as_str())
                    .collect();
                let links = artist_links(connection, ARTIST, &ids)?;
                for id in wanted {
                    let subject = SubjectRow { role, id };
                    let state = SubjectState {
                        of: subject.of(connection)?,
                        known_by: KnownBy::Artist(mbids.remove(&id)),
                        own_art: OwnArt::None,
                    };
                    let linked = state.matched().and_then(|id| links.get(&id.value));
                    let record = record_with_links(connection, state, linked.cloned())?;
                    // One who has lost it may still show what was found by it.
                    if record.of.matched().is_some() || record.shown.is_some() {
                        records.push(record);
                    }
                }
                return Ok(records);
            }
            let mut matches = cover_matches(connection, self.artwork.suggested)?;
            let wanted: Vec<i64> = rows(
                connection,
                concat!(
                    "SELECT r.id FROM release r
                 WHERE tile_key IS NOT NULL AND (display_image_id IS NULL OR ",
                    small_own_cover!("r"),
                    ") AND NOT EXISTS (
                     SELECT 1 FROM artwork_display d
                     WHERE d.subject_kind = 'album_cover' AND d.entity_id = r.id
                       AND d.override_own = 1)
                 ORDER BY plays DESC, added_at_ms DESC, id DESC"
                ),
                |row| row.get("id"),
            )?;
            for id in wanted {
                let of = album(connection, id, matches.remove(&id).unwrap_or_default())?;
                records.push(record(connection, of)?);
            }
            Ok(records)
        })
    }

    /// One album, artist or person, with what is stored of its pictures for this role.
    /// `None` when there is no such album or artist.
    pub fn artwork_record(&self, of: ArtworkOf) -> Result<Option<ArtworkRecord>, Error> {
        let state = |connection: &_| state_of(connection, of, self.artwork);
        self.read_snapshot(|connection| match state(connection) {
            Ok(of) => record(connection, of).map(Some),
            Err(Error::NotFound(_)) => Ok(None),
            Err(error) => Err(error),
        })
    }

    /// Stores what a source said about the pictures of something, in place of what it
    /// said by the same key before. Says whether it does: not when that is anything
    /// else by now than when the source was asked.
    pub fn store_artwork_answer(&self, answer: ArtworkAnswer) -> Result<bool, Error> {
        if answer.by.kind.depends_on_match() && answer.of.matched().is_none() {
            return Err(Error::Invalid(
                "a picture's key comes from a match, and there is none",
            ));
        }
        let rules = self.artwork;
        let stored = self.write_artwork(move |write| {
            if !is_still(write.connection(), &answer.of, rules)? {
                return Ok(None);
            }
            write_answer(write, &answer)?;
            Ok(Some(String::new()))
        })?;
        Ok(stored.is_some())
    }

    /// Has the covers of the albums with a suggested match follow whether this run looks for
    /// covers by those, as the one before may not have or did. Nothing is written where all
    /// is as it should be.
    pub(crate) fn settle_suggested_covers(&self) -> Result<(), Error> {
        let rules = self.artwork;
        let settled = self.write_artwork(move |write| {
            let connection = write.connection();
            let before = connection.total_changes();
            let suggested: Vec<i64> = rows(
                connection,
                "SELECT release_id FROM release_identification i
                 WHERE outcome = 'suggested' AND EXISTS (
                   SELECT 1 FROM artwork_lookup
                   WHERE entity_id = i.release_id AND match_scheme IS NOT NULL)",
                |row| row.get("release_id"),
            )?;
            for release in suggested {
                settle(write, SubjectRow::cover(release), rules)?;
            }
            Ok((connection.total_changes() > before).then(String::new))
        });
        settled.map(drop)
    }

    /// Marks an offer that waits for its picture as one that can never be used, with
    /// every other of the same picture, unless its subject is anything else by now
    /// than when the picture was asked for.
    pub fn drop_offer(&self, state: SubjectState, of: OfferId) -> Result<(), Error> {
        let rules = self.artwork;
        self.write_artwork(move |write| {
            let connection = write.connection();
            let Some(offer) = waiting_row(connection, (&state, rules), &of)? else {
                return Ok(None);
            };
            connection.execute(
                &format!(
                    "UPDATE artwork_offer SET status = 'dropped', updated_at_ms = ?2, rev = ?3
                     WHERE {SAME_PICTURE}"
                ),
                (offer, write.now_ms(), write.rev()),
            )?;
            Ok(Some(String::new()))
        })?;
        Ok(())
    }

    /// Has the downloaded picture of a subject show no longer, if it still is this
    /// one, and no listener picked it.
    pub fn hide_artwork(&self, of: ArtworkOf, shown: ShownPicture) -> Result<(), Error> {
        self.write_artwork(move |write| {
            let connection = write.connection();
            let subject = Stored::find(connection, of)?;
            let hidden = connection.execute(
                "DELETE FROM artwork_display
                 WHERE subject_kind = ?1 AND subject_key = ?2 AND override_own = 0
                   AND source = ?3 AND reference = ?4
                   AND image_id = (SELECT id FROM image WHERE public_uuid = ?5)",
                (
                    subject.role,
                    subject.key,
                    &shown.source,
                    &shown.reference,
                    shown.image.as_bytes(),
                ),
            )?;
            if hidden == 0 {
                return Ok(None);
            }
            write.touch(display_invalidation(subject.role));
            Ok(Some(String::new()))
        })?;
        Ok(())
    }

    /// Stores that the cache holds the picture of an offer, and of every other that
    /// is the same one, and gives the picture's ID. `None` when the offer is not
    /// waiting for one, or its subject is anything else by now than when it was asked
    /// for: its match may have been refused while the picture was on its way, or it got
    /// one of its own.
    pub(crate) fn store_offered_picture(
        &self,
        state: SubjectState,
        of: OfferId,
        picture: &FetchedPicture,
    ) -> Result<Option<Id>, Error> {
        let picture = (picture.cut_from(), picture.facts().clone());
        let rules = self.artwork;
        let art = self.write_artwork(move |write| {
            let connection = write.connection();
            let Some(offer) = waiting_row(connection, (&state, rules), &of)? else {
                return Ok(None);
            };
            let (cut_from, picture) = picture;
            // It is told by once the cache has lost the picture.
            let size = cut_from.or(picture.width.zip(picture.height));
            let (width, height) = size.unzip();
            let image = image_row(write, &picture)?;
            let stored = connection.execute(
                &format!(
                    "UPDATE artwork_offer
                     SET status = 'stored', image_id = ?4, updated_at_ms = ?2, rev = ?3,
                         width = coalesce(?5, width), height = coalesce(?6, height)
                     WHERE {SAME_PICTURE}"
                ),
                (offer, write.now_ms(), write.rev(), image, width, height),
            )?;
            if stored == 0 {
                return Ok(None);
            }
            // The listener may have picked it before it was downloaded.
            if awaits_offer(connection, &of)? {
                project_choices(write, rules.artists)?;
            }
            Ok(Some(image_id(connection, image)?.to_string()))
        })?;
        art.map(|art| art.parse().map_err(|_| Error::Corrupt("a picture's ID")))
            .transpose()
    }

    /// Has a stored offer show for its subject, unless a listener said what does or it may
    /// not without one. Says whether it shows. Nothing is written where it did already.
    pub(crate) fn show_offer(&self, of: OfferId) -> Result<bool, Error> {
        let offer = of.clone();
        let rules = self.artwork;
        self.write_artwork(move |write| {
            let connection = write.connection();
            let Some(row) = offer_row(connection, &offer, "stored")? else {
                return Ok(None);
            };
            // The artist may have lost this ID after the download, before display.
            if matches!(offer.of, ArtworkOf::Portrait(_) | ArtworkOf::Header(_)) {
                let state = state_of(connection, offer.of, rules)?;
                let mbid = state.matched().map(|id| &id.value);
                let current = connection.query_row(
                    "SELECT l.match_value IS NULL OR l.match_value = ?2 AS current
                     FROM artwork_offer o JOIN artwork_lookup l
                       USING (subject_kind, subject_key, source, key_kind, lookup_key)
                     WHERE o.rowid = ?1",
                    (row, mbid),
                    |row| row.get::<_, Option<bool>>("current"),
                )?;
                if current != Some(true) {
                    return Ok(None);
                }
            }
            Ok(show(write, row)?.then(String::new))
        })?;
        self.read(|connection| {
            let Some(offer) = offer_row(connection, &of, "stored")? else {
                return Ok(false);
            };
            Ok(connection.query_row(
                "SELECT EXISTS (
                   SELECT 1 FROM artwork_offer o JOIN artwork_display d
                     USING (subject_kind, subject_key, image_id, source, reference)
                   WHERE o.rowid = ?1) AS shows",
                [offer],
                |row| row.get("shows"),
            )?)
        })
    }

    /// Settle a refresh only after evaluating the original. The old picture
    /// stays held until this write switches or rejects it. A listener who picked
    /// the same picture while the download ran keeps the original bytes.
    pub(crate) fn replace_crop(
        &self,
        state: SubjectState,
        of: OfferId,
        old: Id,
        replacement: Option<&FetchedPicture>,
    ) -> Result<Option<Id>, Error> {
        let rules = self.artwork;
        let replacement = replacement.map(|p| (p.facts().clone(), p.cut_from()));
        let art = self.write_artwork(move |write| {
            let db = write.connection();
            if !is_still(db, &state, rules)? {
                return Ok(None);
            }
            let Some(row) = offer_row(db, &of, "stored")? else {
                return Ok(None);
            };
            let previous: Option<i64> = db
                .query_row(
                    "SELECT i.id FROM artwork_offer o JOIN image i ON i.id = o.image_id
                     WHERE o.rowid = ?1 AND i.public_uuid = ?2",
                    (row, old.as_bytes()),
                    |r| r.get("id"),
                )
                .optional()?;
            let Some(previous) = previous else {
                return Ok(None);
            };
            let (image, size) = match replacement {
                Some((picture, size)) => (Some(image_row(write, &picture)?), size),
                None => (None, None),
            };
            let (width, height) = size.unzip();
            db.execute(
                "UPDATE artwork_offer SET image_id = ?3, updated_at_ms = ?4, rev = ?5,
                    status = iif(?3 IS NULL, 'dropped', 'stored'),
                    width = coalesce(?6, width), height = coalesce(?7, height)
                 WHERE image_id = ?2 AND key_kind <> ?8
                   AND (subject_kind, subject_key, source, reference, address) IN (
                     SELECT subject_kind, subject_key, source, reference, address
                     FROM artwork_offer WHERE rowid = ?1)",
                (
                    row,
                    previous,
                    image,
                    write.now_ms(),
                    write.rev(),
                    width,
                    height,
                    PICKED,
                ),
            )?;
            let shown = db.execute(
                "DELETE FROM artwork_display WHERE override_own = 0 AND image_id = ?2
                   AND (subject_kind, subject_key, source, reference) IN (
                     SELECT subject_kind, subject_key, source, reference FROM artwork_offer
                     WHERE rowid = ?1)",
                (row, previous),
            )?;
            if shown > 0 {
                write.touch(display_invalidation(of.of.role().name()));
                if image.is_some() {
                    show(write, row)?;
                }
            }
            prune(db, &BTreeSet::from([previous]))?;
            let id = image.map(|id| image_id(db, id)).transpose()?;
            Ok(Some(id.map_or_else(String::new, |id| id.to_string())))
        })?;
        art.filter(|id| !id.is_empty())
            .map(|id| id.parse().map_err(|_| Error::Corrupt("a picture's ID")))
            .transpose()
    }

    /// Takes these pictures from every offer and subject that has them, in one
    /// write: the cache does not hold them any more. The offers can be downloaded
    /// again, and a subject whose picture a listener picked shows none until then,
    /// unless a file of the library has the same one to serve: the pick keeps it, as
    /// its record may not say which bytes it is. What sources said stays.
    pub(crate) fn forget_pictures(&self, lost: Vec<ContentHash>) -> Result<(), Error> {
        let rules = self.artwork;
        self.write_artwork(move |write| {
            let connection = write.connection();
            let before = connection.total_changes();
            let mut images = BTreeSet::new();
            for hash in &lost {
                let image: Option<i64> = connection
                    .prepare_cached("SELECT id FROM image WHERE content_hash = ?1")?
                    .query_row([hash], |row| row.get("id"))
                    .optional()?;
                let Some(image) = image else { continue };
                // Its offer goes with it.
                connection.execute(
                    &format!(
                        "DELETE FROM artwork_lookup
                         WHERE key_kind = ?2 AND lookup_key IN (
                           SELECT o.lookup_key FROM artwork_offer o
                           JOIN image p ON p.id = o.image_id
                           WHERE p.id = ?1 AND o.key_kind = ?2 AND NOT {HAS_A_FILE})"
                    ),
                    (image, PICKED),
                )?;
                let mut hide = connection.prepare_cached(
                    "DELETE FROM artwork_display
                     WHERE image_id = ?1 AND override_own = 0
                     RETURNING subject_kind",
                )?;
                for kind in hide.query_map([image], |row| row.get::<_, String>("subject_kind"))? {
                    write.touch(display_invalidation(&kind?));
                }
                connection.execute(
                    "UPDATE artwork_offer
                     SET status = 'pending', image_id = NULL, updated_at_ms = ?2, rev = ?3
                     WHERE image_id = ?1 AND key_kind <> ?4",
                    (image, write.now_ms(), write.rev(), PICKED),
                )?;
                images.insert(image);
            }
            project_choices(write, rules.artists)?;
            prune(connection, &images)?;
            // Also where only the choices had something to write.
            Ok((connection.total_changes() > before).then(String::new))
        })?;
        Ok(())
    }

    /// The hash of a stored offer's picture.
    pub(crate) fn offered_picture(&self, of: &OfferId) -> Result<Option<ContentHash>, Error> {
        self.read(|connection| {
            let Some(offer) = offer_row(connection, of, "stored")? else {
                return Ok(None);
            };
            let hash = connection.query_row(
                "SELECT p.content_hash FROM artwork_offer o JOIN image p ON p.id = o.image_id
                 WHERE o.rowid = ?1",
                [offer],
                |row| row.get("content_hash"),
            )?;
            Ok(Some(hash))
        })
    }

    /// The hash of the picture `art`, if it is one that was downloaded.
    pub(crate) fn fetched_picture(&self, art: Id) -> Result<Option<ContentHash>, Error> {
        self.read(|connection| {
            let hash = connection
                .prepare_cached(
                    "SELECT p.content_hash FROM image p
                     WHERE p.public_uuid = ?1
                       AND (EXISTS (SELECT 1 FROM artwork_display
                                    WHERE image_id = p.id AND source <> ?2)
                         OR EXISTS (SELECT 1 FROM artwork_offer WHERE image_id = p.id))",
                )?
                .query_row((art.as_bytes(), OWN), |row| row.get("content_hash"))
                .optional()?;
            Ok(hash)
        })
    }

    /// The downloaded pictures that show or that a listener picked, also where that waits, and with
    /// `offered` those of every offer as well.
    pub(crate) fn fetched_pictures(&self, offered: bool) -> Result<HashSet<ContentHash>, Error> {
        self.read(|connection| {
            let mut statement = connection.prepare_cached(
                "SELECT p.content_hash FROM image p WHERE p.id IN (
                   SELECT image_id FROM artwork_display WHERE source <> ?3
                   UNION SELECT image_id FROM artwork_offer
                   WHERE (?1 OR key_kind = ?2) AND image_id IS NOT NULL)",
            )?;
            let hashes =
                statement.query_map((offered, PICKED, OWN), |row| row.get("content_hash"))?;
            Ok(hashes.collect::<Result<_, _>>()?)
        })
    }

    /// The IDs of the pictures with these hashes that the library has, or of all
    /// that it has.
    pub(crate) fn picture_ids(&self, of: Option<&[ContentHash]>) -> Result<HashSet<Id>, Error> {
        self.read(|connection| {
            let id = |row: &rusqlite::Row<'_>| Ok(Id::from_bytes(row.get("public_uuid")?));
            let Some(hashes) = of else {
                let mut all = connection.prepare("SELECT public_uuid FROM image")?;
                return Ok(all.query_map([], id)?.collect::<Result<_, _>>()?);
            };
            let mut one = connection
                .prepare_cached("SELECT public_uuid FROM image WHERE content_hash = ?1")?;
            let ids = hashes
                .iter()
                .map(|hash| one.query_row([hash], id).optional());
            Ok(ids
                .filter_map(Result::transpose)
                .collect::<Result<_, _>>()?)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use ritornel_store::{SystemClock, migrate};
    use rusqlite::StatementStatus;
    use rusqlite::trace::{TraceEvent, TraceEventCodes};

    use super::*;

    /// Twenty releases and twenty artists, each with a stored answer and a picture.
    fn pictured() -> Connection {
        let mut connection = Connection::open_in_memory().unwrap();
        migrate::run(&mut connection, migrate::LIBRARY, &SystemClock).unwrap();
        let rows = "
            CREATE TEMP TABLE subject AS
              WITH RECURSIVE n(id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM n WHERE id < 40)
              SELECT id, iif(id <= 20, 'release', 'artist') AS kind,
                     iif(id <= 20, 'album_cover', 'artist_portrait') AS role,
                     unhex(printf('%032x', id)) AS uuid
              FROM n;
            INSERT INTO entity (id, kind, public_uuid, rev) SELECT id, kind, uuid, 1 FROM subject;
            INSERT INTO release (id, public_uuid, release_group_id, rev)
              SELECT id, uuid, 1, 1 FROM subject WHERE kind = 'release';
            INSERT INTO artist (id, public_uuid, rev)
              SELECT id, uuid, 1 FROM subject WHERE kind = 'artist';
            INSERT INTO artist_key (key_kind, key_value, artist_id, rev)
              SELECT 'mbid', printf('00000000-0000-4000-8000-%012x', id), id, 1
              FROM subject WHERE kind = 'artist';";
        connection
            .pragma_update(None, "foreign_keys", false)
            .unwrap();
        connection.execute_batch(rows).unwrap();
        let subjects = (1..=40).map(|id| {
            let role = if id <= 20 {
                ArtworkRole::Cover
            } else {
                ArtworkRole::Portrait
            };
            let subject = SubjectRow { role, id };
            (id, role.name(), subject.of(&connection).unwrap().key())
        });
        for (id, role, key) in subjects {
            let stored = [
                "INSERT INTO artwork_lookup (subject_kind, subject_key, entity_id, source, key_kind,
                   lookup_key, outcome, asked_at_ms, rev)
                 VALUES (?2, ?3, ?1, 'fake', 'barcode', '1', 'there', 1, 1)",
                "INSERT INTO artwork_offer (subject_kind, subject_key, entity_id, source, key_kind,
                   lookup_key, reference, source_order, edition_unsure, cassette_only, status,
                   updated_at_ms, rev)
                 VALUES (?2, ?3, ?1, 'fake', 'barcode', '1', 'one', 0, 0, 0, 'pending', 1, 1)",
                "INSERT INTO artwork_display (subject_kind, subject_key, entity_id, image_id,
                   source, reference, edition_unsure, shown_at_ms, rev)
                 VALUES (?2, ?3, ?1, 1, 'fake', 'one', 0, 1, 1)",
            ];
            for sql in stored {
                connection.execute(sql, (id, role, &key)).unwrap();
            }
        }
        connection
    }

    #[test]
    fn subjects_are_found_by_key_with_statements_compiled_once() {
        let mut connection = pictured();
        let ran = Arc::new(Mutex::new(Vec::new()));
        let told = Arc::clone(&ran);
        let tell = move |event: TraceEvent<'_>| {
            if let TraceEvent::Profile(statement, _) = event {
                let of = |status| statement.get_status(status);
                let costs = (
                    of(StatementStatus::RePrepare),
                    of(StatementStatus::FullscanStep),
                );
                told.lock()
                    .unwrap()
                    .push((statement.sql().into_owned(), costs));
            }
        };
        connection
            .trace_v2(TraceEventCodes::SQLITE_TRACE_PROFILE, Some(tell))
            .unwrap();
        for id in 1..=40 {
            let state = if id <= 20 {
                album(&connection, id, CoverMatch::default()).unwrap()
            } else {
                let role = ArtworkRole::Portrait;
                SubjectState {
                    of: SubjectRow { role, id }.of(&connection).unwrap(),
                    known_by: KnownBy::Artist(None),
                    own_art: OwnArt::None,
                }
            };
            let record = record_with_links(&connection, state, None).unwrap();
            assert_eq!(record.answers.len(), 1);
            assert_eq!(record.ids.len(), usize::from(id > 20));
        }
        let ran = ran.lock().unwrap();
        assert!(ran.len() >= 40 * 2, "{ran:#?}");
        for (sql, costs) in &*ran {
            assert_eq!(*costs, (0, 0), "compiled again or scanned: {sql}");
        }
    }
}
