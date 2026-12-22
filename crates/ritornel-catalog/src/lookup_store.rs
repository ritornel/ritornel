//! What a catalogue replied about the library's discs, kept as it came,
//! and the facts read from it; and the switch that lets the library be
//! asked about at all. See "MusicBrainz lookups" in
//! docs/internals/corrections.md.
//!
//! The server asks the catalogue over the network and hands the replies here to keep.

use std::collections::{BTreeMap, HashMap};

use ritornel_contract::CatalogAlbum;
use ritornel_domain::key::LookupReplyKey;
use ritornel_domain::propose::ReplyRelease;
use ritornel_domain::reply::read_disc_reply;
use ritornel_store::{InvalidationSet, WriteScope};
use rusqlite::{Connection, OptionalExtension};

use crate::walk::folder_of;
use crate::{Catalog, Error, Id, WriteRequest, Written};

/// The setting that says whether the library may be asked about. Absent
/// is off.
const LOOKUPS_SETTING: &str = "curation.lookups";

/// One reply to keep: what was asked about, its status and its body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptReply {
    /// The disc ID.
    pub key: String,
    /// 200, or 404 for no such disc.
    pub status: u16,
    /// The body as it came.
    pub body: String,
}

/// Whether a catalogue's reply reads as an answer to a lookup of this disc:
/// the releases it is on, or MusicBrainz's own "no such disc". Only such a
/// reply is kept.
pub fn reads_as_disc_reply(disc_id: &str, status: u16, body: &str) -> bool {
    read_disc_reply(disc_id, status, body).is_ok()
}

/// Which catalogue was asked what kind of question, with what inclusions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Asked<'a> {
    /// The catalog's name: `musicbrainz`.
    pub catalog: &'a str,
    /// The kind of question: `disc`.
    pub kind: &'a str,
    /// What it asked to be included.
    pub includes: &'a str,
}

/// The same, owned, for a closure that outlives the call.
#[derive(Debug, Clone)]
struct AskedOwned {
    catalog: String,
    kind: String,
    includes: String,
}

impl AskedOwned {
    fn of(asked: Asked<'_>) -> Self {
        Self {
            catalog: asked.catalog.to_owned(),
            kind: asked.kind.to_owned(),
            includes: asked.includes.to_owned(),
        }
    }

    fn borrow(&self) -> Asked<'_> {
        Asked {
            catalog: &self.catalog,
            kind: &self.kind,
            includes: &self.includes,
        }
    }
}

