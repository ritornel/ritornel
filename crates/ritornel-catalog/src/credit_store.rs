//! What online services say about who made each album: their replies as they
//! were read, and which editions each album's credits are taken from. Both go
//! by the services' own IDs, and nothing that is made from them is stored.
//! See "What is stored" in docs/internals/album-credits.md.

use std::collections::{BTreeMap, BTreeSet};

use ritornel_domain::identify::Identifier;
use ritornel_store::{InvalidationSet, WriteScope, cold};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::library_store::Write;
use crate::match_decisions::by_hand;
use crate::resolver_task::rows;
use crate::{Catalog, Error, Id, WriteRequest};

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
    /// do where there is no such one. Nothing reads it yet.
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
}

/// What was asked about something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Asked {
    /// The version of what asked last.
    pub version: u32,
    /// Whether anything was read of it, then or before.
    pub is_found: bool,
    /// The library revision that this was stored at.
    pub rev: i64,
}

/// The albums that credits are wanted of, and the documents that there are.
#[derive(Debug, Default)]
pub struct Credited {
    /// The albums, the most played first, and of those played alike the one that
    /// came into the library last.
    pub albums: Vec<Matched>,
    /// What was asked about, each with a document.
    pub documents: BTreeMap<Subject, Asked>,
}

/// The release at a service that each release of the library is matched to, by
/// its row: the one a listener chose, or else the one that was attached. A
/// suggestion is no match, and neither is what a listener refused. A release
/// that is no more, or became another, is not among them.
fn matches(connection: &Connection) -> Result<BTreeMap<i64, Identifier>, Error> {
    let by_hand = by_hand(connection)?;
    let mut matches: BTreeMap<i64, Identifier> = BTreeMap::new();
    for (release, edition, album) in rows(
        connection,
        "SELECT release_id, edition_scheme, edition_value, album_scheme, album_value
         FROM release_identification WHERE outcome = 'attached'",
        |row| {
            let id = |scheme, value| -> rusqlite::Result<Option<Identifier>> {
                let (scheme, value): (Option<_>, Option<_>) = (row.get(scheme)?, row.get(value)?);
                Ok(scheme
                    .zip(value)
                    .map(|(scheme, value)| Identifier { scheme, value }))
            };
            Ok((
                row.get("release_id")?,
                id("edition_scheme", "edition_value")?,
                id("album_scheme", "album_value")?,
            ))
        },
    )? {
        let refused = by_hand.get(&release).map(|on| on.refused());
        let is_refused = |id: &Identifier| refused.as_ref().is_some_and(|of| of.contains(id));
        let is_refused = edition.iter().chain(&album).any(is_refused);
        if let Some(to) = edition.or(album).filter(|_| !is_refused) {
            matches.insert(release, to);
        }
    }
    for (release, on) in by_hand {
        if let Some(choice) = on.chosen {
            matches.extend(
                choice
                    .record
                    .summary()
                    .id()
                    .cloned()
                    .map(|to| (release, to)),
            );
        }
    }
    let there: BTreeSet<i64> = rows(
        connection,
        "SELECT id FROM release WHERE id NOT IN (SELECT entity_id FROM entity_successor)",
        |row| row.get(0),
    )?
    .into_iter()
    .collect();
    matches.retain(|release, _| there.contains(release));
    Ok(matches)
}

/// The choices that were made for each release that albums are matched to, by
/// source. One that cannot be read counts as none, and is made again.
fn choices(
    connection: &Connection,
) -> Result<BTreeMap<Identifier, BTreeMap<String, Choice>>, Error> {
    let stored = rows(
        connection,
        "SELECT match_scheme, match_value, source, documents_json, basis FROM credit_album",
        |row| {
            let (scheme, value) = (row.get(0)?, row.get(1)?);
            let of = (Identifier { scheme, value }, row.get(2)?);
            Ok((of, row.get::<_, String>(3)?, row.get(4)?))
        },
    )?;
    let mut choices: BTreeMap<_, BTreeMap<_, _>> = BTreeMap::new();
    for ((to, source), documents, basis) in stored {
        if let Some(choice) = Choice::read(&documents, basis) {
            choices.entry(to).or_default().insert(source, choice);
        }
    }
    Ok(choices)
}

