//! What a listener said about which picture an album or an artist shows: one of those
//! that were found, its own, or none. It is kept in the ledger, `curation_decision`. That about
//! a cover goes by the files that it was said about as a
//! [match](crate::match_decisions) does, and also by the art that they had of their
//! own. That about an artist goes by their ID alone. See "The listener's choice" in
//! docs/internals/artwork.md.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use ritornel_contract::{ArtworkSubject, hex};
use ritornel_domain::artwork::{ArtworkRole, KeyKind, OwnArt, Picture};
use ritornel_domain::identify::Identifier;
use ritornel_store::{InvalidationSet, list_catalog_revisions};
use rusqlite::{Connection, OptionalExtension, Row, named_params};
use serde::{Deserialize, Serialize};

use crate::artist_ids::{ArtistIndex, ArtistReader};
use crate::artwork_store::{
    ARTIST, ArtworkOf, ArtworkRecord, AskedBy, ContentHash, KnownBy, OWN, OfferId, PICKED,
    StoredAnswer, StoredOffer, SubjectRow, clear_unfit_over_own, offer_row, prune, record, show,
    state_now,
};
use crate::covers::{FetchedPicture, HAS_A_FILE, NewImage, image_id, image_row};
use crate::curation_store::{DecisionKind, files_of, insert_decision, withdraw};
use crate::identification::public_id;
use crate::library_store::Write;
use crate::list::canonical_id;
use crate::match_decisions::releases_of;
use crate::{ArtworkRules, Catalog, Error, Id, WriteRequest, Written};

/// A picture that a listener picked: all that it takes to credit it and, while its
/// address is known, to download it, also once no source offers it any more.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PickedPicture {
    /// The key of the source that has it.
    pub source: String,
    /// The source's own name for this one picture.
    pub asset: String,
    /// Where it is downloaded from. Without it the cover shows for as long as the cache
    /// or a file has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// The line to show with it, where the source asks for one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit: Option<String>,
    /// The page that this line links to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// The hash of its bytes, if it was downloaded when it was picked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    /// How many pixels wide it was then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// And how high.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// What the source was asked by, as a word.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub found_by: Option<String>,
    /// Whether it may be of another edition.
    #[serde(default)]
    pub edition_unsure: bool,
}

/// What shows by a choice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "choice", rename_all = "camelCase")]
pub enum Shows {
    /// This picture, before its own.
    Picture(PickedPicture),
    /// The small cover that the album's files have, before all that is found. Any other
    /// picture of its own shows without a choice.
    Own,
    /// None, not even its own.
    None,
}

/// What a choice is about, and so what has it in force.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, rename_all_fields = "camelCase")]
enum About {
    /// The cover of an album.
    Files {
        /// The files that it was said about, by their rows and in that order.
        items: Vec<i64>,
        /// The release that had them then, by its row. No choice is found by it.
        release_id: i64,
        /// The hash of the files' own art that it was chosen over, if they had any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        over: Option<String>,
    },
    /// A picture of an artist.
    Artist {
        /// Which of them.
        role: ArtworkRole,
        /// The artist: by their MusicBrainz ID, or by [`OURS`] where they had none.
        artist: Identifier,
    },
}

/// The scheme of the ID that the library itself has for an artist.
pub(crate) const OURS: &str = "ritornel:artist";

/// A public ID follows a merge. A MusicBrainz ID applies to every alias.
fn artist_rows(
    connection: &Connection,
    index: &mut ArtistIndex,
    artist: &Identifier,
) -> Result<Vec<i64>, Error> {
    if artist.scheme == OURS {
        let id = artist
            .value
            .parse()
            .map_err(|_| Error::Corrupt("the artist of a choice"))?;
        return Ok(canonical_id(connection, "artist", id)?
            .into_iter()
            .collect());
    }
    index.rows(connection, &artist.value)
}

impl About {
    /// What a choice for this subject is about, if it is made now.
    fn now(
        connection: &Connection,
        subject: SubjectRow,
        artists: ArtistReader,
    ) -> Result<Self, Error> {
        if subject.role != ArtworkRole::Cover {
            let ours = || -> Result<Identifier, Error> {
                Ok(Identifier {
                    scheme: OURS.to_owned(),
                    value: public_id(connection, subject.id)?.to_string(),
                })
            };
            return Ok(Self::Artist {
                role: subject.role,
                artist: artists
                    .artist_mbid(connection, subject.id)?
                    .map_or_else(ours, Ok)?,
            });
        }
        let own: Option<ContentHash> = subject
            .own_image(connection)?
            .map(|image| {
                connection
                    .prepare_cached("SELECT content_hash FROM image WHERE id = ?1")?
                    .query_row([image], |row| row.get("content_hash"))
            })
            .transpose()?;
        Ok(Self::Files {
            items: files_of(connection, subject.id)?,
            release_id: subject.id,
            over: own.map(|hash| hex::encode(&hash)),
        })
    }

    fn role(&self) -> ArtworkRole {
        match self {
            Self::Files { .. } => ArtworkRole::Cover,
            Self::Artist { role, .. } => *role,
        }
    }

    fn kind(&self) -> DecisionKind {
        match self {
            Self::Files { .. } => DecisionKind::CoverChoice,
            Self::Artist { .. } => DecisionKind::PictureChoice,
        }
    }

    /// Whether both are about the same picture of one artist, whichever ID of theirs
    /// each has.
    fn is_same_artist(
        &self,
        connection: &Connection,
        index: &mut ArtistIndex,
        other: &Self,
    ) -> Result<bool, Error> {
        let (
            Self::Artist { role, artist },
            Self::Artist {
                role: of,
                artist: is,
            },
        ) = (self, other)
        else {
            return Ok(false);
        };
        if role != of || artist == is {
            return Ok(role == of);
        }
        let rows = artist_rows(connection, index, artist)?;
        Ok(artist_rows(connection, index, is)?
            .iter()
            .any(|id| rows.contains(id)))
    }

