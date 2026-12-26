//! Covers from online services, as `library.db` stores them: what each source
//! said when it was asked, the pictures it offered, and which of them shows. The
//! server asks the sources, and [`Covers`](crate::covers::Covers) has the
//! bytes. See docs/internals/artwork.md.

use std::collections::{BTreeSet, HashSet};

use ritornel_domain::artwork::{KeyKind, Picture};
use ritornel_domain::identify::Identifier;
use ritornel_store::{InvalidationSet, WriteScope};
use rusqlite::{Connection, OptionalExtension, named_params};

use crate::artwork_decisions::project_choices;
use crate::covers::{FetchedPicture, HAS_A_FILE, image_id, image_row};
use crate::credit_store::{MatchIds, matches};
use crate::curation_store::release_row;
use crate::identification::public_id;
use crate::library_store::Write;
use crate::match_row::match_in_force;
use crate::resolver_task::rows;
use crate::{Catalog, Error, Id, WriteRequest};

/// The BLAKE3 hash of a picture's bytes: its `image.content_hash`.
pub(crate) type ContentHash = [u8; 32];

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

/// What a source said when it was asked for a release's covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtworkAnswer {
    /// The release of the library, as it was when the source was asked. Where the
    /// key [comes from its match](KeyKind::depends_on_match), the answer goes when
    /// that match is refused.
    pub of: SubjectState,
    /// What the source was asked by.
    pub by: AskedBy,
    /// Whether the key names a release that is all cassettes.
    pub cassette_only: bool,
    /// The covers that it has, in its own order. None is an answer.
    pub offers: Vec<ArtworkOffer>,
}

/// A cover that a source has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtworkOffer {
    /// The source's own name for this one picture.
    pub reference: String,
    /// Where it is downloaded from, if that is known.
    pub address: Option<String>,
    /// How many pixels wide and high the source says that it is, if it says.
    pub size: Option<(u32, u32)>,
    /// The line to show with it, where the source asks for one, and the page that
    /// it links to, if it has one. Neither is empty.
    pub credit: Option<(String, Option<String>)>,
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

/// A release of the library, as far as its covers are looked for by it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubjectState {
    /// The release.
    pub release: Id,
    /// Its artist, as the library shows it. May be empty.
    pub artist: String,
    /// Its title, as the library shows it. May be empty.
    pub title: String,
    /// Its match in force. It has no ID where there is none.
    pub matched: MatchIds,
    /// Whether its files have art of their own.
    pub has_own_art: bool,
}

/// An answer, as it is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredAnswer {
    /// What the source was asked by.
    pub by: AskedBy,
    /// When, in Unix milliseconds.
    pub asked_at_ms: i64,
    /// The covers that it has, in its own order, and how far the download of each
    /// is.
    pub offers: Vec<(ArtworkOffer, Picture)>,
}

/// A release, and all that is stored of its covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtworkRecord {
    /// The release.
    pub of: SubjectState,
    /// What sources said about it.
    pub answers: Vec<StoredAnswer>,
    /// The downloaded cover that shows: its source, and the source's name for it.
    pub shown: Option<(String, String)>,
    /// Whether a listener said what shows.
    pub is_chosen: bool,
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

/// The offers of a release that wait for the same download as the one of row `?1`: a
/// service may tell of one picture by several keys. One without an address waits for
/// none, and as NULL equals nothing it is not among them.
const SAME_PICTURE: &str = "status = 'pending'
    AND (subject_kind, subject_key, source, reference, address) IN (
      SELECT subject_kind, subject_key, source, reference, address
      FROM artwork_offer WHERE rowid = ?1)";

/// The release of this row, with its match.
fn subject(
    connection: &Connection,
    release: i64,
    matched: MatchIds,
) -> Result<SubjectState, Error> {
    let subject = connection
        .prepare_cached(
            "SELECT r.public_uuid, coalesce(c.display_text, '') AS artist,
                    coalesce(r.display_title, '') AS title,
                    r.display_image_id IS NOT NULL AS has_own_art
             FROM release r LEFT JOIN artist_credit c ON c.id = r.display_artist_credit_id
             WHERE r.id = ?1",
        )?
        .query_row([release], |row| {
            Ok(SubjectState {
                release: Id::from_bytes(row.get("public_uuid")?),
                artist: row.get("artist")?,
                title: row.get("title")?,
                matched,
                has_own_art: row.get("has_own_art")?,
            })
        })?;
    Ok(subject)
}

