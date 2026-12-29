//! What online services say about who made each album: their replies as they
//! were read, and which editions each album's credits are taken from. Both go
//! by the services' own IDs, and nothing that is made from them is stored.
//! See "What is stored" in docs/internals/album-credits.md.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

use ritornel_contract::{AlbumRef, Identification, IdentificationOutcome};
use ritornel_domain::credits::PersonSignals;
use ritornel_domain::identify::{Identifier, Summary};
use ritornel_store::{InvalidationSet, WriteScope, cold, list_catalog_revisions, small_own_cover};
use rusqlite::{Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use crate::artist_ids::ArtistReader;
use crate::artwork_store::{
    ARTIST, CoverMatch, PersonId, PersonPortraits, StoredLinks, artist_links, hide_person,
    person_portraits,
};
use crate::connections::Connections;
use crate::identification::{Releases, public_id};
use crate::identification_store::{StoredDecision, decision_about};
use crate::library_store::Write;
use crate::list::pages::{group_and_release, tracks_of};
use crate::match_decisions::{by_hand, by_hand_about};
use crate::match_row::{RowReader, found};
use crate::resolver_task::rows;
use crate::{Catalog, Error, Id, SuggestedCovers, WriteRequest};

/// What the writes here are recorded as.
const METHOD: &str = "library.credit";

/// Something that a source is asked about: a release, or an album of which it
/// is to list the editions.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Subject {
    /// The key of the source.
    pub source: String,
    /// What it goes by.
    pub id: Identifier,
}

impl Subject {
    /// Whether these credits can identify the artists of a matched release.
    pub fn is_musicbrainz_release(&self) -> bool {
        self.source == "musicbrainz" && self.id.scheme == crate::artist_ids::RELEASE
    }
}

/// What a source said about one release, or that it can say nothing about an
/// album.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Document {
    /// What it is about. A release that the source has joined to another has
    /// its document under both IDs.
    pub of: Subject,
    /// The state that the source was in when it was last asked, which may be a
    /// later one than what was said is of. None for a live service.
    pub snapshot: Option<String>,
    /// The version of what made it: of the reader of the source's replies and of
    /// the format that documents are stored in.
    pub version: u32,
    /// What was said.
    pub said: Said,
}

/// What a service's reply came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Said {
    /// What was read, in the stored format.
    Found(String),
    /// There is no such thing.
    Absent,
    /// The reply came, and this version of the reader cannot read it.
    Unreadable,
}

impl Said {
    fn outcome(&self) -> &'static str {
        match self {
            Self::Found(_) => "found",
            Self::Absent => "absent",
            Self::Unreadable => UNREADABLE,
        }
    }
}

const UNREADABLE: &str = "unreadable";

/// The documents of one source that an album's credits are taken from, besides
/// that about the release it is matched to. It is stored once each of them was
/// asked for, so a page that goes by it never has a part of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// What they are about, in the order they were chosen.
    pub documents: Vec<Identifier>,
    /// Which of them the match's own release links to and was told to be the same
    /// album. The others come from a list of the album's editions, as all of them
    /// do where there is no such one. Its pictures may be the album's cover.
    pub linked: Option<Identifier>,
    /// What it was made under. The choice is made again under any other.
    pub basis: String,
}

/// A document of a choice, as it is stored.
#[derive(Serialize, Deserialize)]
struct Chosen {
    #[serde(flatten)]
    id: Identifier,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    linked: bool,
}

impl Choice {
    /// A choice from what is stored, or `None` when that cannot be read.
    fn read(documents: &str, basis: String) -> Option<Self> {
        let documents: Vec<Chosen> = serde_json::from_str(documents).ok()?;
        let linked = documents.iter().find(|of| of.linked);
        Some(Self {
            linked: linked.map(|of| of.id.clone()),
            documents: documents.into_iter().map(|of| of.id).collect(),
            basis,
        })
    }