    /// Whether a choice about this is in force for what is `now` so. One about files
    /// waits until they are on one release again, with the art that they had.
    fn is_met_by(
        &self,
        connection: &Connection,
        index: &mut ArtistIndex,
        subject: SubjectRow,
        now: &Self,
    ) -> Result<bool, Error> {
        match (self, now) {
            (
                Self::Files { items, over, .. },
                Self::Files {
                    items: files,
                    over: own,
                    ..
                },
            ) => Ok((items, over) == (files, own)),
            // A local choice made before an ID was known stays on that row,
            // even if other artists now share the same MusicBrainz ID.
            (Self::Artist { role, artist }, Self::Artist { .. }) if *role == subject.role => {
                Ok(self == now || artist_rows(connection, index, artist)?.contains(&subject.id))
            }
            _ => Ok(false),
        }
    }

    /// Whether a choice about the one takes the place of a choice about the other.
    fn shares(
        &self,
        connection: &Connection,
        index: &mut ArtistIndex,
        other: &Self,
    ) -> Result<bool, Error> {
        match (self, other) {
            (Self::Files { items, .. }, Self::Files { items: files, .. }) => {
                Ok(items.iter().any(|item| files.contains(item)))
            }
            _ => self.is_same_artist(connection, index, other),
        }
    }

    /// What there is of it in the library now: the releases that have any of the
    /// files, or the artist.
    fn subjects(
        &self,
        connection: &Connection,
        index: &mut ArtistIndex,
    ) -> Result<Vec<SubjectRow>, Error> {
        match self {
            Self::Files { items, .. } => {
                let releases = releases_of(connection, items)?.into_iter();
                Ok(releases.map(SubjectRow::cover).collect())
            }
            Self::Artist { role, artist } => {
                let ids = artist_rows(connection, index, artist)?;
                Ok(ids
                    .into_iter()
                    .map(|id| SubjectRow { role: *role, id })
                    .collect())
            }
        }
    }
}

/// What a row of the ledger has. It is never written again, so this form is its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    #[serde(flatten)]
    about: About,
    #[serde(flatten)]
    shows: Shows,
}

/// A choice that is not withdrawn.
#[derive(Debug, Clone)]
struct Standing {
    row: i64,
    id: Id,
    record: Record,
}

impl Standing {
    fn read(row: &Row<'_>) -> Result<Self, Error> {
        Ok(Self {
            row: row.get("id")?,
            id: Id::from_bytes(row.get("public_uuid")?),
            record: serde_json::from_str(&row.get::<_, String>("record")?)?,
        })
    }
}

/// The choices that stand, the oldest first.
fn standing(connection: &Connection) -> Result<Vec<Standing>, Error> {
    let mut all = connection.prepare_cached(
        "SELECT d.id, d.public_uuid, d.record FROM curation_decision d
         WHERE d.kind IN ('cover_choice', 'picture_choice')
           AND NOT EXISTS (SELECT 1 FROM curation_decision w WHERE w.withdraws_id = d.id)
         ORDER BY d.id",
    )?;
    let mut rows = all.query([])?;
    let mut all = Vec::new();
    while let Some(row) = rows.next()? {
        all.push(Standing::read(row)?);
    }
    Ok(all)
}

/// The choice in force for the subject of this row.
fn in_force(
    connection: &Connection,
    subject: SubjectRow,
    artists: ArtistReader,
) -> Result<Option<Standing>, Error> {
    let now = About::now(connection, subject, artists)?;
    let mut index = ArtistIndex::new(artists);
    for choice in standing(connection)?.into_iter().rev() {
        if choice
            .record
            .about
            .is_met_by(connection, &mut index, subject, &now)?
        {
            return Ok(Some(choice));
        }
    }
    Ok(None)
}

/// The pictures of picks that the cache or a file has, each by the ID of its choice.
fn held(connection: &Connection) -> Result<BTreeMap<Id, i64>, Error> {
    let mut held = BTreeMap::new();
    let mut all = connection
        .prepare_cached("SELECT lookup_key, image_id FROM artwork_offer WHERE key_kind = ?1")?;
    let mut rows = all.query([PICKED])?;
    while let Some(row) = rows.next()? {
        let choice: String = row.get("lookup_key")?;
        let choice = choice.parse().map_err(|_| Error::Corrupt("a pick's ID"))?;
        held.insert(choice, row.get("image_id")?);
    }
    Ok(held)
}

/// Keeps which picture there is for a pick, by its choice. So it is known for as
/// long as both last, whatever becomes of its offer. `subject` is any that it was
/// found for.
fn hold(
    write: &Write<'_>,
    subject: SubjectRow,
    (choice, picked): (Id, &PickedPicture),
    image: i64,
) -> Result<(), Error> {
    let connection = write.connection();
    let (role, entity) = (subject.role.name(), subject.id);
    let (subject, choice) = (
        public_id(connection, entity)?.to_string(),
        choice.to_string(),
    );
    connection
        .prepare_cached(
            "INSERT INTO artwork_lookup
               (subject_kind, subject_key, entity_id, source, key_kind, lookup_key, outcome,
                asked_at_ms, rev)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'there', ?7, ?8)",
        )?
        .execute((
            role,
            &subject,
            entity,
            &picked.source,
            PICKED,
            &choice,
            write.now_ms(),
            write.rev(),
        ))?;
    connection
        .prepare_cached(
            "INSERT INTO artwork_offer
               (subject_kind, subject_key, entity_id, source, key_kind, lookup_key, reference,
                source_order, address, edition_unsure, cassette_only, status, image_id,
                updated_at_ms, rev)
             VALUES (:role, :subject, :entity, :source, :kind, :choice, :reference, 0,
                     :address, :unsure, 0, 'stored', :image, :now, :rev)",
        )?
        .execute(named_params! {
            ":role": role, ":subject": subject, ":entity": entity, ":source": picked.source,
            ":kind": PICKED,
            ":choice": choice, ":reference": picked.asset, ":address": picked.address,
            ":unsure": picked.edition_unsure, ":image": image, ":now": write.now_ms(),
            ":rev": write.rev(),
        })?;
    Ok(())
}

