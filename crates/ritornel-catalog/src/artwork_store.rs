//! Covers from online services, as `library.db` stores them: what each source
//! said when it was asked, the pictures it offered, and which of them shows. The
//! server asks the sources, and [`Covers`](crate::covers::Covers) has the
//! bytes. See docs/internals/artwork.md.

use std::collections::{BTreeSet, HashSet};

use ritornel_domain::artwork::KeyKind;
use ritornel_domain::identify::Identifier;
use ritornel_store::{InvalidationSet, WriteScope};
use rusqlite::{Connection, OptionalExtension, named_params};

use crate::covers::{FetchedPicture, image_row};
use crate::curation_store::release_row;
use crate::identification::public_id;
use crate::library_store::Write;
use crate::match_row::match_in_force;
use crate::{Catalog, Error, Id, WriteRequest};

/// The BLAKE3 hash of a picture's bytes: its `image.content_hash`.
pub(crate) type ContentHash = [u8; 32];

/// What a source was asked by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskedBy {
    /// The key of the source.
    pub source: String,
    /// What kind of key it was asked by.
    pub kind: KeyKind,
    /// The key itself: an ID, a barcode or names.
    pub value: String,
}

/// What a source said when it was asked for a release's covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverAnswer {
    /// The release of the library.
    pub release: Id,
    /// What the source was asked by.
    pub by: AskedBy,
    /// What the release was matched to, for a key that
    /// [comes from its match](KeyKind::depends_on_match) and no other. The answer
    /// goes when that match is refused.
    pub matched: Option<Identifier>,
    /// Whether the key names a release that is all cassettes.
    pub cassette_only: bool,
    /// The covers that it has, in its own order. None is an answer.
    pub offers: Vec<CoverOffer>,
}

/// A cover that a source has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverOffer {
    /// The source's own name for this one picture.
    pub reference: String,
    /// Where it is downloaded from, if that is known.
    pub address: Option<String>,
    /// How many pixels wide and high the source says that it is, if it says.
    pub size: Option<(u32, u32)>,
    /// The line to show with it and the page that it links to, where the source
    /// asks for that.
    pub credit: Option<(String, String)>,
}

/// Which offer is meant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferId {
    /// The release of the library.
    pub release: Id,
    /// What the source was asked by.
    pub by: AskedBy,
    /// The source's own name for the picture.
    pub reference: String,
}

/// Clears what shows for a release where no stored offer has it any more, and
/// else says of it what those that do say. An offer that was found by a match
/// counts only while that match is in force, and what a listener picked is left as
/// it is. Nothing takes the place of a cover here:
/// [`CoverPolicy`](ritornel_domain::artwork::CoverPolicy) picks the next cover,
/// and [`Covers`](crate::covers::Covers) knows whether its bytes are held. Says
/// whether anything changed.
fn settle(write: &Write<'_>, release: i64) -> Result<bool, Error> {
    let connection = write.connection();
    let (edition, album) = match_in_force(connection, release)?
        .map(|of| (of.edition, of.album))
        .unwrap_or_default();
    let (edition_scheme, edition) = edition.map(|id| (id.scheme, id.value)).unzip();
    let (album_scheme, album) = album.map(|id| (id.scheme, id.value)).unzip();
    let offers = "FROM artwork_offer o
         JOIN artwork_lookup l USING (subject_kind, subject_key, source, key_kind, lookup_key)
         WHERE o.subject_kind = d.subject_kind AND o.entity_id = d.entity_id
           AND (o.image_id, o.source, o.reference) = (d.image_id, d.source, d.reference)
           AND (l.match_scheme IS NULL OR (l.match_scheme, l.match_value) IN (
             VALUES (:edition_scheme, :edition), (:album_scheme, :album)))";
    let said = format!("(SELECT min(o.edition_unsure), o.credit_line, o.credit_url {offers})");
    let shows = "d.subject_kind = 'album_cover' AND d.entity_id = :release
           AND d.image_id IS NOT NULL AND d.override_own = 0";
    let cleared = connection.execute(
        &format!(
            "DELETE FROM artwork_display AS d
             WHERE {shows} AND NOT EXISTS (SELECT 1 {offers})"
        ),
        named_params! {
            ":release": release, ":edition_scheme": edition_scheme, ":edition": edition,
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
            ":release": release, ":edition_scheme": edition_scheme, ":edition": edition,
            ":album_scheme": album_scheme, ":album": album, ":rev": write.rev(),
        },
    )?;
    Ok(cleared + updated > 0)
}