    /// Its documents, to store.
    fn stored(&self) -> Result<String, Error> {
        let documents = self.documents.iter().map(|id| Chosen {
            id: id.clone(),
            linked: self.linked.as_ref() == Some(id),
        });
        Ok(serde_json::to_string(&documents.collect::<Vec<_>>())?)
    }
}

/// An album that credits are wanted of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Matched {
    /// The release at a service that it is matched to.
    pub to: Identifier,
    /// The release of the library. Of several that are one album, the one that
    /// comes first by the same.
    pub release: Id,
    /// Its title in the library.
    pub title: Option<String>,
    /// The choice that was made last for each source, by its key.
    pub choices: BTreeMap<String, Choice>,
    /// The last library revision that changed any of what is stored of it: what
    /// was said of its release, the choices, and their documents. 0 for nothing.
    pub rev: i64,
}

/// What was asked about something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Asked {
    /// The version of what asked last.
    pub version: u32,
    /// Whether anything was read of it, then or before.
    pub is_found: bool,
    /// Whether nothing of it could be read.
    pub is_unreadable: bool,
    /// The library revision that this was stored at.
    pub rev: i64,
}

/// The albums that credits are wanted of, and the documents that there are.
#[derive(Debug, Default)]
pub struct Credited {
    /// The albums, the most played first, and of those played alike the one that
    /// came into the library last.
    pub albums: Vec<Matched>,
    /// The releases that others are only [suggested](StoredDecision::is_held_as_part) to be
    /// discs of. Nothing is credited by them, but what a release has on each disc is wanted
    /// to put them together.
    pub parts: Vec<Matched>,
    /// What those are matched to that are on the wall without a cover, or with only a small
    /// one of their own, where no listener wants it so.
    pub artless: BTreeSet<Identifier>,
    /// The library revision and the catalog revision that this was read at.
    pub revisions: (u64, u64),
    /// What was asked about, each with a document.
    pub documents: BTreeMap<Subject, Asked>,
}

/// All that an album's credits are made from, as one read of the library found
/// it.
#[derive(Debug)]
pub struct CreditEvidence {
    /// The release of the library.
    pub release: Id,
    /// Its tracks in order, with their titles as they are now.
    pub tracks: Vec<(Id, Option<String>)>,
    /// Which album it is, as a page of `identification.list` has it.
    pub identification: Identification,
    /// The year that the album first came out, by its files.
    pub first_year: Option<i32>,
    /// What there is by its match, if one is in force.
    pub matched: Option<MatchEvidence>,
    /// The library revision that this was read at.
    pub library_revision: u64,
}

/// What is stored of the release that an album is matched to.
#[derive(Debug)]
pub struct MatchEvidence {
    /// The album, with what was chosen for it.
    pub album: Matched,
    /// What each source said about the release, about what was chosen for it, and
    /// about what it links to.
    pub documents: BTreeMap<Subject, (Document, Asked)>,
    /// The sources that said any of it, that which goes before the others first.
    pub sources: Vec<String>,
}

/// What a release of the library is matched to, by its IDs at the service.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MatchIds {
    /// The release, unless it is matched to an album alone.
    pub edition: Option<Identifier>,
    /// The album of it, where that is known.
    pub album: Option<Identifier>,
}

impl MatchIds {
    /// What it goes by: the release, or else the album.
    pub fn to(&self) -> Option<&Identifier> {
        self.edition.as_ref().or(self.album.as_ref())
    }
}

impl From<Summary> for MatchIds {
    fn from(Summary { edition, album, .. }: Summary) -> Self {
        Self { edition, album }
    }
}

/// What each release of the library is matched to, by its row: the one a listener
/// chose, or else the one that was attached. A suggestion is no match, and
/// neither is what a listener refused. A release that is no more, or became
/// another, is not among them.
pub(crate) fn matches(connection: &Connection) -> Result<BTreeMap<i64, MatchIds>, Error> {
    let matches = cover_matches(connection, SuggestedCovers(false))?.into_iter();
    Ok(matches.map(|(release, of)| (release, of.ids)).collect())
}