/// The picture of a pick that is not [held] yet: the one that was downloaded for an
/// offer of it, which is held from now on, or else the same one in a file.
fn picture_of(
    write: &Write<'_>,
    role: ArtworkRole,
    (choice, picked): (Id, &PickedPicture),
) -> Result<Option<i64>, Error> {
    let connection = write.connection();
    let offered = connection
        .prepare_cached(
            "SELECT entity_id, image_id FROM artwork_offer
             WHERE subject_kind = ?1 AND source = ?2 AND reference = ?3
               AND image_id IS NOT NULL
             LIMIT 1",
        )?
        .query_row((role.name(), &picked.source, &picked.asset), |row| {
            Ok((row.get("entity_id")?, row.get("image_id")?))
        })
        .optional()?;
    if let Some((id, image)) = offered {
        hold(write, SubjectRow { role, id }, (choice, picked), image)?;
        return Ok(Some(image));
    }
    let hash: Option<ContentHash> = picked.hash.as_deref().and_then(hex::decode_array);
    let in_a_file = connection
        .prepare_cached(&format!(
            "SELECT p.id FROM image p WHERE p.content_hash = ?1 AND {HAS_A_FILE}"
        ))?
        .query_row([hash], |row| row.get("id"))
        .optional()?;
    Ok(in_a_file)
}

/// Has a subject show what a choice says, before a picture of its own. `image` is what that
/// is. A picked picture whose bytes are missing shows as none, and nothing takes its place.
/// Says whether that changed anything.
fn show_choice(
    write: &Write<'_>,
    subject: SubjectRow,
    shows: &Shows,
    image: Option<i64>,
) -> Result<bool, Error> {
    let connection = write.connection();
    let picked = match shows {
        Shows::Picture(picked) => image.map(|_| picked),
        Shows::Own | Shows::None => None,
    };
    let own = (*shows == Shows::Own && image.is_some()).then_some(OWN);
    let changed = connection
        .prepare_cached(
            "INSERT INTO artwork_display
               (subject_kind, subject_key, entity_id, override_own, image_id, source, reference,
                edition_unsure, credit_line, credit_url, shown_at_ms, rev)
             VALUES (:role, :subject, :entity, 1, :image, :source, :reference, :unsure,
                     :line, :url, :now, :rev)
             ON CONFLICT (subject_kind, subject_key) DO UPDATE SET
               override_own = 1, image_id = excluded.image_id, source = excluded.source,
               reference = excluded.reference, edition_unsure = excluded.edition_unsure,
               credit_line = excluded.credit_line, credit_url = excluded.credit_url,
               shown_at_ms = excluded.shown_at_ms, rev = excluded.rev
             WHERE (override_own, image_id, source, reference, edition_unsure, credit_line,
                    credit_url)
               IS NOT (1, excluded.image_id, excluded.source, excluded.reference,
                       excluded.edition_unsure, excluded.credit_line, excluded.credit_url)",
        )?
        .execute(named_params! {
            ":role": subject.role.name(), ":entity": subject.id,
            ":subject": public_id(connection, subject.id)?.to_string(),
            ":image": image, ":source": picked.map(|of| &*of.source).or(own),
            ":reference": picked.map(|of| &*of.asset).or(own),
            ":unsure": picked.is_some_and(|of| of.edition_unsure),
            ":line": picked.and_then(|of| of.credit.as_ref()),
            ":url": picked.and_then(|of| of.credit.as_ref().and(of.link.as_ref())),
            ":now": write.now_ms(), ":rev": write.rev(),
        })?;
    Ok(changed > 0)
}

/// Brings what shows into line with the library as it is now: with the art that the files
/// have, and with the choices in force. It runs in the transaction of each catalog
/// projection, which may change the files of a release or their art, or which artist has an
/// ID, and at start.
pub(crate) fn project_shown(write: &Write<'_>, artists: ArtistReader) -> Result<(), Error> {
    if clear_unfit_over_own(write.connection())? {
        write.touch(InvalidationSet::ARTWORK);
    }
    project_choices(write, artists)
}