/// Deletes the pictures of these rows that nothing in the library has any more.
fn prune(connection: &Connection, images: &BTreeSet<i64>) -> Result<(), Error> {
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
) -> Result<(), Error> {
    let connection = write.connection();
    let (mut images, mut gone) = (BTreeSet::new(), 0);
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
        gone += connection.execute(
            "DELETE FROM artwork_lookup
             WHERE entity_id = ?1 AND match_scheme = ?2 AND match_value = ?3",
            of,
        )?;
    }
    if settle(write, release)? || gone > 0 {
        write.touch(InvalidationSet::ARTWORK);
    }
    prune(connection, &images)
}

/// The row of an offer in this state.
fn offer_row(connection: &Connection, of: &OfferId, status: &str) -> Result<Option<i64>, Error> {
    let release = release_row(connection, of.release)?;
    let row = connection
        .prepare_cached(
            "SELECT rowid AS row FROM artwork_offer
             WHERE subject_kind = 'album_cover' AND entity_id = ?1 AND source = ?2
               AND key_kind = ?3 AND lookup_key = ?4 AND reference = ?5 AND status = ?6",
        )?
        .query_row(
            (
                release,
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

/// Writes an answer in place of the one that this key had. An offer that is in
/// both keeps its picture.
fn write_answer(write: &Write<'_>, answer: &CoverAnswer) -> Result<(), Error> {
    let (connection, rev, now) = (write.connection(), write.rev(), write.now_ms());
    let release = release_row(connection, answer.release)?;
    let subject = public_id(connection, release)?.to_string();
    let CoverAnswer { by, matched, .. } = answer;
    let kind = by.kind.name();
    let (scheme, value) = matched.as_ref().map(|of| (&of.scheme, &of.value)).unzip();
    let outcome = if answer.offers.is_empty() {
        "not_there"
    } else {
        "there"
    };
    connection.execute(
        "INSERT INTO artwork_lookup
           (subject_kind, subject_key, entity_id, source, key_kind, lookup_key, outcome,
            match_scheme, match_value, asked_at_ms, rev)
         VALUES ('album_cover', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT (subject_kind, subject_key, source, key_kind, lookup_key) DO UPDATE SET
           outcome = excluded.outcome, match_scheme = excluded.match_scheme,
           match_value = excluded.match_value, asked_at_ms = excluded.asked_at_ms,
           rev = excluded.rev",
        (
            &subject, release, &by.source, kind, &by.value, outcome, scheme, value, now, rev,
        ),
    )?;
    let mut offered = connection.prepare_cached(
        "INSERT INTO artwork_offer
           (subject_kind, subject_key, entity_id, source, key_kind, lookup_key, reference,
            source_order, address, width, height, credit_line, credit_url, edition_unsure,
            cassette_only, status, updated_at_ms, rev)
         VALUES ('album_cover', :subject, :release, :source, :kind, :key, :reference, :order,
                 :address, :width, :height, :line, :url, :unsure, :cassette, 'pending', :now, :rev)
         ON CONFLICT (subject_kind, subject_key, source, key_kind, lookup_key, reference)
         DO UPDATE SET
           source_order = excluded.source_order, address = excluded.address,
           width = excluded.width, height = excluded.height,
           credit_line = excluded.credit_line, credit_url = excluded.credit_url,
           cassette_only = excluded.cassette_only, updated_at_ms = excluded.updated_at_ms,
           rev = excluded.rev",
    )?;
    for (order, offer) in (0_i64..).zip(&answer.offers) {
        let (width, height) = offer.size.unzip();
        let (line, url) = offer.credit.as_ref().map(|(line, url)| (line, url)).unzip();
        offered.execute(named_params! {
            ":subject": subject, ":release": release, ":source": by.source, ":kind": kind,
            ":key": by.value, ":reference": offer.reference, ":order": order,
            ":address": offer.address, ":width": width, ":height": height, ":line": line,
            ":url": url, ":unsure": by.kind.is_edition_unsure(),
            ":cassette": answer.cassette_only, ":now": now, ":rev": rev,
        })?;
    }
    let references: Vec<_> = answer.offers.iter().map(|offer| &offer.reference).collect();
    let mut images = BTreeSet::new();
    let mut gone = connection.prepare_cached(
        "DELETE FROM artwork_offer
         WHERE subject_kind = 'album_cover' AND subject_key = ?1 AND source = ?2
           AND key_kind = ?3 AND lookup_key = ?4
           AND reference NOT IN (SELECT value FROM json_each(?5))
         RETURNING image_id",
    )?;
    let references = serde_json::to_string(&references)?;
    let of = (&subject, &by.source, kind, &by.value, &references);
    for image in gone.query_map(of, |row| row.get::<_, Option<i64>>("image_id"))? {
        images.extend(image?);
    }
    settle(write, release)?;
    prune(connection, &images)
}

impl Catalog {
    /// Runs `work` as one write of what is stored of covers, and tells it as
    /// [`InvalidationSet::ARTWORK`]. The catalog reads none of it, so its revision
    /// stays. `None` where `work` found nothing to change, and nothing is written.
    fn write_artwork(
        &self,
        work: impl FnOnce(&Write<'_>) -> Result<Option<String>, Error> + Send + 'static,
    ) -> Result<Option<String>, Error> {
        let request = WriteRequest {
            method: "library.artwork",
            command: None,
            client: None,
        };
        let scoped = request
            .scoped(WriteScope::NonCatalog, InvalidationSet::ARTWORK)
            .search_when_marked();
        match self.write(scoped, |write| work(write)?.ok_or(Error::Unchanged)) {
            Ok(written) => Ok(Some(written.result_json)),
            Err(Error::Unchanged) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Stores what a source said about a release's covers, in place of what it
    /// said by the same key before.
    pub fn store_cover_answer(&self, answer: CoverAnswer) -> Result<(), Error> {
        if answer.matched.is_some() != answer.by.kind.depends_on_match() {
            return Err(Error::Invalid(
                "a cover's key names a match when it comes from one, and only then",
            ));
        }
        self.write_artwork(move |write| {
            write_answer(write, &answer)?;
            Ok(Some(String::new()))
        })?;
        Ok(())
    }

    /// Stores that the cache holds the picture of an offer, and gives the
    /// picture's ID. `None` when the offer is not waiting for one: its match may
    /// have been refused while the picture was on its way.
    pub(crate) fn store_offered_picture(
        &self,
        of: OfferId,
        picture: &FetchedPicture,
    ) -> Result<Option<Id>, Error> {
        let picture = picture.facts().clone();
        let art = self.write_artwork(move |write| {
            let connection = write.connection();
            let Some(offer) = offer_row(connection, &of, "pending")? else {
                return Ok(None);
            };
            let image = image_row(write, &picture)?;
            connection.execute(
                "UPDATE artwork_offer
                 SET status = 'stored', image_id = ?2, updated_at_ms = ?3, rev = ?4
                 WHERE rowid = ?1",
                (offer, image, write.now_ms(), write.rev()),
            )?;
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

    /// Has a stored offer show for its release, unless a listener said what does.
    /// Says whether it shows. Nothing is written where it did already.
    pub(crate) fn show_offer(&self, of: OfferId) -> Result<bool, Error> {
        let offer = of.clone();
        self.write_artwork(move |write| {
            let connection = write.connection();
            let Some(offer) = offer_row(connection, &offer, "stored")? else {
                return Ok(None);
            };
            let changed = connection.execute(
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
                             excluded.edition_unsure, excluded.credit_line, excluded.credit_url)",
                (offer, write.now_ms(), write.rev()),
            )?;
            Ok((changed > 0).then(String::new))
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

    /// Takes these pictures from every offer and release that has them, in one
    /// write: the cache does not hold them any more. The offers can be downloaded
    /// again. What sources said stays.
    pub(crate) fn forget_pictures(&self, lost: Vec<ContentHash>) -> Result<(), Error> {
        self.write_artwork(move |write| {
            let connection = write.connection();
            let (mut images, mut changed) = (BTreeSet::new(), 0);
            for hash in &lost {
                let image: Option<i64> = connection
                    .prepare_cached("SELECT id FROM image WHERE content_hash = ?1")?
                    .query_row([hash], |row| row.get("id"))
                    .optional()?;
                let Some(image) = image else { continue };
                changed += connection
                    .execute("DELETE FROM artwork_display WHERE image_id = ?1", [image])?;
                changed += connection.execute(
                    "UPDATE artwork_offer
                     SET status = 'pending', image_id = NULL, updated_at_ms = ?2, rev = ?3
                     WHERE image_id = ?1",
                    (image, write.now_ms(), write.rev()),
                )?;
                images.insert(image);
            }
            prune(connection, &images)?;
            Ok((changed > 0).then(String::new))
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
                       AND (EXISTS (SELECT 1 FROM artwork_display WHERE image_id = p.id)
                         OR EXISTS (SELECT 1 FROM artwork_offer WHERE image_id = p.id))",
                )?
                .query_row([art.as_bytes()], |row| row.get("content_hash"))
                .optional()?;
            Ok(hash)
        })
    }

    /// The pictures that show, and with `offered` those of every offer as well.
    pub(crate) fn fetched_pictures(&self, offered: bool) -> Result<HashSet<ContentHash>, Error> {
        self.read(|connection| {
            let mut statement = connection.prepare_cached(
                "SELECT p.content_hash FROM image p WHERE p.id IN (
                   SELECT image_id FROM artwork_display WHERE image_id IS NOT NULL
                   UNION SELECT image_id FROM artwork_offer WHERE ?1 AND image_id IS NOT NULL)",
            )?;
            let hashes = statement.query_map([offered], |row| row.get("content_hash"))?;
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