/// What each release is [suggested](StoredDecision::is_held_as_part) to be a disc of,
/// where that is `wanted`, with what that rests on. A listener has neither refused it nor
/// chosen another, its files have the disc to the sector whatever was stored as the
/// reason, and by `stands` it would be attached otherwise.
pub(crate) fn held_parts(
    connection: &Connection,
    stands: impl Fn(&StoredDecision) -> bool,
    wanted: impl Fn(&MatchIds) -> bool,
) -> Result<BTreeMap<i64, MatchIds>, Error> {
    let mut parts = BTreeMap::new();
    for (row, of) in cover_matches(connection, SuggestedCovers(true))? {
        if of.is_suggested
            && wanted(&of.ids)
            && let Some((decision, _)) = decision_about(connection, row)?
            && decision.is_held_as_part()
            && stands(&decision)
        {
            let files = Releases::read_of(connection, Some(row))?;
            let evidence = files.evidence(public_id(connection, row)?);
            if evidence.is_some_and(|of| of.has_exact_discs()) {
                parts.insert(row, of.ids);
            }
        }
    }
    Ok(parts)
}

/// The same with what is only suggested, where covers are looked for by that.
pub(crate) fn cover_matches(
    connection: &Connection,
    SuggestedCovers(by_suggestion): SuggestedCovers,
) -> Result<BTreeMap<i64, CoverMatch>, Error> {
    let by_hand = by_hand(connection)?;
    let mut found = connection.prepare_cached(
        "SELECT release_id, outcome = 'suggested' AS is_suggested,
                edition_scheme, edition_value, album_scheme, album_value
         FROM release_identification
         WHERE outcome = 'attached' OR (?1 AND outcome = 'suggested')",
    )?;
    let found = found.query_map([by_suggestion], |row| {
        let id = |scheme, value| -> rusqlite::Result<Option<Identifier>> {
            let (scheme, value): (Option<_>, Option<_>) = (row.get(scheme)?, row.get(value)?);
            Ok(scheme
                .zip(value)
                .map(|(scheme, value)| Identifier { scheme, value }))
        };
        let ids = MatchIds {
            edition: id("edition_scheme", "edition_value")?,
            album: id("album_scheme", "album_value")?,
        };
        Ok((row.get("release_id")?, row.get("is_suggested")?, ids))
    })?;
    let mut matches: BTreeMap<i64, CoverMatch> = BTreeMap::new();
    for found in found {
        let (release, is_suggested, ids) = found?;
        let refused = by_hand.get(&release).map(|on| on.refused());
        let is_refused = |id: &Identifier| refused.as_ref().is_some_and(|of| of.contains(id));
        if !ids.edition.iter().chain(&ids.album).any(is_refused) {
            matches.insert(release, CoverMatch { ids, is_suggested });
        }
    }
    for (release, on) in by_hand {
        if let Some(choice) = on.chosen {
            let chosen = CoverMatch {
                ids: choice.record.summary().into(),
                is_suggested: false,
            };
            matches.insert(release, chosen);
        }
    }
    let there: BTreeSet<i64> = rows(
        connection,
        "SELECT id FROM release WHERE id NOT IN (SELECT entity_id FROM entity_successor)",
        |row| row.get(0),
    )?
    .into_iter()
    .collect();
    matches.retain(|release, of| there.contains(release) && of.ids.to().is_some());
    Ok(matches)
}

/// The choices for one match, by source, each with the library revision that it
/// was stored at.
pub(crate) type Choices = BTreeMap<String, (Choice, i64)>;

/// The columns that `choice` reads.
const CHOICE: &str = "source, documents_json, basis, rev";

/// A choice, with its source. One that cannot be read counts as none, and is
/// made again.
fn choice(row: &Row<'_>) -> rusqlite::Result<Option<(String, (Choice, i64))>> {
    let documents: String = row.get("documents_json")?;
    let Some(choice) = Choice::read(&documents, row.get("basis")?) else {
        return Ok(None);
    };
    Ok(Some((row.get("source")?, (choice, row.get("rev")?))))
}