/// Check just the relevant kind of decision before projecting the whole library.
fn any_standing(
    db: &Connection,
    kind: DecisionKind,
    matches: impl Fn(&Standing) -> bool,
) -> Result<bool, Error> {
    let mut query = db.prepare_cached(
        "SELECT d.id, d.public_uuid, d.record FROM curation_decision d
         WHERE d.kind = ?1 AND NOT EXISTS
           (SELECT 1 FROM curation_decision w WHERE w.withdraws_id = d.id)",
    )?;
    let mut rows = query.query([kind.as_str()])?;
    while let Some(row) = rows.next()? {
        if matches(&Standing::read(row)?) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn has_artist_choice(db: &Connection) -> Result<bool, Error> {
    any_standing(db, DecisionKind::PictureChoice, |choice| {
        let about = &choice.record.about;
        matches!(about, About::Artist { artist, .. } if artist.scheme == ARTIST)
    })
}

pub(crate) fn awaits_offer(db: &Connection, offer: &OfferId) -> Result<bool, Error> {
    let role = offer.of.role();
    let kind = match role {
        ArtworkRole::Cover => DecisionKind::CoverChoice,
        ArtworkRole::Portrait | ArtworkRole::Header => DecisionKind::PictureChoice,
        ArtworkRole::Person => return Ok(false),
    };
    let held = held(db)?;
    any_standing(db, kind, |choice| {
        choice.record.about.role() == role
            && !held.contains_key(&choice.id)
            && matches!(&choice.record.shows, Shows::Picture(picked)
                if picked.source == offer.by.source && picked.asset == offer.reference)
    })
}

/// Brings what shows into line with the choices in force. It runs in the transaction
/// of each write that changes a choice too. A picture that only a choice had which
/// stands no longer goes from the library.
pub(crate) fn project_choices(write: &Write<'_>, artists: ArtistReader) -> Result<(), Error> {
    let mut index = ArtistIndex::new(artists);
    let connection = write.connection();
    let mut shown = overridden(connection, false)?;
    let (mut wanted, mut held) = (BTreeMap::new(), held(connection)?);
    for Standing { id, record, .. } in standing(connection)? {
        // Also of one that waits, whose offer may be gone by the time it is in force.
        let image = match &record.shows {
            Shows::Picture(picked) => match held.remove(&id) {
                Some(image) => Some(image),
                None => picture_of(write, record.about.role(), (id, picked))?,
            },
            Shows::Own | Shows::None => None,
        };
        for subject in record.about.subjects(connection, &mut index)? {
            if subject.role == ArtworkRole::Cover {
                let now = About::now(connection, subject, artists)?;
                if !record
                    .about
                    .is_met_by(connection, &mut index, subject, &now)?
                {
                    continue;
                }
            }
            let image = match record.shows {
                Shows::Own => subject.own_image(connection)?,
                Shows::Picture(_) | Shows::None => image,
            };
            wanted.insert(subject, (record.shows.clone(), image));
        }
    }
    shown.retain(|subject| !wanted.contains_key(subject));
    let mut is_changed = !shown.is_empty();
    for subject in shown {
        connection.execute(
            "DELETE FROM artwork_display
             WHERE subject_kind = ?1 AND entity_id = ?2 AND override_own = 1",
            (subject.role.name(), subject.id),
        )?;
    }
    for (subject, (shows, image)) in wanted {
        is_changed |= show_choice(write, subject, &shows, image)?;
    }
    if is_changed {
        write.touch(InvalidationSet::ARTWORK);
    }
    for choice in held.keys() {
        connection.execute(
            "DELETE FROM artwork_lookup WHERE key_kind = ?1 AND lookup_key = ?2",
            (PICKED, choice.to_string()),
        )?;
    }
    prune(connection, &held.into_values().collect())?;
    Ok(())
}

/// What a listener said what shows for, or of those the ones that show nothing.
fn overridden(connection: &Connection, only_empty: bool) -> Result<BTreeSet<SubjectRow>, Error> {
    let mut all = connection.prepare_cached(
        "SELECT subject_kind, entity_id FROM artwork_display
         WHERE override_own = 1 AND entity_id IS NOT NULL AND (image_id IS NULL OR NOT ?1)",
    )?;
    let mut rows = all.query([only_empty])?;
    let mut all = BTreeSet::new();
    while let Some(row) = rows.next()? {
        let role = ArtworkRole::from_name(&row.get::<_, String>("subject_kind")?);
        let role = role.ok_or(Error::Corrupt("what a picture is of"))?;
        let id = row.get("entity_id")?;
        all.insert(SubjectRow { role, id });
    }
    Ok(all)
}

/// Has the offers of a picked picture that wait for it have the `image`, with the size
/// of what it was cut from if it was, or drops them where there is none to have.
fn fill_offers(
    write: &Write<'_>,
    subject: SubjectRow,
    picked: &PickedPicture,
    image: Option<i64>,
    cut_from: Option<(u32, u32)>,
) -> Result<(), Error> {
    let (width, height) = cut_from.unzip();
    write.connection().execute(
        "UPDATE artwork_offer
         SET status = :status, image_id = :image, updated_at_ms = :now, rev = :rev,
             width = coalesce(:width, width), height = coalesce(:height, height)
         WHERE subject_kind = :role AND entity_id = :entity AND source = :source
           AND reference = :reference AND status = 'pending'",
        named_params! {
            ":status": if image.is_some() { "stored" } else { "dropped" },
            ":image": image, ":now": write.now_ms(), ":rev": write.rev(),
            ":width": width, ":height": height,
            ":role": subject.role.name(), ":entity": subject.id,
            ":source": picked.source, ":reference": picked.asset,
        },
    )?;
    Ok(())
}

/// A picture that the library has a row of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPicture {
    /// Its ID, which clients ask for it by.
    pub art: Id,
    /// The hash of its bytes.
    pub hash: ContentHash,
    /// How many pixels wide it is.
    pub width: Option<u32>,
    /// And how high.
    pub height: Option<u32>,
}

impl StoredPicture {
    /// Reads it from a row that has the columns of `image`.
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            art: Id::from_bytes(row.get("public_uuid")?),
            hash: row.get("content_hash")?,
            width: row.get("width")?,
            height: row.get("height")?,
        })
    }
}

/// A choice in force.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChosenPicture {
    /// The ID of the decision.
    pub id: Id,
    /// What it has show.
    pub shows: Shows,
    /// The picture, unless it is a picked one that the cache does not have.
    pub shown: Option<StoredPicture>,
}

impl ChosenPicture {
    /// The picture that was picked, if one of those that were found was.
    pub fn picked(&self) -> Option<&PickedPicture> {
        match &self.shows {
            Shows::Picture(picked) => Some(picked),
            Shows::Own | Shows::None => None,
        }
    }
}

