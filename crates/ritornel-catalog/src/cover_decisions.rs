//! What a listener said about which cover a release shows: one of those that were
//! found, or none. It is kept in the ledger, `curation_decision`, goes by the files
//! that it was said about as a [match](crate::match_decisions) does, and also by the
//! art that they had of their own. See "The listener's choice" in
//! docs/internals/artwork.md.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use ritornel_contract::{AlbumRef, hex};
use ritornel_domain::artwork::{KeyKind, Picture};
use ritornel_store::{InvalidationSet, list_catalog_revisions};
use rusqlite::{Connection, OptionalExtension, Row, named_params};
use serde::{Deserialize, Serialize};

use crate::artwork_store::{
    AskedBy, ContentHash, CoverRecord, OfferId, StoredAnswer, offer_row, record, show, subject_now,
};
use crate::covers::{FetchedPicture, image_row};
use crate::curation_store::{DecisionKind, files_of, insert_decision, release_row, withdraw};
use crate::identification::public_id;
use crate::library_store::Write;
use crate::list::pages::group_and_release;
use crate::match_decisions::releases_of;
use crate::{Catalog, Error, Id, WriteRequest, Written};

/// A cover that a listener picked: all that it takes to download and credit it, also
/// once no source offers it any more.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PickedCover {
    /// The key of the source that has it.
    pub source: String,
    /// The source's own name for this one picture.
    pub asset: String,
    /// Where it is downloaded from.
    pub address: String,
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

/// What shows for the files of a choice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "choice", rename_all = "camelCase")]
enum Shows {
    Picture(PickedCover),
    None,
}

/// What a row of the ledger has. It is never written again, so this form is its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    /// The files that it was said about, by their rows and in that order.
    items: Vec<i64>,
    /// The release that had them then, by its row. Nothing goes by it.
    release_id: i64,
    #[serde(flatten)]
    shows: Shows,
    /// The hash of the files' own art that it was chosen over, if they had any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    over: Option<String>,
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

    fn shares_a_file(&self, files: &[i64]) -> bool {
        let mut items = self.record.items.iter();
        items.any(|item| files.contains(item))
    }
}

/// The choices that stand, the oldest first.
fn standing(connection: &Connection) -> Result<Vec<Standing>, Error> {
    let mut all = connection.prepare_cached(
        "SELECT d.id, d.public_uuid, d.record FROM curation_decision d
         WHERE d.kind = ?1
           AND NOT EXISTS (SELECT 1 FROM curation_decision w WHERE w.withdraws_id = d.id)
         ORDER BY d.id",
    )?;
    let mut rows = all.query([DecisionKind::CoverChoice.as_str()])?;
    let mut all = Vec::new();
    while let Some(row) = rows.next()? {
        all.push(Standing::read(row)?);
    }
    Ok(all)
}

/// The files of a release, and the hash of the art that they have of their own: what
/// a choice goes by.
#[derive(Debug)]
struct Now {
    files: Vec<i64>,
    own: Option<String>,
}

impl Now {
    fn of(connection: &Connection, release: i64) -> Result<Self, Error> {
        let own: Option<ContentHash> = connection
            .prepare_cached(
                "SELECT p.content_hash FROM release r JOIN image p ON p.id = r.display_image_id
                 WHERE r.id = ?1",
            )?
            .query_row([release], |row| row.get("content_hash"))
            .optional()?;
        Ok(Self {
            files: files_of(connection, release)?,
            own: own.map(|hash| hex::encode(&hash)),
        })
    }

    /// Whether a choice is in force. Until both are as they were it waits.
    fn is_met_by(&self, choice: &Record) -> bool {
        self.files == choice.items && self.own == choice.over
    }
}

/// The choice in force for the release of this row.
fn in_force(connection: &Connection, release: i64) -> Result<Option<Standing>, Error> {
    let now = Now::of(connection, release)?;
    let mut newest_first = standing(connection)?.into_iter().rev();
    Ok(newest_first.find(|choice| now.is_met_by(&choice.record)))
}