/// The choices that are stored, by match.
pub(crate) fn stored_choices(
    connection: &Connection,
) -> Result<BTreeMap<Identifier, Choices>, Error> {
    let stored = rows(
        connection,
        &format!("SELECT match_scheme, match_value, {CHOICE} FROM credit_album"),
        |row| {
            let (scheme, value) = (row.get("match_scheme")?, row.get("match_value")?);
            Ok((Identifier { scheme, value }, choice(row)?))
        },
    )?;
    let mut choices: BTreeMap<_, Choices> = BTreeMap::new();
    for (to, choice) in stored {
        choices.entry(to).or_default().extend(choice);
    }
    Ok(choices)
}

/// The columns that `asked` reads.
const ASKED: &str = "asked_version, outcome, rev";

/// SQL: whether the release `r` is on the wall without a cover, or with only a small one of
/// its own, where no listener wants it so.
pub(crate) const IS_ARTLESS: &str = concat!(
    "(tile_key IS NOT NULL AND (display_image_id IS NULL OR ",
    small_own_cover!("r"),
    ") AND NOT EXISTS (
        SELECT 1 FROM artwork_display d
        WHERE d.subject_kind = 'album_cover' AND d.entity_id = r.id))"
);

/// What was asked, by its document.
fn asked(row: &Row<'_>) -> rusqlite::Result<Asked> {
    let outcome: String = row.get("outcome")?;
    Ok(Asked {
        version: row.get("asked_version")?,
        is_found: outcome == "found",
        is_unreadable: outcome == UNREADABLE,
        rev: row.get("rev")?,
    })
}

/// One state of the library, as the credits of an album are read from it.
#[derive(Debug)]
pub struct CreditsSnapshot<'a> {
    connection: &'a Connection,
    artists: ArtistReader,
    connections: &'a Connections,
}

impl CreditsSnapshot<'_> {
    /// What the credits of an album are made from, or `None` when the library has
    /// no such album. `sources` are the keys of those that are known, that which goes
    /// before the others first. What any other said before counts after them. `links`
    /// reads what a release links to. `automatic_lookups` is as for
    /// [`Catalog::identifications`].
    pub fn evidence(
        &self,
        album: AlbumRef,
        automatic_lookups: bool,
        sources: &[&str],
        links: impl Fn(&Document) -> Vec<Identifier>,
    ) -> Result<Option<CreditEvidence>, Error> {
        let connection = self.connection;
        let Some((_, release)) = group_and_release(connection, album)? else {
            return Ok(None);
        };
        let on = by_hand_about(connection, release)?;
        let found = found(connection, release, &on)?;
        let row = RowReader::new(connection)?.read(release, found, on)?;
        let row = row.listed(connection, automatic_lookups, false)?;
        let is_match = matches!(
            row.outcome,
            IdentificationOutcome::Attached | IdentificationOutcome::Chosen
        );
        let matched = row.matched.as_ref().filter(|_| is_match);
        let matched = match matched.and_then(|of| of.id()) {
            None => None,
            Some(id) => {
                let to = Identifier {
                    scheme: id.scheme.clone(),
                    value: id.value.clone(),
                };
                let title = row.release.as_ref().and_then(|shown| shown.title.clone());
                let of = (row.release_id.into(), title);
                Some(match_evidence(connection, to, of, sources, links)?)
            }
        };
        let (library_revision, _) = list_catalog_revisions(connection)?;
        let first_year = connection
            .prepare_cached(
                "SELECT g.display_first_year FROM release r
                 JOIN release_group g ON g.id = r.release_group_id WHERE r.id = ?1",
            )?
            .query_row([release], |row| row.get("display_first_year"))?;
        Ok(Some(CreditEvidence {
            first_year,
            release: row.release_id.into(),
            tracks: tracks_of(connection, release)?
                .into_iter()
                .map(|(_, id, title)| (id, title))
                .collect(),
            identification: row,
            matched,
            library_revision,
        }))
    }

    /// What MusicBrainz said of these artists, each by their MusicBrainz ID. Those that
    /// it was not asked about are left out.
    pub fn artist_links(&self, mbids: &[&str]) -> Result<BTreeMap<String, StoredLinks>, Error> {
        artist_links(self.connection, ARTIST, mbids)
    }

    /// The portraits that show for these people. `may_have` says by what MusicBrainz
    /// said that somebody is whether they may have one.
    pub fn portraits(
        &self,
        people: &BTreeSet<PersonId>,
        may_have: impl Fn(&StoredLinks) -> bool,
    ) -> Result<PersonPortraits, Error> {
        person_portraits(self.connection, self.artists, people, may_have)
    }

    /// How well the rest of the library knows each of these people, who may go by several
    /// IDs, in the same order. Neither the album of `release` counts, nor any other by one
    /// of its artists.
    pub fn signals(
        &self,
        release: Id,
        people: &[BTreeSet<PersonId>],
    ) -> Result<Vec<PersonSignals>, Error> {
        let known = self.connections;
        known.of(self.connection, self.artists, release, people)
    }
}