/// All that a listener's choice of a picture rests on, for one album or artist.
#[derive(Debug, Clone)]
pub struct ArtworkChoices {
    /// What it is, and what sources said about it.
    pub record: ArtworkRecord,
    /// The downloaded pictures among the offers, by what found each and the source's
    /// name for it.
    pub pictures: HashMap<(AskedBy, String), StoredPicture>,
    /// The picture that it has of its own.
    pub own: Option<StoredPicture>,
    /// The choice in force.
    pub chosen: Option<ChosenPicture>,
    /// The library revision that it was read at.
    pub library_revision: u64,
    /// Stands for all of it. A choice that is made by an older one is refused.
    pub seen: String,
}

/// What a new choice replaces. Automatic withdraws only choices in force here.
struct Replacement {
    about: About,
    shared: Vec<i64>,
    in_force: Vec<i64>,
}

fn choices(
    connection: &Connection,
    subject: SubjectRow,
    rules: ArtworkRules,
) -> Result<(ArtworkChoices, Replacement), Error> {
    let record = record(connection, state_now(connection, subject, rules)?)?;
    let mut pictures = HashMap::new();
    let mut stored = connection.prepare_cached(
        "SELECT o.source, o.key_kind, o.lookup_key, o.reference,
                p.public_uuid, p.content_hash, p.width, p.height
         FROM artwork_offer o JOIN image p ON p.id = o.image_id
         WHERE o.subject_kind = ?1 AND o.entity_id = ?2",
    )?;
    let mut stored = stored.query((subject.role.name(), subject.id))?;
    while let Some(row) = stored.next()? {
        let Some(kind) = KeyKind::from_name(&row.get::<_, String>("key_kind")?) else {
            continue;
        };
        let by = AskedBy {
            source: row.get("source")?,
            kind,
            value: row.get("lookup_key")?,
        };
        pictures.insert((by, row.get("reference")?), StoredPicture::read(row)?);
    }
    let picture = |image: i64| {
        connection
            .prepare_cached(
                "SELECT public_uuid, content_hash, width, height FROM image WHERE id = ?1",
            )?
            .query_row([image], StoredPicture::read)
    };
    let own = subject.own_image(connection)?.map(picture).transpose()?;
    let shown: Option<Option<i64>> = connection
        .prepare_cached(
            "SELECT image_id FROM artwork_display
             WHERE subject_kind = ?1 AND entity_id = ?2 AND override_own = 1",
        )?
        .query_row((subject.role.name(), subject.id), |row| row.get("image_id"))
        .optional()?;
    let shown = shown.flatten().map(picture).transpose()?;
    let now = About::now(connection, subject, rules.artists)?;
    let mut chosen = None;
    let mut index = ArtistIndex::new(rules.artists);
    let mut others = Vec::new();
    let mut in_force = Vec::new();
    for choice in standing(connection)? {
        if choice.record.about.shares(connection, &mut index, &now)? {
            others.push(choice.row);
        }
        if choice
            .record
            .about
            .is_met_by(connection, &mut index, subject, &now)?
        {
            in_force.push(choice.row);
            chosen = Some(choice);
        }
    }
    let mut offers = Vec::new();
    for StoredAnswer { by, offers: of, .. } in &record.answers {
        for StoredOffer { offer, picture, .. } in of {
            let stored = pictures.get(&(by.clone(), offer.reference.clone()));
            offers.push((
                (&by.source, by.kind.name(), &by.value),
                (&offer.reference, &offer.address, &offer.credit),
                (
                    *picture == Picture::Dropped,
                    stored.map(|of| hex::encode(&of.hash)),
                ),
            ));
        }
    }
    let known_by = match &record.of.known_by {
        KnownBy::Album {
            artist,
            title,
            matched,
        } => (
            Some((artist, title, matched.is_suggested)),
            &matched.ids.edition,
            &matched.ids.album,
        ),
        KnownBy::Artist(id) => (None, id, &None),
    };
    let rests_on = serde_json::to_vec(&(
        (
            subject.id,
            &now,
            own.as_ref().map(|own| hex::encode(&own.hash)),
        ),
        known_by,
        offers,
        // The picture of a pick may come or go with no offer of it left.
        chosen.as_ref().map(|choice| {
            let shown = shown.as_ref().map(|shown| hex::encode(&shown.hash));
            (choice.row, shown)
        }),
        &others,
        &in_force,
    ))?;
    let seen = blake3::hash(&rests_on).to_hex().to_string();
    let (library_revision, _) = list_catalog_revisions(connection)?;
    let choices = ArtworkChoices {
        pictures,
        own,
        chosen: chosen.map(|choice| ChosenPicture {
            id: choice.id,
            shows: choice.record.shows,
            shown,
        }),
        library_revision,
        seen,
        record,
    };
    Ok((
        choices,
        Replacement {
            about: now,
            shared: others,
            in_force,
        },
    ))
}

/// What a listener has an album or an artist show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewChoice {
    /// This picture, before its own.
    Picture(PickedPicture),
    /// Its own. That is a choice only where it is a small cover, which gives way to what is
    /// found without one, and is the same as `Automatic` otherwise.
    Own,
    /// None, not even its own.
    Nothing,
    /// Its own picture, or else what is found: what shows without a choice.
    Automatic,
}

/// A picked picture that the cache does not have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingPick {
    /// What is to show it.
    pub of: ArtworkOf,
    /// The ID of the choice.
    pub decision: Id,
    /// The picture.
    pub picked: PickedPicture,
}