/// The pictures that listeners picked, by the hashes of their bytes, also of choices
/// that wait. The cache keeps them, and the library their rows.
pub(crate) fn picked_pictures(connection: &Connection) -> Result<HashSet<ContentHash>, Error> {
    let picked = standing(connection)?.into_iter();
    let hashes = picked.filter_map(|choice| match choice.record.shows {
        Shows::Picture(picked) => hex::decode_array(&picked.hash?),
        Shows::None => None,
    });
    Ok(hashes.collect())
}

/// The row of a picked picture, if the cache has it: the one that shows or is
/// offered by the source's name for it, or else the one with the bytes that were
/// picked. Both rows last only as long as the bytes.
fn image_of(connection: &Connection, picked: &PickedCover) -> Result<Option<i64>, Error> {
    let hash: Option<ContentHash> = picked.hash.as_deref().and_then(hex::decode_array);
    let image = connection
        .prepare_cached(
            "SELECT image_id FROM artwork_display
             WHERE subject_kind = 'album_cover' AND source = ?1 AND reference = ?2
             UNION ALL
             SELECT image_id FROM artwork_offer
             WHERE subject_kind = 'album_cover' AND source = ?1 AND reference = ?2
               AND image_id IS NOT NULL
             UNION ALL
             SELECT id FROM image WHERE content_hash = ?3
             LIMIT 1",
        )?
        .query_row((&picked.source, &picked.asset, hash), |row| {
            row.get("image_id")
        })
        .optional()?;
    Ok(image)
}

/// Has a release show what a choice says, before its own art. A picked picture whose
/// bytes are missing shows as none, and nothing takes its place. Says whether that
/// changed anything.
fn show_choice(
    write: &Write<'_>,
    release: i64,
    shows: &Shows,
    image: Option<i64>,
) -> Result<bool, Error> {
    let connection = write.connection();
    let picked = match shows {
        Shows::Picture(picked) => image.map(|_| picked),
        Shows::None => None,
    };
    let changed = connection
        .prepare_cached(
            "INSERT INTO artwork_display
               (subject_kind, subject_key, entity_id, override_own, image_id, source, reference,
                edition_unsure, credit_line, credit_url, shown_at_ms, rev)
             VALUES ('album_cover', :subject, :release, 1, :image, :source, :reference, :unsure,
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
            ":subject": public_id(connection, release)?.to_string(), ":release": release,
            ":image": picked.and(image), ":source": picked.map(|of| &of.source),
            ":reference": picked.map(|of| &of.asset),
            ":unsure": picked.is_some_and(|of| of.edition_unsure),
            ":line": picked.and_then(|of| of.credit.as_ref()),
            ":url": picked.and_then(|of| of.credit.as_ref().and(of.link.as_ref())),
            ":now": write.now_ms(), ":rev": write.rev(),
        })?;
    Ok(changed > 0)
}