impl Catalog {
    /// The albums that credits are wanted of, and what there is of them. `stands` is as for
    /// [`Catalog::set_parts`].
    pub fn credited(&self, stands: impl Fn(&StoredDecision) -> bool) -> Result<Credited, Error> {
        self.read_snapshot(|connection| {
            let mut matches = matches(connection)?;
            let mut held = held_parts(connection, stands, |_| true)?;
            let mut choices = stored_choices(connection)?;
            let documents = rows(
                connection,
                &format!("SELECT source, scheme, value, {ASKED} FROM credit_document"),
                |row| {
                    let (scheme, value) = (row.get(1)?, row.get(2)?);
                    let of = Subject {
                        source: row.get(0)?,
                        id: Identifier { scheme, value },
                    };
                    Ok((of, asked(row)?))
                },
            )?;
            let documents: BTreeMap<_, _> = documents.into_iter().collect();
            let sources: BTreeSet<&str> = documents.keys().map(|of| &*of.source).collect();
            let by_plays = rows(
                connection,
                &format!(
                    "SELECT id, public_uuid, display_title, {IS_ARTLESS} AS is_artless
                     FROM release r
                     ORDER BY plays DESC, added_at_ms DESC, id DESC"
                ),
                |row| {
                    let of = (Id::from_bytes(row.get(1)?), row.get(2)?);
                    Ok((row.get(0)?, of, row.get("is_artless")?))
                },
            )?;
            let mut albums: Vec<Matched> = Vec::new();
            let (mut known, mut artless) = (BTreeSet::new(), BTreeSet::new());
            let mut parts = Vec::new();
            for (row, of, is_artless) in by_plays {
                let part = held.remove(&row).and_then(|ids| ids.to().cloned());
                parts.extend(part.map(|to| (to, of.clone())));
                let Some(to) = matches.remove(&row).and_then(|ids| ids.to().cloned()) else {
                    continue;
                };
                if is_artless {
                    artless.insert(to.clone());
                }
                if known.insert(to.clone()) {
                    let choices = choices.remove(&to).unwrap_or_default();
                    albums.push(album_of(to, of, choices, &documents, &sources));
                }
            }
            parts.retain(|(to, _)| known.insert(to.clone()));
            let parts = parts.into_iter().map(|(to, of)| {
                let choices = choices.remove(&to).unwrap_or_default();
                album_of(to, of, choices, &documents, &sources)
            });
            Ok(Credited {
                parts: parts.collect(),
                albums,
                artless,
                revisions: list_catalog_revisions(connection)?,
                documents,
            })
        })
    }