/// Reuse the decisions read to verify what the listener saw.
fn as_seen(
    connection: &Connection,
    (of, seen): (ArtworkOf, &str),
    rules: ArtworkRules,
) -> Result<(ArtworkChoices, Replacement), Error> {
    let subject = SubjectRow::find(connection, of)?;
    let (choices, replacement) = choices(connection, subject, rules)?;
    if choices.seen != seen {
        return Err(Error::PlanStale);
    }
    Ok((choices, replacement))
}

/// Shows the choices as they are now, and for a subject without one or a picture of
/// its own its `automatic` picture, which the policy says and whose bytes are held.
fn project(write: &Write<'_>, artists: ArtistReader, automatic: &[OfferId]) -> Result<(), Error> {
    project_choices(write, artists)?;
    // Also when what shows stays, as a chooser shows what is chosen.
    write.touch(InvalidationSet::ARTWORK);
    for of in automatic {
        if let Some(offer) = offer_row(write.connection(), of, "stored")? {
            show(write, offer)?;
        }
    }
    Ok(())
}

impl Catalog {
    /// All that a choice of a picture rests on. For the cover of a group that is of the
    /// release that it is set to show. `None` when the library has no such album or
    /// artist.
    pub fn artwork_choices(
        &self,
        subject: ArtworkSubject,
    ) -> Result<Option<ArtworkChoices>, Error> {
        self.read_snapshot(|connection| {
            let found = SubjectRow::asked(connection, subject)?;
            found
                .map(|subject| choices(connection, subject, self.artwork).map(|(read, _)| read))
                .transpose()
        })
    }

    /// The library's revision, and that of what its catalog shows.
    pub fn revisions(&self) -> Result<(u64, u64), Error> {
        self.read(list_catalog_revisions)
    }

    /// Keeps what a listener has an album or an artist show, in place of every choice
    /// about the same artist or any of the same files, and gives the ID of that
    /// decision. `automatic` is the picture to show where there is none of its own and
    /// no choice is left.
    pub fn choose_artwork(
        &self,
        request: WriteRequest,
        (of, seen): (ArtworkOf, String),
        choice: NewChoice,
        automatic: Option<OfferId>,
        finish: impl FnOnce(i64, Id) -> String + Send + 'static,
    ) -> Result<Written, Error> {
        let rules = self.artwork;
        self.decide(request, InvalidationSet::ARTWORK, move |write, request| {
            let connection = write.connection();
            let (choices, replace) = as_seen(connection, (of, &seen), rules)?;
            let is_small = choices.record.of.own_art == OwnArt::Small;
            let shows = match choice {
                NewChoice::Picture(picked) => Shows::Picture(picked),
                NewChoice::Own if is_small => Shows::Own,
                NewChoice::Nothing => Shows::None,
                NewChoice::Own | NewChoice::Automatic => {
                    let mut last = None;
                    for row in replace.in_force {
                        last = Some(withdraw(write, request, row)?);
                    }
                    let id = last.ok_or(Error::AlreadyChosen)?;
                    project(write, rules.artists, automatic.as_slice())?;
                    return Ok(finish(write.rev(), id));
                }
            };
            if choices
                .chosen
                .is_some_and(|chosen| is_same(&chosen.shows, &shows))
            {
                return Err(Error::AlreadyChosen);
            }
            let about = replace.about;
            if matches!(&about, About::Files { items, .. } if items.is_empty()) {
                return Err(Error::Invalid("that release has no files"));
            }
            for row in replace.shared {
                withdraw(write, request, row)?;
            }
            let kind = about.kind();
            let record = Record { about, shows };
            let (_, id) = insert_decision(write, kind, request, &record, None)?;
            project(write, rules.artists, &[])?;
            Ok(finish(write.rev(), id))
        })
    }

    /// What a decision about pictures was made for, which may be a withdrawal: the
    /// releases that have any of its files, or the artist.
    pub fn subjects_of_choice(&self, decision: Id) -> Result<Vec<ArtworkOf>, Error> {
        self.read_snapshot(|connection| {
            let (_, about) = decided(connection, decision)?;
            let mut index = ArtistIndex::new(self.artwork.artists);
            let subjects = about
                .record
                .about
                .subjects(connection, &mut index)?
                .into_iter();
            subjects.map(|subject| subject.of(connection)).collect()
        })
    }

    /// Takes back what [`choose_artwork`](Self::choose_artwork) did: the choices that it
    /// withdrew are written again, as the ledger takes nothing back. It is refused as
    /// stale once another choice was made for any file of these, or for the artist.
    /// `automatic` has the picture to show for each of its
    /// [subjects](Self::subjects_of_choice) that has none of its own and no choice left,
    /// with the `seen` that it goes by. One that is another by now is left for whoever
    /// looks for pictures.
    pub fn undo_artwork_choice(
        &self,
        request: WriteRequest,
        decision: Id,
        automatic: Vec<(String, OfferId)>,
        finish: impl FnOnce(i64) -> String + Send + 'static,
    ) -> Result<Written, Error> {
        let rules = self.artwork;
        self.decide(request, InvalidationSet::ARTWORK, move |write, request| {
            let connection = write.connection();
            let (row, about) = decided(connection, decision)?;
            let is_choice = row == about.row;
            let mut abouts = vec![about.record.about.clone()];
            let again = withdrawn_with(connection, row, about.record.about.kind())?;
            // One of those may have been about files that this one was not.
            abouts.extend(again.iter().map(|record| record.about.clone()));
            if is_overtaken(connection, rules.artists, row, &abouts)? {
                return Err(Error::PlanStale);
            }
            if is_choice && !is_standing(connection, row)? {
                return Err(Error::Invalid("that choice is undone already"));
            }
            let mut shows = Vec::new();
            for (seen, offer) in automatic {
                match as_seen(connection, (offer.of, &seen), rules) {
                    Ok(_) => shows.push(offer),
                    Err(Error::PlanStale | Error::NotFound(_)) => {}
                    Err(error) => return Err(error),
                }
            }
            if is_choice {
                withdraw(write, request, row)?;
            }
            for record in again {
                insert_decision(write, record.about.kind(), request, &record, None)?;
            }
            project(write, rules.artists, &shows)?;
            Ok(finish(write.rev()))
        })
    }