/// Brings what shows into line with the choices in force. It runs in the transaction
/// of each write that changes a choice, and of each catalog projection, which may
/// change the files of a release or their art.
pub(crate) fn project_choices(write: &Write<'_>) -> Result<(), Error> {
    let connection = write.connection();
    let mut shown: BTreeSet<i64> = connection
        .prepare_cached(
            "SELECT entity_id FROM artwork_display
             WHERE subject_kind = 'album_cover' AND override_own = 1",
        )?
        .query_map([], |row| row.get("entity_id"))?
        .collect::<Result<_, _>>()?;
    let mut wanted = BTreeMap::new();
    for Standing { record, .. } in standing(connection)? {
        for release in releases_of(connection, &record.items)? {
            if Now::of(connection, release)?.is_met_by(&record) {
                let image = match &record.shows {
                    Shows::Picture(picked) => image_of(connection, picked)?,
                    Shows::None => None,
                };
                wanted.insert(release, (record.shows.clone(), image));
            }
        }
    }
    shown.retain(|release| !wanted.contains_key(release));
    let mut is_changed = !shown.is_empty();
    // Only once each picture was looked for, which may be by a row that goes.
    for release in shown {
        connection.execute(
            "DELETE FROM artwork_display
             WHERE subject_kind = 'album_cover' AND entity_id = ?1 AND override_own = 1",
            [release],
        )?;
    }
    for (release, (shows, image)) in wanted {
        is_changed |= show_choice(write, release, &shows, image)?;
    }
    if is_changed {
        write.touch(InvalidationSet::ARTWORK);
    }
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
pub struct ChosenCover {
    /// The ID of the decision.
    pub id: Id,
    /// The cover that was picked, or none is to show.
    pub picked: Option<PickedCover>,
    /// The picture, while the cache has it.
    pub shown: Option<StoredPicture>,
}

/// All that a listener's choice of a cover rests on, for one release.
#[derive(Debug, Clone)]
pub struct CoverChoices {
    /// The release, and what sources said about it.
    pub record: CoverRecord,
    /// The downloaded pictures among the offers, by what found each and the source's
    /// name for it.
    pub pictures: HashMap<(AskedBy, String), StoredPicture>,
    /// The art that its files have of their own.
    pub own: Option<StoredPicture>,
    /// The choice in force.
    pub chosen: Option<ChosenCover>,
    /// The library revision that it was read at.
    pub library_revision: u64,
    /// Stands for all of it. A choice that is made by an older one is refused.
    pub seen: String,
}

/// The same for the release of this row, read in one transaction.
fn choices(connection: &Connection, release: i64) -> Result<CoverChoices, Error> {
    let record = record(connection, release, subject_now(connection, release)?)?;
    let mut pictures = HashMap::new();
    let mut stored = connection.prepare_cached(
        "SELECT o.source, o.key_kind, o.lookup_key, o.reference,
                p.public_uuid, p.content_hash, p.width, p.height
         FROM artwork_offer o JOIN image p ON p.id = o.image_id
         WHERE o.subject_kind = 'album_cover' AND o.entity_id = ?1",
    )?;
    let mut stored = stored.query([release])?;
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
    let own = connection
        .prepare_cached(
            "SELECT p.public_uuid, p.content_hash, p.width, p.height
             FROM release r JOIN image p ON p.id = r.display_image_id WHERE r.id = ?1",
        )?
        .query_row([release], StoredPicture::read)
        .optional()?;
    let shown = connection
        .prepare_cached(
            "SELECT p.public_uuid, p.content_hash, p.width, p.height
             FROM artwork_display d JOIN image p ON p.id = d.image_id
             WHERE d.subject_kind = 'album_cover' AND d.entity_id = ?1 AND d.override_own = 1",
        )?
        .query_row([release], StoredPicture::read)
        .optional()?;
    let files = files_of(connection, release)?;
    let chosen = in_force(connection, release)?;
    let mut others = standing(connection)?;
    others.retain(|choice| choice.shares_a_file(&files));
    let mut offers = Vec::new();
    for StoredAnswer { by, offers: of, .. } in &record.answers {
        for (offer, picture) in of {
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
    let of = &record.of;
    let rests_on = serde_json::to_vec(&(
        (
            release,
            &files,
            own.as_ref().map(|own| hex::encode(&own.hash)),
        ),
        (&of.artist, &of.title),
        (&of.matched.edition, &of.matched.album),
        offers,
        chosen.as_ref().map(|choice| choice.row),
        others.iter().map(|choice| choice.row).collect::<Vec<_>>(),
    ))?;
    let seen = blake3::hash(&rests_on).to_hex().to_string();
    let (library_revision, _) = list_catalog_revisions(connection)?;
    Ok(CoverChoices {
        pictures,
        own,
        chosen: chosen.map(|choice| ChosenCover {
            id: choice.id,
            picked: match choice.record.shows {
                Shows::Picture(picked) => Some(picked),
                Shows::None => None,
            },
            shown,
        }),
        library_revision,
        seen,
        record,
    })
}

/// What a listener has a release show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoverChoice {
    /// This picture, before the files' own art.
    Picture(PickedCover),
    /// None, not even the files' own.
    Nothing,
    /// The files' own art, or else what is found: what shows without a choice.
    Automatic,
}

/// A picked cover whose picture the cache does not have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingPick {
    /// The release that is to show it.
    pub release: Id,
    /// The ID of the choice.
    pub decision: Id,
    /// The cover.
    pub picked: PickedCover,
}

/// The row of the release, if all that a choice rests on is what the listener was
/// shown.
fn as_seen(connection: &Connection, (release, seen): (Id, &str)) -> Result<i64, Error> {
    let release = release_row(connection, release)?;
    if choices(connection, release)?.seen != seen {
        return Err(Error::PlanStale);
    }
    Ok(release)
}

/// Shows the choices as they are now, and for a release without one or art of its own
/// the `automatic` cover, which the policy says and whose bytes are held.
fn project(write: &Write<'_>, automatic: Option<&OfferId>) -> Result<(), Error> {
    project_choices(write)?;
    // Also when what shows stays, as a chooser shows what is chosen.
    write.touch(InvalidationSet::ARTWORK);
    if let Some(of) = automatic
        && let Some(offer) = offer_row(write.connection(), of, "stored")?
    {
        show(write, offer)?;
    }
    Ok(())
}

impl Catalog {
    /// All that a choice of an album's cover rests on: of this release, or of the
    /// one that its group is set to show. `None` when the library has no such album.
    pub fn cover_choices(&self, album: AlbumRef) -> Result<Option<CoverChoices>, Error> {
        self.read_snapshot(|connection| {
            let found = group_and_release(connection, album)?;
            found
                .map(|(_, release)| choices(connection, release))
                .transpose()
        })
    }

    /// The library's revision, and that of what its catalog shows.
    pub fn revisions(&self) -> Result<(u64, u64), Error> {
        self.read(list_catalog_revisions)
    }

    /// Keeps what a listener has the release show, in place of every choice that
    /// shares a file with it, and gives the ID of that decision. `automatic` is the
    /// cover to show where the files have none and no choice is left.
    pub fn choose_cover(
        &self,
        request: WriteRequest,
        (release, seen): (Id, String),
        choice: CoverChoice,
        automatic: Option<OfferId>,
        finish: impl FnOnce(i64, Id) -> String + Send + 'static,
    ) -> Result<Written, Error> {
        self.decide(request, InvalidationSet::ARTWORK, move |write, request| {
            let connection = write.connection();
            let release = as_seen(connection, (release, &seen))?;
            let chosen = in_force(connection, release)?;
            let shows = match choice {
                CoverChoice::Picture(picked) => Shows::Picture(picked),
                CoverChoice::Nothing => Shows::None,
                CoverChoice::Automatic => {
                    let chosen = chosen.ok_or(Error::AlreadyChosen)?;
                    let id = withdraw(write, request, chosen.row)?;
                    project(write, automatic.as_ref())?;
                    return Ok(finish(write.rev(), id));
                }
            };
            if chosen.is_some_and(|chosen| is_same(&chosen.record.shows, &shows)) {
                return Err(Error::AlreadyChosen);
            }
            let now = Now::of(connection, release)?;
            if now.files.is_empty() {
                return Err(Error::Invalid("that release has no files"));
            }
            for other in standing(connection)? {
                if other.shares_a_file(&now.files) {
                    withdraw(write, request, other.row)?;
                }
            }
            let record = Record {
                items: now.files,
                release_id: release,
                shows,
                over: now.own,
            };
            let (_, id) =
                insert_decision(write, DecisionKind::CoverChoice, request, &record, None)?;
            project(write, None)?;
            Ok(finish(write.rev(), id))
        })
    }

    /// The releases that have files a decision about covers was made for, which may
    /// be a withdrawal.
    pub fn releases_of_cover_choice(&self, decision: Id) -> Result<Vec<Id>, Error> {
        self.read_snapshot(|connection| {
            let (_, about) = decided(connection, decision)?;
            let releases = releases_of(connection, &about.record.items)?.into_iter();
            releases
                .map(|release| public_id(connection, release))
                .collect()
        })
    }

    /// Takes back what [`choose_cover`](Self::choose_cover) did: the choices that it
    /// withdrew are written again, as the ledger takes nothing back. It is refused as
    /// stale once another choice was made for any of these files.
    pub fn undo_cover_choice(
        &self,
        request: WriteRequest,
        decision: Id,
        (release, seen): (Id, String),
        automatic: Option<OfferId>,
        finish: impl FnOnce(i64) -> String + Send + 'static,
    ) -> Result<Written, Error> {
        self.decide(request, InvalidationSet::ARTWORK, move |write, request| {
            let connection = write.connection();
            as_seen(connection, (release, &seen))?;
            let (row, about) = decided(connection, decision)?;
            if is_overtaken(connection, row, &about.record.items)? {
                return Err(Error::PlanStale);
            }
            let again = if row == about.row {
                let before = withdrawn_with(connection, row)?;
                if !is_standing(connection, row)? {
                    return Err(Error::Invalid("that choice is undone already"));
                }
                withdraw(write, request, row)?;
                before
            } else {
                vec![about.record]
            };
            for record in again {
                insert_decision(write, DecisionKind::CoverChoice, request, &record, None)?;
            }
            project(write, automatic.as_ref())?;
            Ok(finish(write.rev()))
        })
    }

    /// Has what shows follow the choices, where it does not. Nothing is written where
    /// it does.
    pub(crate) fn project_cover_choices(&self) -> Result<(), Error> {
        let projected = self.write_artwork(|write| {
            project_choices(write)?;
            Ok((!write.touched().is_empty()).then(String::new))
        });
        projected.map(drop)
    }

    /// The covers in force that listeners picked and that cannot show, as the cache
    /// does not have them.
    pub fn missing_picks(&self) -> Result<Vec<MissingPick>, Error> {
        self.read_snapshot(|connection| {
            let mut releases = connection.prepare_cached(
                "SELECT entity_id FROM artwork_display
                 WHERE subject_kind = 'album_cover' AND override_own = 1 AND image_id IS NULL",
            )?;
            let releases: Vec<i64> = releases
                .query_map([], |row| row.get("entity_id"))?
                .collect::<Result<_, _>>()?;
            let mut missing = Vec::new();
            for release in releases {
                let Some(Standing { id, record, .. }) = in_force(connection, release)? else {
                    continue;
                };
                if let Shows::Picture(picked) = record.shows {
                    missing.push(MissingPick {
                        release: public_id(connection, release)?,
                        decision: id,
                        picked,
                    });
                }
            }
            Ok(missing)
        })
    }

    /// Has a picked cover show once the cache holds its picture, and gives the ID of
    /// that. `None` when the pick is not in force any more. An offer of the same
    /// picture has it too.
    pub(crate) fn store_picked_picture(
        &self,
        of: &MissingPick,
        picture: &FetchedPicture,
    ) -> Result<Option<Id>, Error> {
        let (of, picture) = (of.clone(), picture.facts().clone());
        let art = self.write_artwork(move |write| {
            let connection = write.connection();
            let release = match release_row(connection, of.release) {
                Err(Error::NotFound(_)) => return Ok(None),
                release => release?,
            };
            let chosen = in_force(connection, release)?;
            let Some(chosen) = chosen.filter(|chosen| chosen.id == of.decision) else {
                return Ok(None);
            };
            let image = image_row(write, &picture)?;
            connection.execute(
                "UPDATE artwork_offer
                 SET status = 'stored', image_id = ?4, updated_at_ms = ?5, rev = ?6
                 WHERE subject_kind = 'album_cover' AND entity_id = ?1 AND source = ?2
                   AND reference = ?3 AND status = 'pending'",
                (
                    release,
                    &of.picked.source,
                    &of.picked.asset,
                    image,
                    write.now_ms(),
                    write.rev(),
                ),
            )?;
            show_choice(write, release, &chosen.record.shows, Some(image))?;
            write.touch(InvalidationSet::ARTWORK);
            let art = connection.query_row(
                "SELECT public_uuid FROM image WHERE id = ?1",
                [image],
                |row| row.get("public_uuid"),
            )?;
            Ok(Some(Id::from_bytes(art).to_string()))
        })?;
        art.map(|art| art.parse().map_err(|_| Error::Corrupt("a picture's ID")))
            .transpose()
    }
}

/// Whether two choices show the same: none, or a source's same picture.
fn is_same(a: &Shows, b: &Shows) -> bool {
    match (a, b) {
        (Shows::None, Shows::None) => true,
        (Shows::Picture(a), Shows::Picture(b)) => (&a.source, &a.asset) == (&b.source, &b.asset),
        _ => false,
    }
}

/// The row of a decision about covers, and the choice that it is, or that it
/// withdrew.
fn decided(connection: &Connection, decision: Id) -> Result<(i64, Standing), Error> {
    let mut found = connection.prepare_cached(
        "SELECT d.id AS decision, c.id, c.public_uuid, c.record
         FROM curation_decision d JOIN curation_decision c ON c.id = coalesce(d.withdraws_id, d.id)
         WHERE d.public_uuid = ?1 AND c.kind = ?2",
    )?;
    let mut found = found.query((decision.as_bytes(), DecisionKind::CoverChoice.as_str()))?;
    let row = found.next()?;
    let row = row.ok_or(Error::NotFound("no such choice of a cover"))?;
    Ok((row.get("decision")?, Standing::read(row)?))
}

/// Whether a choice was made for any of these files after the decision of this row.
fn is_overtaken(connection: &Connection, decision: i64, files: &[i64]) -> Result<bool, Error> {
    let mut later = connection.prepare_cached(
        "SELECT id, public_uuid, record FROM curation_decision WHERE kind = ?1 AND id > ?2",
    )?;
    let mut later = later.query((DecisionKind::CoverChoice.as_str(), decision))?;
    while let Some(row) = later.next()? {
        if Standing::read(row)?.shares_a_file(files) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_standing(connection: &Connection, choice: i64) -> Result<bool, Error> {
    let sql =
        "SELECT NOT EXISTS (SELECT 1 FROM curation_decision WHERE withdraws_id = ?1) AS is_so";
    Ok(connection.query_row(sql, [choice], |row| row.get("is_so"))?)
}

/// What the write that made a choice withdrew for it, the oldest first.
fn withdrawn_with(connection: &Connection, choice: i64) -> Result<Vec<Record>, Error> {
    let mut before = connection.prepare_cached(
        "SELECT c.id, c.public_uuid, c.record
         FROM curation_decision made
         JOIN curation_decision w ON w.rev = made.rev AND w.kind = 'withdraw'
         JOIN curation_decision c ON c.id = w.withdraws_id AND c.kind = made.kind
         WHERE made.id = ?1 ORDER BY c.id",
    )?;
    let mut rows = before.query([choice])?;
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
        let bare = PickedCover {
            source: "tin".to_owned(),
            asset: "7".to_owned(),
            address: "https://tin.example/7".to_owned(),
            credit: None,
            link: None,
            hash: None,
            width: None,
            height: None,
            found_by: None,
            edition_unsure: false,
        };
        let whole = PickedCover {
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
        let none_json = json!({"items": [4, 9], "releaseId": 7, "choice": "none"});
        for (shows, over, json) in [
            (Shows::Picture(whole), over, whole_json),
            (Shows::Picture(bare), None, bare_json),
            (Shows::None, None, none_json),
        ] {
            let record = Record {
                items: vec![4, 9],
                release_id: 7,
                shows,
                over,
            };
            assert_eq!(serde_json::to_value(&record).unwrap(), json);
            assert_eq!(serde_json::from_value::<Record>(json).unwrap(), record);
        }
    }
}