fn setting(connection: &Connection, key: &str) -> Result<Option<String>, Error> {
    Ok(connection
        .query_row(
            "SELECT value_json FROM library_setting WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()?)
}

type CurrentReply = (i64, u16, [u8; 32]);

/// The newest reply ID, status and body hash. Only album reads need the bytes.
fn current(
    connection: &Connection,
    asked: Asked<'_>,
    key: &str,
) -> Result<Option<CurrentReply>, Error> {
    Ok(connection
        .prepare_cached(
            "SELECT id, status, body_hash FROM lookup_response
             WHERE catalog = ?1 AND request_kind = ?2 AND request_key = ?3 AND includes = ?4
             ORDER BY id DESC LIMIT 1",
        )?
        .query_row((asked.catalog, asked.kind, key, asked.includes), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?)
}

/// A credit as written: each name with the join phrase after it, by
/// position. With no join phrase stated at all, the names are listed.
pub(crate) fn credit_text(names: &[(i64, String)], joins: &[(i64, String)]) -> String {
    if joins.is_empty() {
        return names
            .iter()
            .map(|(_, name)| name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
    }
    names
        .iter()
        .map(|(ordinal, name)| {
            let join = joins
                .iter()
                .find(|(at, _)| at == ordinal)
                .map_or("", |(_, join)| join.as_str());
            format!("{name}{join}")
        })
        .collect()
}

test_helper! {
    /// Parses a stored MusicBrainz disc reply into its [`ReplyRelease`] entries
    /// and total release count.
    fn parse_disc_reply(
        reply_id: i64,
        key: &str,
        status: u16,
        body: &str,
    ) -> (Vec<ReplyRelease>, u32) {
        type Fields = BTreeMap<String, Vec<(i64, String)>>;
        let mut by_release: BTreeMap<String, Fields> = BTreeMap::new();
        for fact in read_disc_reply(key, status, body).unwrap_or_default() {
            by_release
                .entry(fact.release)
                .or_default()
                .entry(fact.field.to_owned())
                .or_default()
                .push((i64::from(fact.ordinal), fact.value));
        }
        let release_count = u32::try_from(by_release.len()).unwrap_or(u32::MAX);
        let mut out = Vec::with_capacity(by_release.len());
        for (release, mut fields) in by_release {
            for values in fields.values_mut() {
                values.sort();
            }
            let first = |field: &str| {
                fields
                    .get(field)
                    .and_then(|values| values.first())
                    .map(|(_, value)| value.clone())
            };
            let Some(group) = first("mb_release_group") else {
                continue;
            };
            let all = |field: &str| fields.get(field).cloned().unwrap_or_default();
            let artist = if fields.contains_key("group_artist") {
                credit_text(&all("group_artist"), &all("group_artist_join"))
            } else {
                credit_text(&all("album_artist"), &all("album_artist_join"))
            };
            out.push(ReplyRelease {
                reply: LookupReplyKey::from_raw(reply_id),
                release,
                group,
                group_title: first("release_group_title"),
                artist,
                primary_type: first("primary_type"),
                first_date: first("first_release_date"),
                title: first("title"),
                date: first("date"),
                country: first("country"),
                media: first("medium_count").and_then(|count| count.parse().ok()),
                positions: fields
                    .get("disc_number")
                    .into_iter()
                    .flatten()
                    .filter_map(|(_, value)| value.parse().ok())
                    .collect(),
            });
        }
        (out, release_count)
    }
}

/// The albums the current reply about each key names, with each album's
/// own credit, parsed on demand from `lookup_response.body_zstd`.
fn albums(
    connection: &Connection,
    asked: Asked<'_>,
    keys: &[String],
) -> Result<HashMap<String, Vec<CatalogAlbum>>, Error> {
    let mut by_key = HashMap::new();
    let mut bodies = connection.prepare_cached(
        "SELECT CAST(zstd_decompress(body_zstd) AS TEXT) FROM lookup_response WHERE id = ?1",
    )?;
    for key in keys {
        let Some((reply_id, status, _)) = current(connection, asked, key)? else {
            continue;
        };
        let body: String = bodies.query_row([reply_id], |row| row.get(0))?;
        let (releases, _) = parse_disc_reply(reply_id, key, status, &body);
        let mut found: Vec<CatalogAlbum> = Vec::new();
        for rel in releases {
            if let Some(album) = found
                .iter_mut()
                .find(|a| a.mb_release_group_id == rel.group)
            {
                album.releases += 1;
                continue;
            }
            found.push(CatalogAlbum {
                mb_release_group_id: rel.group,
                title: rel.group_title.or(rel.title).unwrap_or_default(),
                artist: rel.artist,
                first_year: rel
                    .first_date
                    .and_then(|d| d.get(..4).and_then(|y| y.parse().ok())),
                releases: 1,
            });
        }
        by_key.insert(key.clone(), found);
    }
    Ok(by_key)
}

pub(crate) fn lookups_enabled_in(connection: &Connection) -> Result<bool, Error> {
    Ok(setting(connection, LOOKUPS_SETTING)?.is_some_and(|value| value == "true"))
}

impl Catalog {
    /// Whether the library may be asked about.
    pub fn lookups_enabled(&self) -> Result<bool, Error> {
        Ok(self.lookups_set()? == Some(true))
    }

    /// Whether the library may be asked about, as a call last set it:
    /// `None` when none has, and it may not.
    pub fn lookups_set(&self) -> Result<Option<bool>, Error> {
        self.read(|connection| {
            Ok(setting(connection, LOOKUPS_SETTING)?.map(|value| value == "true"))
        })
    }

    /// Says whether the library may be asked about. `receipt` is given the
    /// revision, and returns the result to store and answer with.
    pub fn set_lookups<R>(
        &self,
        request: WriteRequest,
        enabled: bool,
        receipt: R,
    ) -> Result<Written, Error>
    where
        R: FnOnce(i64) -> String + Send + 'static,
    {
        let scoped = request
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE)
            .search_when_marked();
        self.write(scoped, move |write| {
            crate::resolver_task::set_setting(
                write.connection(),
                LOOKUPS_SETTING,
                if enabled { "true" } else { "false" },
                write.rev(),
            )?;
            Ok(receipt(write.rev()))
        })
    }

    /// The disc IDs of one album, each once, in the order of their folders:
    /// those of the folders a release's files are in, or of one folder of
    /// a root, named by its name or else the only root that has it.
    pub fn discs_of(
        &self,
        album: Option<Id>,
        root: Option<String>,
        folder: Option<String>,
    ) -> Result<Vec<String>, Error> {
        let (cache, mut folders) = if let Some(album) = album {
            let (_, cache, album_folders) = self.resolver.evidence_with(move |connection| {
                let release: Option<i64> = connection
                    .query_row(
                        "SELECT coalesce(s.successor_id, r.id) FROM release r
                         LEFT JOIN entity_successor s ON s.entity_id = r.id
                         WHERE r.public_uuid = ?1",
                        [album.as_bytes()],
                        |row| row.get(0),
                    )
                    .optional()?;
                let release = release.ok_or(Error::NotFound("no such release"))?;
                let mut statement = connection.prepare(
                    "SELECT DISTINCT si.source_id, si.provider_key
                     FROM track ta
                     LEFT JOIN entity_successor srel ON srel.entity_id = ta.release_id
                     JOIN placement a ON a.track_id = ta.id
                     JOIN source_item si ON si.id = a.source_item_id
                     WHERE ta.release_id IS NOT NULL
                       AND coalesce(srel.successor_id, ta.release_id) = ?1
                       AND si.item_kind = 'file'
                       AND si.retired_at_ms IS NULL",
                )?;
                let mut out = Vec::new();
                for path in statement.query_map([release], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })? {
                    let (source, path) = path?;
                    out.push((source, folder_of(&path).to_owned()));
                }
                Ok(out)
            })?;
            (cache, album_folders)
        } else {
            (self.resolver.evidence()?.1, Vec::new())
        };
        if let Some(folder) = folder {
            let mut roots: Vec<(i64, String)> = Vec::new();
            for disc in cache
                .discs
                .iter()
                .filter(|d| !d.provisional && d.folder == folder)
            {
                let pair = (disc.source, disc.root.clone());
                if !roots.contains(&pair) {
                    roots.push(pair);
                }
            }
            let named: Vec<i64> = roots
                .iter()
                .filter(|(_, name)| root.as_ref().is_none_or(|r| r == name))
                .map(|(source, _)| *source)
                .collect();
            match named.as_slice() {
                [] if root.is_some() => {
                    return Err(Error::NotFound("no such folder in that root"));
                }
                [_, _, ..] => {
                    return Err(Error::Invalid(
                        "the folder is in more than one root: name the root",
                    ));
                }
                _ => folders.extend(named.into_iter().map(|source| (source, folder.clone()))),
            }
        }
        let mut discs: Vec<String> = Vec::new();
        for disc in cache.discs.iter().filter(|d| !d.provisional) {
            let wanted = folders
                .iter()
                .any(|(at, path)| *at == disc.source && *path == disc.folder);
            if wanted && !discs.contains(&disc.disc_id) {
                discs.push(disc.disc_id.clone());
            }
        }
        Ok(discs)
    }

    /// Whether this key has a reply to this request already.
    pub fn replied(&self, asked: Asked<'_>, key: &str) -> Result<bool, Error> {
        let (asked, key) = (AskedOwned::of(asked), key.to_owned());
        self.read(move |connection| Ok(current(connection, asked.borrow(), &key)?.is_some()))
    }

    /// Keeps the replies to one request each, in one transaction.
    pub fn keep_replies<F>(
        &self,
        request: WriteRequest,
        asked: Asked<'_>,
        replies: Vec<KeptReply>,
        keys: Vec<String>,
        finish: F,
    ) -> Result<Written, Error>
    where
        F: FnOnce(i64, HashMap<String, Vec<CatalogAlbum>>) -> String + Send + 'static,
    {
        let asked = AskedOwned::of(asked);
        let scoped = request
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE)
            .search_when_marked();
        self.write(scoped, move |write| {
            let asked = asked.borrow();
            let connection = write.connection();
            for reply in &replies {
                if read_disc_reply(&reply.key, reply.status, &reply.body).is_err() {
                    return Err(Error::Invalid("only a reply to a disc lookup is kept"));
                }
                let hash = blake3::hash(reply.body.as_bytes());
                let same =
                    current(connection, asked, &reply.key)?.is_some_and(|(_, status, had)| {
                        status == reply.status && had == *hash.as_bytes()
                    });
                if same {
                    continue;
                }
                connection
                    .prepare_cached(
                        "INSERT INTO lookup_response
                           (catalog, request_kind, request_key, includes, status, body_zstd,
                            body_hash, received_at_ms, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5, zstd_compress(?6), ?7, ?8, ?9)",
                    )?
                    .execute((
                        asked.catalog,
                        asked.kind,
                        &reply.key,
                        asked.includes,
                        reply.status,
                        &reply.body,
                        hash.as_bytes(),
                        write.now_ms(),
                        write.rev(),
                    ))?;
            }
            let found = albums(connection, asked, &keys)?;
            Ok(finish(write.rev(), found))
        })
    }
}