    /// The picks that stand, also those that wait, of which it is not kept which picture
    /// there is: the ID of each choice, and the hash in its record.
    pub(crate) fn unheld_picks(&self) -> Result<Vec<(Id, ContentHash)>, Error> {
        self.read_snapshot(|connection| {
            let held = held(connection)?;
            let mut unheld = standing(connection)?;
            unheld.retain(|choice| !held.contains_key(&choice.id));
            let unheld = unheld.into_iter().filter_map(|choice| {
                let Shows::Picture(picked) = choice.record.shows else {
                    return None;
                };
                Some((choice.id, hex::decode_array(&picked.hash?)?))
            });
            Ok(unheld.collect())
        })
    }

    /// Has what shows follow the choices, where it does not, once `found` is kept: the
    /// pictures that the cache has for [some of them](Self::unheld_picks). Nothing is
    /// written where all is as it should be.
    pub(crate) fn project_held_picks(&self, found: HashMap<Id, NewImage>) -> Result<(), Error> {
        let artists = self.artwork.artists;
        let projected = self.write_artwork(move |write| {
            let mut index = ArtistIndex::new(artists);
            let connection = write.connection();
            let before = connection.total_changes();
            let held = held(connection)?;
            for Standing { id, record, .. } in standing(connection)? {
                if let (Shows::Picture(picked), Some(picture)) = (&record.shows, found.get(&id))
                    && !held.contains_key(&id)
                    && let Some(subject) = subject_then(connection, &mut index, &record.about)?
                {
                    let image = image_row(write, picture)?;
                    // Neither its face nor its first size is known of an artist's, so
                    // their offers wait until it is downloaded again.
                    if subject.role == ArtworkRole::Cover {
                        fill_offers(write, subject, picked, Some(image), None)?;
                    }
                    hold(write, subject, (id, picked), image)?;
                }
            }
            project_shown(write, artists)?;
            Ok((connection.total_changes() > before).then(String::new))
        });
        projected.map(drop)
    }

    /// Each subject whose chosen picture is missing, including every local alias.
    pub fn missing_picks(&self) -> Result<Vec<MissingPick>, Error> {
        self.read_snapshot(|connection| {
            let artists = self.artwork.artists;
            let mut missing = Vec::new();
            for subject in overridden(connection, true)? {
                let Some(Standing { id, record, .. }) = in_force(connection, subject, artists)?
                else {
                    continue;
                };
                if let Shows::Picture(picked) = record.shows {
                    missing.push(MissingPick {
                        of: subject.of(connection)?,
                        decision: id,
                        picked,
                    });
                }
            }
            Ok(missing)
        })
    }

    /// Has a picked picture show once the cache holds its picture, and gives the ID of
    /// that. `None` when the pick is not in force any more, or has a picture by now. An
    /// offer of the same picture has it too, or is dropped where it `is_only_picked`.
    pub(crate) fn store_picked_picture(
        &self,
        of: &MissingPick,
        picture: &FetchedPicture,
        is_only_picked: bool,
    ) -> Result<Option<Id>, Error> {
        let (of, cut_from) = (of.clone(), picture.cut_from());
        let picture = picture.facts().clone();
        let artists = self.artwork.artists;
        let art = self.write_artwork(move |write| {
            let connection = write.connection();
            let subject = match SubjectRow::find(connection, of.of) {
                Err(Error::NotFound(_)) => return Ok(None),
                subject => subject?,
            };
            let chosen = in_force(connection, subject, artists)?;
            if chosen.is_none_or(|chosen| chosen.id != of.decision)
                || held(connection)?.contains_key(&of.decision)
            {
                return Ok(None);
            }
            let image = image_row(write, &picture)?;
            let offered = (!is_only_picked).then_some(image);
            fill_offers(write, subject, &of.picked, offered, cut_from)?;
            hold(write, subject, (of.decision, &of.picked), image)?;
            project_choices(write, artists)?;
            write.touch(InvalidationSet::ARTWORK);
            Ok(Some(image_id(connection, image)?.to_string()))
        })?;
        art.map(|art| art.parse().map_err(|_| Error::Corrupt("a picture's ID")))
            .transpose()
    }
}

/// Whether two choices show the same: none, its own, or a source's same picture.
fn is_same(a: &Shows, b: &Shows) -> bool {
    match (a, b) {
        (Shows::None, Shows::None) | (Shows::Own, Shows::Own) => true,
        (Shows::Picture(a), Shows::Picture(b)) => (&a.source, &a.asset) == (&b.source, &b.asset),
        _ => false,
    }
}

/// What a choice was about when it was made, which may show something else by now: the
/// release then, or the artist.
fn subject_then(
    connection: &Connection,
    index: &mut ArtistIndex,
    about: &About,
) -> Result<Option<SubjectRow>, Error> {
    match about {
        About::Files { release_id, .. } => Ok(Some(SubjectRow::cover(*release_id))),
        About::Artist { .. } => Ok(about.subjects(connection, index)?.pop()),
    }
}