impl Catalog {
    /// The albums that credits are wanted of, and what there is of them.
    pub fn credited(&self) -> Result<Credited, Error> {
        self.read_snapshot(|connection| {
            let mut matches = matches(connection)?;
            let mut choices = choices(connection)?;
            let by_plays = rows(
                connection,
                "SELECT id, public_uuid, display_title FROM release
                 ORDER BY plays DESC, added_at_ms DESC, id DESC",
                |row| Ok((row.get(0)?, Id::from_bytes(row.get(1)?), row.get(2)?)),
            )?;
            let mut albums: Vec<Matched> = Vec::new();
            let mut known = BTreeSet::new();
            for (row, release, title) in by_plays {
                let Some(to) = matches.remove(&row) else {
                    continue;
                };
                if known.insert(to.clone()) {
                    albums.push(Matched {
                        choices: choices.remove(&to).unwrap_or_default(),
                        to,
                        release,
                        title,
                    });
                }
            }
            let documents = rows(
                connection,
                "SELECT source, scheme, value, asked_version, outcome = 'found', rev
                 FROM credit_document",
                |row| {
                    let (scheme, value) = (row.get(1)?, row.get(2)?);
                    let of = Subject {
                        source: row.get(0)?,
                        id: Identifier { scheme, value },
                    };
                    let asked = Asked {
                        version: row.get(3)?,
                        is_found: row.get(4)?,
                        rev: row.get(5)?,
                    };
                    Ok((of, asked))
                },
            )?;
            Ok(Credited {
                albums,
                documents: documents.into_iter().collect(),
            })
        })
    }

    /// Whether any release of the library is matched to this one.
    pub fn is_matched_to(&self, to: &Identifier) -> Result<bool, Error> {
        self.read_snapshot(|connection| Ok(matches(connection)?.values().any(|of| of == to)))
    }

    /// The document about this, if there is one.
    pub fn credit_document(&self, of: &Subject) -> Result<Option<Document>, Error> {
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
        self.write_credits(move |write| {
            let connection = write.connection();
            for document in &documents {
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
        })
    }

    /// Stores which documents of a source were chosen for the albums with this
    /// match, in place of the choice before. Its revision stays when they are the
    /// same, as nothing that is made from them changes.
    pub fn store_credit_choice(
        &self,
        to: Identifier,
        source: String,
        choice: Choice,
    ) -> Result<(), Error> {
        self.write_credits(move |write| {
            write
                .connection()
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
        })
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

/// Whether something that can still be read is stored about this.
fn is_found(
    connection: &Connection,
    of: &Subject,
    is_readable: fn(&str) -> bool,
) -> Result<bool, Error> {
    let stored = document(connection, of)?.map(|stored| stored.said);
    Ok(matches!(stored, Some(Said::Found(body)) if is_readable(&body)))
}

/// The text of a document. One that is damaged has none, which no reader takes
/// for a document: that is no failure of the database.
fn unpacked(packed: Vec<u8>) -> String {
    let text = cold::decode(&packed).ok();
    let text = text.and_then(|text| String::from_utf8(text).ok());
    text.unwrap_or_default()
}

fn document(connection: &Connection, of: &Subject) -> Result<Option<Document>, Error> {
    let found = connection
        .prepare_cached(
            "SELECT snapshot, reader_version, outcome, document_zstd
             FROM credit_document WHERE source = ?1 AND scheme = ?2 AND value = ?3",
        )?
        .query_row((&of.source, &of.id.scheme, &of.id.value), |row| {
            let is_unreadable = row.get::<_, String>("outcome")? == UNREADABLE;
            Ok(Document {
                of: of.clone(),
                snapshot: row.get("snapshot")?,
                version: row.get("reader_version")?,
                said: match row.get("document_zstd")? {
                    Some(packed) => Said::Found(unpacked(packed)),
                    None if is_unreadable => Said::Unreadable,
                    None => Said::Absent,
                },
            })
        });
    Ok(found.optional()?)
}