    /// Runs `work` on one state of the library, so that an album's credits and the
    /// portraits in them belong to one revision.
    pub fn credits_snapshot<T>(
        &self,
        work: impl FnOnce(&CreditsSnapshot<'_>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let artists = self.artwork.artists;
        self.read_snapshot(|connection| {
            work(&CreditsSnapshot {
                connection,
                artists,
                connections: &self.connections,
            })
        })
    }

    /// [`CreditsSnapshot::evidence`], of the library as it is now.
    pub fn credit_evidence(
        &self,
        album: AlbumRef,
        automatic_lookups: bool,
        sources: &[&str],
        links: impl Fn(&Document) -> Vec<Identifier>,
    ) -> Result<Option<CreditEvidence>, Error> {
        self.credits_snapshot(|at| at.evidence(album, automatic_lookups, sources, links))
    }

    /// Whether any release of the library is matched to this one, or suggested to be a
    /// disc of it. `stands` is as for [`Catalog::set_parts`].
    pub fn is_matched_to(
        &self,
        to: &Identifier,
        stands: impl Fn(&StoredDecision) -> bool,
    ) -> Result<bool, Error> {
        self.read_snapshot(|connection| {
            let is_it = |of: &MatchIds| of.to() == Some(to);
            Ok(matches(connection)?.values().any(is_it)
                || !held_parts(connection, stands, is_it)?.is_empty())
        })
    }

    /// The document about this, if there is one.
    pub fn credit_document(&self, of: &Subject) -> Result<Option<Document>, Error> {
        let document = self.credit_document_as_asked(of)?;
        Ok(document.map(|(document, _)| document))
    }

    /// The same with what was asked for it, which is of one revision with it.
    pub fn credit_document_as_asked(
        &self,
        of: &Subject,
    ) -> Result<Option<(Document, Asked)>, Error> {
        self.read(|connection| document(connection, of))
    }

    /// Stores what sources said. What was read once stays, for as long as
    /// `is_readable` says that it still can be, until something else that can be
    /// read takes its place. Whatever was said besides, that it was asked is kept.
    pub fn store_credit_documents(
        &self,
        documents: Vec<Document>,
        is_readable: fn(&str) -> bool,
    ) -> Result<(), Error> {
        if documents.is_empty() {
            return Ok(());
        }
        let rules = self.artwork;
        self.write_credits(move |write| {
            write_documents(write, &documents, is_readable)?;
            let changed: BTreeSet<_> = documents
                .iter()
                .map(|doc| &doc.of)
                .filter(|of| of.is_musicbrainz_release())
                .map(|of| &of.id)
                .collect();
            if !changed.is_empty() {
                let matched = matches(write.connection())?;
                let releases = matched.into_iter().filter_map(|(row, ids)| {
                    changed.contains(ids.edition.as_ref()?).then_some(row)
                });
                crate::artwork_store::settle_artists(write, releases, rules)?;
            }
            Ok(())
        })
    }

    /// Stores what a source said that an artist is and links to. Where that is somebody
    /// who may have no portrait, as `hides` says, theirs shows no longer. `is_same` tells
    /// whether an album's credits go by the text before, which is empty where there was
    /// none, as by the new one.
    pub fn store_artist_document(
        &self,
        document: Document,
        hides: Option<PersonId>,
        is_same: fn(&str, &str) -> bool,
    ) -> Result<(), Error> {
        self.write_credits(move |write| {
            if let Said::Found(body) = &document.said
                && !is_same(&document_text(write.connection(), &document.of)?, body)
            {
                write.touch(InvalidationSet::CREDITS);
            }
            write_documents(write, &[document], |_| true)?;
            hides.map_or(Ok(()), |person| hide_person(write, person))
        })
    }

    /// Stores which documents of a source were chosen for the albums with this
    /// match, in place of the choice before. Its revision stays when they are the
    /// same, as nothing that is made from them changes. Nothing is stored, and it says so,
    /// where the document that it was `made_by` is not at that revision any more.
    pub fn store_credit_choice(
        &self,
        to: &Identifier,
        source: &str,
        choice: Choice,
        made_by: Option<(Subject, i64)>,
    ) -> Result<bool, Error> {
        let (to, source) = (to.clone(), source.to_owned());
        let stored = self.write_credits(move |write| {
            let connection = write.connection();
            if let Some((of, rev)) = made_by
                && document(connection, &of)?.is_none_or(|(_, asked)| asked.rev != rev)
            {
                return Err(Error::Unchanged);
            }
            connection
                .prepare_cached(
                    "INSERT INTO credit_album
                       (match_scheme, match_value, source, documents_json, basis, rev)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT DO UPDATE SET
                       rev = iif(documents_json = excluded.documents_json, rev, excluded.rev),
                       documents_json = excluded.documents_json, basis = excluded.basis",
                )?
                .execute((
                    &to.scheme,
                    &to.value,
                    &source,
                    choice.stored()?,
                    &choice.basis,
                    write.rev(),
                ))?;
            Ok(())
        });
        match stored {
            Ok(()) => Ok(true),
            Err(Error::Unchanged) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn write_credits(
        &self,
        work: impl FnOnce(&Write<'_>) -> Result<(), Error> + Send + 'static,
    ) -> Result<(), Error> {
        let request = WriteRequest {
            method: METHOD,
            command: None,
            client: None,
        };
        let scoped = request
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE)
            .search_when_marked();
        self.write(scoped, move |write| {
            work(write)?;
            Ok(String::new())
        })?;
        Ok(())
    }
}

/// Writes these documents: see [`Catalog::store_credit_documents`].
fn write_documents(
    write: &Write<'_>,
    documents: &[Document],
    is_readable: fn(&str) -> bool,
) -> Result<(), Error> {
    let connection = write.connection();
    for document in documents {
        let of = &document.of;
        let body = match &document.said {
            Said::Found(body) => Some(body),
            Said::Absent | Said::Unreadable => None,
        };
        if body.is_none() && is_found(connection, of, is_readable)? {
            connection
                .prepare_cached(
                    "UPDATE credit_document
                     SET asked_version = ?4, snapshot = ?5, rev = ?6
                     WHERE source = ?1 AND scheme = ?2 AND value = ?3",
                )?
                .execute((
                    &of.source,
                    &of.id.scheme,
                    &of.id.value,
                    document.version,
                    &document.snapshot,
                    write.rev(),
                ))?;
            continue;
        }
        connection
            .prepare_cached(
                "INSERT OR REPLACE INTO credit_document
                   (source, scheme, value, outcome, reader_version, asked_version,
                    snapshot, fetched_at_ms, rev, document_zstd)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7, ?8, zstd_compress(?9))",
            )?
            .execute((
                &of.source,
                &of.id.scheme,
                &of.id.value,
                document.said.outcome(),
                document.version,
                &document.snapshot,
                write.now_ms(),
                write.rev(),
                body,
            ))?;
    }
    Ok(())
}

/// Whether something that can still be read is stored about this.
fn is_found(
    connection: &Connection,
    of: &Subject,
    is_readable: fn(&str) -> bool,
) -> Result<bool, Error> {
    let stored = document(connection, of)?.map(|(document, _)| document.said);
    Ok(matches!(stored, Some(Said::Found(body)) if is_readable(&body)))
}

/// The text of a document. One that is damaged has none, which no reader takes
/// for a document: that is no failure of the database.
pub(crate) fn unpacked(packed: Vec<u8>) -> String {
    let text = cold::decode(&packed).ok();
    let text = text.and_then(|text| String::from_utf8(text).ok());
    text.unwrap_or_default()
}

/// The text of a document that was found, or none.
pub(crate) fn document_text(connection: &Connection, of: &Subject) -> Result<String, Error> {
    let packed = connection
        .prepare_cached(
            "SELECT document_zstd FROM credit_document
             WHERE source = ?1 AND scheme = ?2 AND value = ?3 AND outcome = 'found'",
        )?
        .query_row((&of.source, &of.id.scheme, &of.id.value), |row| {
            row.get("document_zstd")
        });
    Ok(packed.optional()?.map(unpacked).unwrap_or_default())
}

/// An album with the choices that were made for it, by the documents that there
/// are of these sources about its release, and about what was chosen.
fn album_of(
    to: Identifier,
    (release, title): (Id, Option<String>),
    choices: Choices,
    documents: &BTreeMap<Subject, Asked>,
    sources: &BTreeSet<&str>,
) -> Matched {
    let rev_of = |source: &str, id: &Identifier| {
        let of = Subject {
            source: source.to_owned(),
            id: id.clone(),
        };
        documents.get(&of).map(|of| of.rev)
    };
    let of_release = sources.iter().filter_map(|source| rev_of(source, &to));
    let of_choices = choices.iter().flat_map(|(source, (choice, rev))| {
        let chosen = choice.documents.iter();
        chosen.filter_map(|id| rev_of(source, id)).chain([*rev])
    });
    let rev = of_release.chain(of_choices).max();
    let choices = choices.into_iter();
    Matched {
        rev: rev.unwrap_or_default(),
        choices: choices
            .map(|(source, (choice, _))| (source, choice))
            .collect(),
        to,
        release,
        title,
    }
}

/// Reads by key what these sources and then any others have said about the release that
/// an album is matched to, and what was chosen for it.
fn match_evidence(
    connection: &Connection,
    to: Identifier,
    of: (Id, Option<String>),
    sources: &[&str],
    links: impl Fn(&Document) -> Vec<Identifier>,
) -> Result<MatchEvidence, Error> {
    let choices = connection
        .prepare_cached(&format!(
            "SELECT {CHOICE} FROM credit_album WHERE match_scheme = ?1 AND match_value = ?2"
        ))?
        .query_map((&to.scheme, &to.value), choice)?
        .collect::<Result<Vec<_>, _>>()?;
    let choices: Choices = choices.into_iter().flatten().collect();
    let others = connection
        .prepare_cached("SELECT source FROM credit_document WHERE scheme = ?1 AND value = ?2")?
        .query_map((&to.scheme, &to.value), |row| row.get("source"))?
        .collect::<Result<BTreeSet<String>, _>>()?;
    let mut sources: Vec<String> = sources.iter().map(|&source| source.to_owned()).collect();
    for other in others.into_iter().chain(choices.keys().cloned()) {
        if !sources.contains(&other) {
            sources.push(other);
        }
    }
    let mut documents = BTreeMap::new();
    let read = |documents: &mut BTreeMap<_, _>, source: &str, id: &Identifier| {
        let of = Subject {
            source: source.to_owned(),
            id: id.clone(),
        };
        if let Entry::Vacant(slot) = documents.entry(of)
            && let Some(found) = document(connection, slot.key())?
        {
            slot.insert(found);
        }
        Ok::<_, Error>(())
    };
    for source in &sources {
        read(&mut documents, source, &to)?;
    }
    let of_release = documents.values();
    let linked: Vec<Identifier> = of_release.flat_map(|(of, _)| links(of)).collect();
    for (source, (choice, _)) in &choices {
        for id in choice.documents.iter().chain(&linked) {
            read(&mut documents, source, id)?;
        }
    }
    let asked = documents.iter();
    let asked = asked.map(|(of, (_, asked))| (of.clone(), *asked)).collect();
    let keys = sources.iter().map(String::as_str).collect();
    Ok(MatchEvidence {
        album: album_of(to, of, choices, &asked, &keys),
        documents,
        sources,
    })
}

/// The document about this, and what was asked for it.
pub(crate) fn document(
    connection: &Connection,
    of: &Subject,
) -> Result<Option<(Document, Asked)>, Error> {
    let found = connection
        .prepare_cached(&format!(
            "SELECT snapshot, reader_version, {ASKED},
                    document_zstd
             FROM credit_document WHERE source = ?1 AND scheme = ?2 AND value = ?3"
        ))?
        .query_row((&of.source, &of.id.scheme, &of.id.value), |row| {
            let asked = asked(row)?;
            let document = Document {
                of: of.clone(),
                snapshot: row.get("snapshot")?,
                version: row.get("reader_version")?,
                said: match row.get("document_zstd")? {
                    Some(packed) => Said::Found(unpacked(packed)),
                    None if asked.is_unreadable => Said::Unreadable,
                    None => Said::Absent,
                },
            };
            Ok((document, asked))
        });
    Ok(found.optional()?)
}