/// The same, whatever its match is now.
pub(crate) fn subject_now(connection: &Connection, release: i64) -> Result<SubjectState, Error> {
    let matched = match_in_force(connection, release)?.map(MatchIds::from);
    subject(connection, release, matched.unwrap_or_default())
}

/// Whether the release still is all that it was when a source was asked for its
/// covers, or a picture was asked for: its files have got no art since, and it has the
/// same names and match. What a listener chose meanwhile changes none of that.
fn is_still(connection: &Connection, album: &SubjectState) -> Result<bool, Error> {
    match release_row(connection, album.release) {
        Ok(row) => Ok(subject_now(connection, row)? == *album),
        Err(Error::NotFound(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// All that is stored of the covers of the release of this row.
pub(crate) fn record(
    connection: &Connection,
    row: i64,
    of: SubjectState,
) -> Result<ArtworkRecord, Error> {
    let mut answers: Vec<StoredAnswer> = Vec::new();
    let mut stored = connection.prepare_cached(
        "SELECT l.source, l.key_kind, l.lookup_key, l.asked_at_ms, o.reference, o.address,
                o.width, o.height, o.credit_line, o.credit_url, o.status
         FROM artwork_lookup l
         LEFT JOIN artwork_offer o USING (subject_kind, subject_key, source, key_kind, lookup_key)
         WHERE l.subject_kind = 'album_cover' AND l.subject_key = ?1
         ORDER BY l.source, l.key_kind, l.lookup_key, o.source_order",
    )?;
    let mut stored = stored.query([of.release.to_string()])?;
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
        let (_, picture) = status.ok_or(Error::Corrupt("the status of a cover's offer"))?;
        let picture = match picture {
            // There is nowhere to download it from.
            Picture::Pending if offer.address.is_none() => Picture::Dropped,
            picture => *picture,
        };
        if let Some(answer) = answers.last_mut() {
            answer.offers.push((offer, picture));
        }
    }
    let display = connection
        .prepare_cached(
            "SELECT override_own, source, reference FROM artwork_display
             WHERE subject_kind = 'album_cover' AND entity_id = ?1",
        )?
        .query_row([row], |row| {
            let shown: (Option<_>, Option<_>) = (row.get("source")?, row.get("reference")?);
            Ok((row.get("override_own")?, shown.0.zip(shown.1)))
        })
        .optional()?;
    let (is_chosen, shown) = display.unwrap_or_default();
    Ok(ArtworkRecord {
        of,
        answers,
        shown,
        is_chosen,
    })
}

/// Clears what shows for a release where no source offers it any more, and
/// else says of it what those that do say. An offer that was found by a match
/// counts only while that match is in force, and what a listener picked is left as
/// it is. Nothing takes the place of a cover here:
/// [`ArtworkPolicy`](ritornel_domain::artwork::ArtworkPolicy) picks the next cover,
/// and [`Covers`](crate::covers::Covers) knows whether its bytes are held.
pub(crate) fn settle(write: &Write<'_>, release: i64) -> Result<(), Error> {
    let connection = write.connection();
    let (edition, album) = match_in_force(connection, release)?
        .map(|of| (of.edition, of.album))
        .unwrap_or_default();
    let (edition_scheme, edition) = edition.map(|id| (id.scheme, id.value)).unzip();
    let (album_scheme, album) = album.map(|id| (id.scheme, id.value)).unzip();
    let offers = format!(
        "FROM artwork_offer o
         JOIN artwork_lookup l USING (subject_kind, subject_key, source, key_kind, lookup_key)
         WHERE o.subject_kind = d.subject_kind AND o.entity_id = d.entity_id
           AND o.key_kind <> '{PICKED}'
           AND (o.image_id, o.source, o.reference) = (d.image_id, d.source, d.reference)
           AND (l.match_scheme IS NULL OR (l.match_scheme, l.match_value) IN (
             VALUES (:edition_scheme, :edition), (:album_scheme, :album)))"
    );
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
    if cleared + updated > 0 {
        write.touch(InvalidationSet::ARTWORK);
    }
    Ok(())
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
    settle(write, release)?;
    prune(connection, &images)?;
    Ok(())
}

/// The row of an offer in this state.
pub(crate) fn offer_row(
    connection: &Connection,
    of: &OfferId,
    status: &str,
) -> Result<Option<i64>, Error> {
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

/// The row of an offer that waits for its picture, while the `album` is what it was
/// when the picture was asked for.
fn waiting_row(
    connection: &Connection,
    album: &SubjectState,
    of: &OfferId,
) -> Result<Option<i64>, Error> {
    if !is_still(connection, album)? {
        return Ok(None);
    }
    offer_row(connection, of, "pending")
}

/// Has the stored offer of this row show for its release, unless a listener said
/// what does. Says whether that changed anything.
pub(crate) fn show(write: &Write<'_>, offer: i64) -> Result<bool, Error> {
    let changed = write.connection().execute(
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
    if changed > 0 {
        write.touch(InvalidationSet::ARTWORK);
    }
    Ok(changed > 0)
}

/// Writes an answer in place of the one that this key had. An offer that is in
/// both keeps its picture.
fn write_answer(write: &Write<'_>, answer: &ArtworkAnswer) -> Result<(), Error> {
    let (connection, rev, now) = (write.connection(), write.rev(), write.now_ms());
    let release = release_row(connection, answer.of.release)?;
    let subject = public_id(connection, release)?.to_string();
    let by = &answer.by;
    let kind = by.kind.name();
    // By the release where there is one, also for what its album found: a refusal
    // always names that, and may not know of the album.
    let matched = answer.of.matched.to();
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
        let (line, url) = offer.credit.clone().unzip();
        offered.execute(named_params! {
            ":subject": subject, ":release": release, ":source": by.source, ":kind": kind,
            ":key": by.value, ":reference": offer.reference, ":order": order,
            ":address": offer.address, ":width": width, ":height": height, ":line": line,
            ":url": url, ":unsure": by.kind.is_edition_unsure(),
            ":cassette": answer.cassette_only, ":now": now, ":rev": rev,
        })?;
    }
    // What another key found already is not downloaded again.
    connection.execute(
        "UPDATE artwork_offer AS o SET (status, image_id) = (s.status, s.image_id)
         FROM artwork_offer s
         WHERE (o.subject_kind, o.subject_key, o.source, o.key_kind, o.lookup_key)
             = ('album_cover', ?1, ?2, ?3, ?4)
           AND o.status = 'pending' AND s.status <> 'pending'
           AND (s.subject_kind, s.subject_key, s.source, s.reference)
             = (o.subject_kind, o.subject_key, o.source, o.reference)
           AND s.address IS o.address",
        (&subject, &by.source, kind, &by.value),
    )?;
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
    prune(connection, &images)?;
    Ok(())
}

impl Catalog {
    /// Runs `work` as one write of what is stored of covers. It says itself where
    /// that changes which one shows, as [`InvalidationSet::ARTWORK`]. The catalog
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

    /// The releases that a cover is wanted for, with what is stored of each: the
    /// most played first, and of those played alike the one that came into the
    /// library last. Those that have art of their own, or that a listener said what
    /// shows for, are left out.
    pub fn artwork_wanted(&self) -> Result<Vec<ArtworkRecord>, Error> {
        self.read_snapshot(|connection| {
            let mut matches = matches(connection)?;
            let wanted: Vec<i64> = rows(
                connection,
                "SELECT r.id FROM release r
                 WHERE tile_key IS NOT NULL AND display_image_id IS NULL
                   AND NOT EXISTS (
                     SELECT 1 FROM artwork_display d
                     WHERE d.subject_kind = 'album_cover' AND d.entity_id = r.id
                       AND d.override_own = 1)
                 ORDER BY plays DESC, added_at_ms DESC, id DESC",
                |row| row.get("id"),
            )?;
            let mut records = Vec::new();
            for row in wanted {
                let of = subject(connection, row, matches.remove(&row).unwrap_or_default())?;
                records.push(record(connection, row, of)?);
            }
            Ok(records)
        })
    }

    /// One release, with what is stored of its covers. `None` when there is no such
    /// release.
    pub fn artwork_record(&self, release: Id) -> Result<Option<ArtworkRecord>, Error> {
        self.read_snapshot(|connection| {
            let row = match release_row(connection, release) {
                Ok(row) => row,
                Err(Error::NotFound(_)) => return Ok(None),
                Err(error) => return Err(error),
            };
            let of = subject_now(connection, row)?;
            record(connection, row, of).map(Some)
        })
    }

    /// Stores what a source said about a release's covers, in place of what it
    /// said by the same key before. Says whether it does: not when the release is
    /// anything else by now than when the source was asked.
    pub fn store_artwork_answer(&self, answer: ArtworkAnswer) -> Result<bool, Error> {
        if answer.by.kind.depends_on_match() && answer.of.matched.to().is_none() {
            return Err(Error::Invalid(
                "a cover's key comes from a match, and there is none",
            ));
        }
        let stored = self.write_artwork(move |write| {
            if !is_still(write.connection(), &answer.of)? {
                return Ok(None);
            }
            write_answer(write, &answer)?;
            Ok(Some(String::new()))
        })?;
        Ok(stored.is_some())
    }

    /// Marks an offer that waits for its picture as one that can never be used, with
    /// every other of the same picture, unless the `album` is anything else by now
    /// than when the picture was asked for.
    pub fn drop_offer(&self, album: SubjectState, of: OfferId) -> Result<(), Error> {
        self.write_artwork(move |write| {
            let connection = write.connection();
            let Some(offer) = waiting_row(connection, &album, &of)? else {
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

    /// Has the downloaded cover of a release show no longer, if it still is this
    /// one of this source, and no listener picked it.
    pub fn hide_artwork(
        &self,
        release: Id,
        (source, reference): (String, String),
    ) -> Result<(), Error> {
        self.write_artwork(move |write| {
            let connection = write.connection();
            let release = release_row(connection, release)?;
            let hidden = connection.execute(
                "DELETE FROM artwork_display
                 WHERE subject_kind = 'album_cover' AND entity_id = ?1 AND override_own = 0
                   AND source = ?2 AND reference = ?3",
                (release, &source, &reference),
            )?;
            if hidden == 0 {
                return Ok(None);
            }
            write.touch(InvalidationSet::ARTWORK);
            Ok(Some(String::new()))
        })?;
        Ok(())
    }

    /// Stores that the cache holds the picture of an offer, and of every other that
    /// is the same one, and gives the picture's ID. `None` when the offer is not
    /// waiting for one, or the `album` is anything else by now than when it was asked
    /// for: its match may have been refused while the picture was on its way, or its
    /// files got one.
    pub(crate) fn store_offered_picture(
        &self,
        album: SubjectState,
        of: OfferId,
        picture: &FetchedPicture,
    ) -> Result<Option<Id>, Error> {
        let picture = picture.facts().clone();
        let art = self.write_artwork(move |write| {
            let connection = write.connection();
            let Some(offer) = waiting_row(connection, &album, &of)? else {
                return Ok(None);
            };
            let image = image_row(write, &picture)?;
            let stored = connection.execute(
                &format!(
                    "UPDATE artwork_offer
                     SET status = 'stored', image_id = ?4, updated_at_ms = ?2, rev = ?3
                     WHERE {SAME_PICTURE}"
                ),
                (offer, write.now_ms(), write.rev(), image),
            )?;
            if stored == 0 {
                return Ok(None);
            }
            // The listener may have picked it before it was downloaded.
            project_choices(write)?;
            Ok(Some(image_id(connection, image)?.to_string()))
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
            Ok(show(write, offer)?.then(String::new))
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
    /// again, and a release whose picture a listener picked shows none until then,
    /// unless a file of the library has the same one to serve: the pick keeps it, as
    /// its record may not say which bytes it is. What sources said stays.
    pub(crate) fn forget_pictures(&self, lost: Vec<ContentHash>) -> Result<(), Error> {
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
                let hidden = connection.execute(
                    "DELETE FROM artwork_display WHERE image_id = ?1 AND override_own = 0",
                    [image],
                )?;
                if hidden > 0 {
                    write.touch(InvalidationSet::ARTWORK);
                }
                connection.execute(
                    "UPDATE artwork_offer
                     SET status = 'pending', image_id = NULL, updated_at_ms = ?2, rev = ?3
                     WHERE image_id = ?1 AND key_kind <> ?4",
                    (image, write.now_ms(), write.rev(), PICKED),
                )?;
                images.insert(image);
            }
            project_choices(write)?;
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
                       AND (EXISTS (SELECT 1 FROM artwork_display WHERE image_id = p.id)
                         OR EXISTS (SELECT 1 FROM artwork_offer WHERE image_id = p.id))",
                )?
                .query_row([art.as_bytes()], |row| row.get("content_hash"))
                .optional()?;
            Ok(hash)
        })
    }

    /// The pictures that show or that a listener picked, also where that waits, and with
    /// `offered` those of every offer as well.
    pub(crate) fn fetched_pictures(&self, offered: bool) -> Result<HashSet<ContentHash>, Error> {
        self.read(|connection| {
            let mut statement = connection.prepare_cached(
                "SELECT p.content_hash FROM image p WHERE p.id IN (
                   SELECT image_id FROM artwork_display WHERE image_id IS NOT NULL
                   UNION SELECT image_id FROM artwork_offer
                   WHERE (?1 OR key_kind = ?2) AND image_id IS NOT NULL)",
            )?;
            let hashes = statement.query_map((offered, PICKED), |row| row.get("content_hash"))?;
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