/// The row of a decision about pictures, and the choice that it is, or that it
/// withdrew.
fn decided(connection: &Connection, decision: Id) -> Result<(i64, Standing), Error> {
    let mut found = connection.prepare_cached(
        "SELECT d.id AS decision, c.id, c.public_uuid, c.record
         FROM curation_decision d JOIN curation_decision c ON c.id = coalesce(d.withdraws_id, d.id)
         WHERE d.public_uuid = ?1 AND c.kind IN ('cover_choice', 'picture_choice')",
    )?;
    let mut found = found.query([decision.as_bytes()])?;
    let row = found.next()?;
    let row = row.ok_or(Error::NotFound("no such choice of a picture"))?;
    Ok((row.get("decision")?, Standing::read(row)?))
}

/// Whether a choice was made for any of these after the decision of this row.
fn is_overtaken(
    connection: &Connection,
    artists: ArtistReader,
    decision: i64,
    abouts: &[About],
) -> Result<bool, Error> {
    let mut index = ArtistIndex::new(artists);
    let mut later = connection.prepare_cached(
        "SELECT id, public_uuid, record FROM curation_decision
         WHERE kind IN ('cover_choice', 'picture_choice') AND id > ?1",
    )?;
    let mut later = later.query([decision])?;
    while let Some(row) = later.next()? {
        let later = Standing::read(row)?.record.about;
        for about in abouts {
            if later.shares(connection, &mut index, about)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn is_standing(connection: &Connection, choice: i64) -> Result<bool, Error> {
    let sql =
        "SELECT NOT EXISTS (SELECT 1 FROM curation_decision WHERE withdraws_id = ?1) AS is_so";
    Ok(connection.query_row(sql, [choice], |row| row.get("is_so"))?)
}

/// Restore every choice withdrawn by the same action, oldest first.
fn withdrawn_with(
    connection: &Connection,
    choice: i64,
    kind: DecisionKind,
) -> Result<Vec<Record>, Error> {
    let mut before = connection.prepare_cached(
        "SELECT c.id, c.public_uuid, c.record
         FROM curation_decision made
         JOIN curation_decision w ON w.rev = made.rev AND w.kind = 'withdraw'
         JOIN curation_decision c ON c.id = w.withdraws_id AND c.kind = ?2
         WHERE made.id = ?1 ORDER BY c.id",
    )?;
    let mut rows = before.query((choice, kind.as_str()))?;
    let mut before = Vec::new();
    while let Some(row) = rows.next()? {
        before.push(Standing::read(row)?.record);
    }
    Ok(before)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Rows with these very words are in the ledgers of listeners for good.
    #[test]
    fn record_is_kept_as_this_json() {
        let bare = PickedPicture {
            source: "tin".to_owned(),
            asset: "7".to_owned(),
            address: Some("https://tin.example/7".to_owned()),
            credit: None,
            link: None,
            hash: None,
            width: None,
            height: None,
            found_by: None,
            edition_unsure: false,
        };
        let nowhere = PickedPicture {
            address: None,
            ..bare.clone()
        };
        let whole = PickedPicture {
            credit: Some("Data by Tin".to_owned()),
            link: Some("https://tin.example/about/7".to_owned()),
            hash: Some("0a".repeat(32)),
            width: Some(600),
            height: Some(590),
            found_by: Some("names".to_owned()),
            edition_unsure: true,
            ..bare.clone()
        };
        let over = Some("ff".repeat(32));
        let whole_json = json!({
            "items": [4, 9], "releaseId": 7, "over": over, "choice": "picture", "source": "tin",
            "asset": "7", "address": "https://tin.example/7", "credit": "Data by Tin",
            "link": "https://tin.example/about/7", "hash": "0a".repeat(32), "width": 600,
            "height": 590, "foundBy": "names", "editionUnsure": true,
        });
        let bare_json = json!({
            "items": [4, 9], "releaseId": 7, "choice": "picture", "source": "tin", "asset": "7",
            "address": "https://tin.example/7", "editionUnsure": false,
        });
        let nowhere_json = json!({
            "items": [4, 9], "releaseId": 7, "choice": "picture", "source": "tin", "asset": "7",
            "editionUnsure": false,
        });
        let own_json = json!({"items": [4, 9], "releaseId": 7, "over": over, "choice": "own"});
        let none_json = json!({"items": [4, 9], "releaseId": 7, "choice": "none"});
        for (shows, over, json) in [
            (Shows::Picture(whole), over.clone(), whole_json),
            (Shows::Own, over, own_json),
            (Shows::Picture(bare), None, bare_json),
            (Shows::Picture(nowhere), None, nowhere_json),
            (Shows::None, None, none_json),
        ] {
            let about = About::Files {
                items: vec![4, 9],
                release_id: 7,
                over,
            };
            let record = Record { about, shows };
            assert_eq!(serde_json::to_value(&record).unwrap(), json);
            assert_eq!(serde_json::from_value::<Record>(json).unwrap(), record);
        }
    }

    /// The same for the pictures of artists.
    #[test]
    fn record_about_an_artist_is_kept_as_this_json() {
        let about = |role, scheme: &str| About::Artist {
            role,
            artist: Identifier {
                scheme: scheme.to_owned(),
                value: "7".to_owned(),
            },
        };
        for (about, json) in [
            (
                about(ArtworkRole::Portrait, "musicbrainz:artist"),
                json!({"role": "artist_portrait", "choice": "none",
                    "artist": {"scheme": "musicbrainz:artist", "value": "7"}}),
            ),
            (
                about(ArtworkRole::Header, OURS),
                json!({"role": "artist_header", "choice": "none",
                    "artist": {"scheme": "ritornel:artist", "value": "7"}}),
            ),
        ] {
            let shows = Shows::None;
            let record = Record { about, shows };
            assert_eq!(serde_json::to_value(&record).unwrap(), json);
            assert_eq!(serde_json::from_value::<Record>(json).unwrap(), record);
        }
    }
}
