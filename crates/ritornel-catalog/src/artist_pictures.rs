//! Artist pictures: the portrait a picture folder's manifest chose for each
//! artist, matched to the library's artists and read in place. See "Catalog
//! projection and displayed metadata" in docs/internals/identity.md.
//!
//! The folder is format 1, as its README sets out: a folder for each artist
//! named by their MusicBrainz ID, `by-name/<safe name>/` for an artist with
//! none, and in each a `manifest.json` whose `chosen.portrait` names a file
//! beside it. Nothing else of the folder is read, and nothing is written
//! there.
//!
//! An import reads the files outside the write, then replaces the folder's
//! rows in one transaction: what the manifests no longer choose is dropped.
//! Every file is read through `read_inside`, so a link never leads out of
//! the folder and a pipe is never waited on.

use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use ritornel_contract::methods::{ImagesImport, Method as _};
use ritornel_store::{InvalidationSet, WriteScope};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use unicode_normalization::UnicodeNormalization;

use crate::platform::refused;
use crate::resolver_task::{artist_mbids, rows};
use crate::{Catalog, Error, Id, WriteRequest, Written};
use ritornel_audio::{image_size, mime_of};

/// What an import of a picture folder found and did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImagesImported {
    /// The artists with a record in the library.
    pub artists: u64,
    /// Those whose portrait was found by their MusicBrainz ID.
    pub by_mbid: u64,
    /// Those with no ID whose portrait was found by their name.
    pub by_name: u64,
    /// Those the folder has no portrait for.
    pub without: u64,
    /// Portraits a manifest chose that could not be read: a file that is
    /// missing, or not a JPEG or a PNG.
    pub unreadable: u64,
    /// Portraits of this folder the library had and the folder no longer
    /// chooses.
    pub dropped: u64,
    /// Artists with no ID whose names the folder makes the same as
    /// another's, whose portrait names neither: counted with `without`.
    pub ambiguous: u64,
}

test_helper! {
    /// The most a manifest may be. The real ones are a few kilobytes.
    const MANIFEST_CAP: u64 = 1 << 20;
}
/// The most the index may be. The real one is a few hundred kilobytes.
const INDEX_CAP: u64 = 16 << 20;
/// The most a portrait may be, imported or served.
pub(crate) const PORTRAIT_CAP: u64 = 32 << 20;

/// Reads the regular file at `rel`, a path of plain names under `root`, of
/// at most `cap` bytes. Nothing outside `root` is reached through a link,
/// even if the folder changes meanwhile (`platform::open_inside`), and the file is
/// checked by its handle, so a pipe or a device is refused rather than read.
pub(crate) fn read_inside(root: &Path, rel: &str, cap: u64) -> std::io::Result<Vec<u8>> {
    let file = crate::platform::open_inside(root, rel)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(refused("not a regular file"));
    }
    if meta.len() > cap {
        return Err(refused("larger than it may be"));
    }
    let mut bytes = Vec::new();
    file.take(cap + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(refused("larger than it may be"));
    }
    Ok(bytes)
}

/// A folder found to be a picture folder of format 1. An import takes one,
/// so the folder is checked once, before its root is recorded, and not
/// again after: a folder changed between the two is not refused late.
#[derive(Debug)]
pub struct ImageFolder(std::path::PathBuf, Option<(u64, u64)>);

/// The picture folder at `folder`, if its `index.json` says format 1.
pub fn check_picture_folder(folder: &Path) -> Result<ImageFolder, Error> {
    let index = read_inside(folder, "index.json", INDEX_CAP)
        .map_err(|_| Error::Invalid("that folder has no index.json: it is not a picture folder"))?;
    #[derive(Deserialize)]
    struct Index {
        format: u32,
    }
    match serde_json::from_slice::<Index>(&index) {
        // Which folder it is, so that a disk unmounted after the check is
        // told from a folder whose portraits were taken away.
        Ok(Index { format: 1 }) => Ok(ImageFolder(
            folder.to_path_buf(),
            crate::walk::folder_id(folder),
        )),
        _ => Err(Error::Invalid("that picture folder is not of format 1")),
    }
}

/// What `manifest.json` says that is read here. Every other field is
/// ignored, as the format asks.
#[derive(Deserialize)]
struct Manifest {
    format: u32,
    #[serde(default)]
    artist: Option<ManifestArtist>,
    #[serde(default)]
    files: Vec<FileRecord>,
    #[serde(default)]
    chosen: HashMap<String, Chosen>,
}

#[derive(Deserialize)]
struct ManifestArtist {
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize)]
struct FileRecord {
    file: String,
    #[serde(default)]
    source: Option<String>,
}

#[derive(Deserialize)]
struct Chosen {
    file: String,
    #[serde(default)]
    by: Option<String>,
}

/// A chosen portrait, read.
struct Read {
    /// Relative to the folder.
    path: String,
    bytes: Vec<u8>,
    source: Option<String>,
    chosen_by: Option<String>,
    /// The artist the manifest says it is of.
    named: Option<String>,
}

/// A portrait found for an artist, read and hashed.
struct Found {
    artist: i64,
    by_mbid: bool,
    /// Relative to the folder.
    path: String,
    hash: Vec<u8>,
    color: Option<ritornel_contract::DominantColor>,
    mime: &'static str,
    size: Option<(u32, u32)>,
    bytes: i64,
    source: Option<String>,
    chosen_by: Option<String>,
}

const MAX_SAFE_NAME_CHARS: usize = 120;
const MAX_SAFE_NAME_BYTES: usize = 255;

/// An artist's folder name for an artist with no ID, as the picture folder
/// makes it: NFC, trimmed, with `/ \ : * ? " < > |` and control characters
/// as `_`, no leading dots, `_` if nothing is left, and at most 120
/// characters and 255 UTF-8 bytes so it fits standard filesystem limits.
fn safe_name(name: &str) -> String {
    let normal: String = name.nfc().collect();
    let replaced: String = normal
        .trim()
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c < '\u{20}' {
                '_'
            } else {
                c
            }
        })
        .collect();
    let kept = replaced.trim_start_matches('.');
    let kept = if kept.is_empty() { "_" } else { kept };
    let mut out = String::new();
    for (count, ch) in kept.chars().enumerate() {
        if count == MAX_SAFE_NAME_CHARS || out.len() + ch.len_utf8() > MAX_SAFE_NAME_BYTES {
            break;
        }
        out.push(ch);
    }
    out
}

/// Case- and normalization-folded key for detecting `by-name/` folder
/// collisions across case-insensitive and normalization-insensitive filesystems.
/// Mirrors `ritornel_device::mounted::folded` (catalog has no device dependency).
fn fold_name(name: &str) -> String {
    name.nfc()
        .flat_map(char::to_lowercase)
        .flat_map(char::to_uppercase)
        .nfc()
        .collect()
}

fn nfc_eq(a: &str, b: &str) -> bool {
    a.nfc().eq(b.nfc())
}

/// Outcome of reading an artist's `manifest.json` and chosen portrait.
enum LookedUp {
    Found(Read),
    /// A manifest exists and explicitly chooses no portrait, carrying the
    /// manifest's `artist.name` when present so colliding folders verify
    /// ownership before dropping another artist's existing mapping.
    Unchosen(Option<String>),
    /// No `manifest.json` exists under this directory.
    Absent,
}

/// Looks up a `by-name/` portrait under its NFC folder name first, falling
/// back to NFD on normalization-sensitive hosts only when no NFC manifest
/// exists and the NFD spelling fits within the component byte limit.
fn portrait_by_name(folder: &Path, dir: &str) -> Result<LookedUp, Unread> {
    match portrait(folder, &format!("by-name/{dir}")) {
        Ok(LookedUp::Absent) => {
            let nfd: String = dir.nfd().collect();
            if nfd != dir && nfd.len() <= MAX_SAFE_NAME_BYTES {
                portrait(folder, &format!("by-name/{nfd}"))
            } else {
                Ok(LookedUp::Absent)
            }
        }
        other => other,
    }
}

/// Whether `text` is a MusicBrainz ID as the folder names one: lower-case
/// hex in the 8-4-4-4-12 form.
fn is_mbid(text: &str) -> bool {
    text.len() == 36
        && text.char_indices().all(|(at, c)| match at {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_digit() || ('a'..='f').contains(&c),
        })
}

/// Why a portrait was not read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unread {
    /// What the folder holds is not a portrait that can be used: a
    /// manifest of another format, a name out of the folder, a link.
    Content,
    /// The system would not let it be read, as a disk that went away does.
    /// The portrait the library has is kept.
    Unreachable,
}

/// Whether a failed read says something of the folder, or only of the
/// system.
fn unread(error: &std::io::Error) -> Unread {
    // A link where a folder or the file should be.
    if error.kind() == std::io::ErrorKind::InvalidInput || crate::platform::met_a_link(error) {
        Unread::Content
    } else {
        Unread::Unreachable
    }
}

fn portrait(folder: &Path, dir: &str) -> Result<LookedUp, Unread> {
    let text = match read_inside(folder, &format!("{dir}/manifest.json"), MANIFEST_CAP) {
        Ok(text) => text,
        // No manifest: the artist has no portrait chosen. Whether the
        // folder itself is still there is checked once every read is done.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(LookedUp::Absent),
        Err(error) => return Err(unread(&error)),
    };
    let Ok(manifest) = serde_json::from_slice::<Manifest>(&text) else {
        return Err(Unread::Content);
    };
    if manifest.format != 1 {
        return Err(Unread::Content);
    }
    let mut chosen = manifest.chosen;
    let Some(choice) = chosen.remove("portrait") else {
        return Ok(LookedUp::Unchosen(manifest.artist.and_then(|a| a.name)));
    };
    // A plain name beside the manifest, never a path out of the folder.
    let file = &choice.file;
    if file.is_empty() || file.starts_with('.') || file.contains(['/', '\\']) {
        return Err(Unread::Content);
    }
    let path = format!("{dir}/{file}");
    // A chosen file that cannot be read is still chosen.
    let bytes = read_inside(folder, &path, PORTRAIT_CAP).map_err(|error| unread(&error))?;
    let source = manifest
        .files
        .into_iter()
        .find(|record| record.file == *file)
        .and_then(|record| record.source);
    Ok(LookedUp::Found(Read {
        path,
        bytes,
        source,
        chosen_by: choice.by,
        named: manifest.artist.and_then(|artist| artist.name),
    }))
}

/// An artist with a record, as the Artists list has them.
struct Artist {
    id: i64,
    name: Option<String>,
    /// The MusicBrainz ID they are known by, in lower case.
    mbid: Option<String>,
}

/// The names of `artists`, for tests.
#[cfg(feature = "test-helpers")]
pub fn artist_names(connection: &Connection) -> Result<Vec<Option<String>>, Error> {
    Ok(artists(connection)?
        .into_iter()
        .map(|artist| artist.name)
        .collect())
}

/// Each artist with a record, with their name and ID.
fn artists(connection: &Connection) -> Result<Vec<Artist>, Error> {
    let mbids = artist_mbids(connection)?;
    // An ID claimed for a row merged into another is the other's.
    let mut by_canonical: HashMap<i64, String> = HashMap::new();
    for (row, canonical) in rows(
        connection,
        "SELECT a.id, coalesce(sa.successor_id, a.id) FROM artist a
         LEFT JOIN entity_successor sa ON sa.entity_id = a.id",
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
    )? {
        if let Some(mbid) = mbids.get(&row) {
            let held = by_canonical
                .entry(canonical)
                .or_insert_with(|| mbid.clone());
            if row == canonical {
                held.clone_from(mbid);
            }
        }
    }
    // As the Artists list has them: by a record a file reaches.
    let found = rows(
        connection,
        "SELECT a.id, a.display_name FROM artist a
         WHERE a.listed = 1
         ORDER BY a.id",
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
    )?;
    Ok(found
        .into_iter()
        .map(|(id, name)| Artist {
            id,
            name,
            mbid: by_canonical.get(&id).map(|mbid| mbid.to_lowercase()),
        })
        .collect())
}

/// A picture folder the library knows, as `images.folders` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownPictureFolder {
    /// Its name, which this server's `server.db` maps to a path if it is
    /// on this server.
    pub name: String,
    /// Whether it is on this server.
    pub on_this_server: bool,
    /// The portraits the library holds from it.
    pub portraits: u64,
}

/// The stored write of a picture folder imported again on its own, which
/// [`Catalog::picture_folders_and_last_import`] finds beside `images.import`.
pub const REFRESH_PICTURES: &str = "images.refresh";

/// The last import of a picture folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastPictureImport {
    /// When it was committed.
    pub at_ms: i64,
    /// What it answered, while the library keeps its receipt.
    pub result_json: Option<String>,
}

impl Catalog {
    /// Every picture folder, in the order they were first imported, and
    /// the last import of any that wrote something, asked for or started
    /// on its own. The import's time is its revision's, which is kept; its
    /// counts are its receipt's, which may be pruned, and which an import
    /// started on its own has none of.
    pub fn picture_folders_and_last_import(
        &self,
    ) -> Result<(Vec<KnownPictureFolder>, Option<LastPictureImport>), Error> {
        let hub = self.hub();
        self.read(|connection| {
            let mut statement = connection.prepare(
                "SELECT f.name, s.public_uuid,
                        (SELECT count(*) FROM artist_image p WHERE p.folder_id = f.id)
                 FROM source f JOIN server s ON s.id = f.server_id
                 WHERE f.role = 'images' ORDER BY f.id",
            )?;
            let folders = statement
                .query_map([], |row| {
                    Ok(KnownPictureFolder {
                        name: row.get(0)?,
                        on_this_server: crate::Id::from_bytes(row.get(1)?) == hub,
                        portraits: u64::try_from(row.get::<_, i64>(2)?).unwrap_or(0),
                    })
                })?
                .collect::<Result<_, _>>()?;
            let last = connection
                .query_row(
                    "SELECT r.committed_at_ms, r.result_json FROM library_revision r
                     WHERE r.method IN (?1, ?2)
                     ORDER BY r.rev DESC LIMIT 1",
                    [ImagesImport::NAME, REFRESH_PICTURES],
                    |row| {
                        Ok(LastPictureImport {
                            at_ms: row.get(0)?,
                            result_json: row.get(1)?,
                        })
                    },
                )
                .optional()?;
            Ok((folders, last))
        })
    }

    /// Imports the portraits of the picture folder `name`, `folder` on
    /// this server, for the library's artists: by MusicBrainz ID, and by
    /// name for an artist with none. The folder's earlier portraits that
    /// are no longer chosen are dropped. `receipt` is given what was done
    /// and the revision, and returns the result to store and answer with.
    pub fn import_artist_pictures<R>(
        &self,
        request: WriteRequest,
        name: &str,
        folder: &ImageFolder,
        receipt: R,
    ) -> Result<Written, Error>
    where
        R: FnOnce(&ImagesImported, i64) -> String + Send + 'static,
    {
        self.import_pictures(request, name, folder, false, receipt)
    }

    /// The names of this hub's picture folders: each root an import has
    /// read.
    pub fn picture_folders(&self) -> Result<Vec<String>, Error> {
        let hub = self.hub();
        self.read(move |connection| {
            let mut statement = connection.prepare(
                "SELECT f.name FROM source f JOIN server s ON s.id = f.server_id
                 WHERE f.role = 'images' AND s.public_uuid = ?1 ORDER BY f.id",
            )?;
            let rows = statement.query_map([hub.as_bytes()], |row| row.get(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
    }

    /// Imports a picture folder again, as the hub does when the folder
    /// changes: as [`import_artist_pictures`](Self::import_artist_pictures),
    /// except that a folder that would change nothing is not written, and
    /// takes no revision. `None` then.
    pub fn refresh_artist_pictures(
        &self,
        request: WriteRequest,
        name: &str,
        folder: &ImageFolder,
    ) -> Result<Option<ImagesImported>, Error> {
        let slot = Arc::new(OnceLock::new());
        let kept = Arc::clone(&slot);
        let receipt = move |counts: &ImagesImported, _| {
            let _ = kept.set(*counts);
            String::new()
        };
        match self.import_pictures(request, name, folder, true, receipt) {
            Ok(_) => Ok(Some(slot.get().copied().unwrap_or_default())),
            Err(Error::Unchanged) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn import_pictures<R>(
        &self,
        request: WriteRequest,
        name: &str,
        folder: &ImageFolder,
        only_if_changed: bool,
        receipt: R,
    ) -> Result<Written, Error>
    where
        R: FnOnce(&ImagesImported, i64) -> String + Send + 'static,
    {
        let (folder, walked) = (folder.0.as_path(), folder.1);
        let (artists, existing_colored) = self.read(|connection| {
            let artists = artists(connection)?;
            let mut stmt = connection
                .prepare("SELECT content_hash FROM image WHERE dominant_color IS NOT NULL")?;
            let mut rows = stmt.query([])?;
            let mut colored = HashSet::new();
            while let Some(row) = rows.next()? {
                let hash: Vec<u8> = row.get("content_hash")?;
                colored.insert(hash);
            }
            Ok((artists, colored))
        })?;
        let mut measured_colors: HashMap<Vec<u8>, Option<ritornel_contract::DominantColor>> =
            HashMap::new();
        // Names with no ID that map to the same folder (including case-folding
        // collisions on case-insensitive filesystems): a portrait there is only
        // an artist's whose name its manifest gives unambiguously.
        let mut sharing: HashMap<String, Vec<String>> = HashMap::new();
        for artist in &artists {
            if let (None, Some(name)) = (&artist.mbid, &artist.name) {
                sharing
                    .entry(fold_name(&safe_name(name)))
                    .or_default()
                    .push(name.clone());
            }
        }
        let mut counts = ImagesImported {
            artists: artists.len() as u64,
            ..ImagesImported::default()
        };
        let mut found = Vec::new();
        // Artists whose portrait could not be reached or whose colliding
        // folder did not verify ownership: what the library already has of
        // them is kept rather than deleted.
        let mut held = HashSet::new();
        for artist in artists {
            let (dir, by_name) = match (&artist.mbid, &artist.name) {
                (Some(mbid), _) if is_mbid(mbid) => (mbid.clone(), None),
                (None, Some(name)) => (safe_name(name), Some(name.as_str())),
                _ => {
                    counts.without += 1;
                    continue;
                }
            };
            let by_mbid = by_name.is_none();
            let shared = by_name.and_then(|artist_name| {
                sharing
                    .get(&fold_name(&dir))
                    .filter(|names| names.len() > 1)
                    .map(|names| (artist_name, names))
            });
            let result = if by_mbid {
                portrait(folder, &dir)
            } else {
                portrait_by_name(folder, &dir)
            };
            let owns_manifest = |named: Option<&str>| {
                shared.is_none_or(|(artist_name, names)| {
                    named.is_some_and(|named| {
                        nfc_eq(named, artist_name)
                            && names.iter().filter(|name| nfc_eq(name, named)).count() == 1
                    })
                })
            };
            match result {
                Ok(LookedUp::Found(read)) if !owns_manifest(read.named.as_deref()) => {
                    held.insert(artist.id);
                    counts.ambiguous += 1;
                    counts.without += 1;
                }
                Ok(LookedUp::Found(read)) => {
                    let mime = mime_of(&read.bytes);
                    if !matches!(mime, "image/jpeg" | "image/png") {
                        counts.unreadable += 1;
                        counts.without += 1;
                        continue;
                    }
                    if by_mbid {
                        counts.by_mbid += 1;
                    } else {
                        counts.by_name += 1;
                    }
                    let hash = blake3::hash(&read.bytes).as_bytes().to_vec();
                    let color = if existing_colored.contains(&hash) {
                        None
                    } else if let Some(&cached) = measured_colors.get(&hash) {
                        cached
                    } else {
                        let measured = crate::covers::color_of_bytes(&read.bytes).ok().flatten();
                        measured_colors.insert(hash.clone(), measured);
                        measured
                    };
                    found.push(Found {
                        artist: artist.id,
                        by_mbid,
                        hash,
                        color,
                        mime,
                        size: image_size(&read.bytes),
                        bytes: i64::try_from(read.bytes.len()).unwrap_or(i64::MAX),
                        path: read.path,
                        source: read.source,
                        chosen_by: read.chosen_by,
                    });
                }
                Ok(LookedUp::Unchosen(named)) if !owns_manifest(named.as_deref()) => {
                    held.insert(artist.id);
                    counts.without += 1;
                }
                Ok(LookedUp::Unchosen(_) | LookedUp::Absent) => counts.without += 1,
                Err(why) => {
                    if why == Unread::Unreachable {
                        held.insert(artist.id);
                    }
                    counts.unreadable += 1;
                    counts.without += 1;
                }
            }
        }
        // The folder went away while it was read: what it seemed to say is
        // not written, and nothing is dropped.
        if walked.is_none() || crate::walk::folder_id(folder) != walked {
            return Err(Error::RootOffline {
                path: folder.to_owned(),
            });
        }

        let (name, hub) = (name.to_owned(), self.hub());
        let scoped = request.scoped(WriteScope::Arbitrary, InvalidationSet::NONE);
        self.write(scoped, move |write| {
            let (connection, rev) = (write.connection(), write.rev());
            let mut changed = false;
            let mut colored = false;
            let folder_id: i64 = match connection
                .query_row(
                    "SELECT f.id FROM source f
                     JOIN server s ON s.id = f.server_id
                     WHERE f.role = 'images' AND s.public_uuid = ?1 AND f.name = ?2",
                    (hub.as_bytes(), &name),
                    |row| row.get(0),
                )
                .optional()?
            {
                Some(id) => id,
                None => {
                    changed = true;
                    connection.query_row(
                        "INSERT INTO source
                           (role, public_uuid, server_id, name, kind, created_at_ms, rev)
                         VALUES ('images', ?1, (SELECT id FROM server WHERE public_uuid = ?2),
                                 ?3, 'images', ?4, ?5) RETURNING id",
                        (
                            write.new_id()?.as_bytes(),
                            hub.as_bytes(),
                            &name,
                            write.now_ms(),
                            rev,
                        ),
                        |row| row.get(0),
                    )?
                }
            };
            let mut kept = held;
            for portrait in &found {
                // An artist merged away since the read is left for next time.
                let live: bool = connection.query_row(
                    "SELECT EXISTS (
                       SELECT 1 FROM artist a WHERE a.id = ?1
                         AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = a.id)
                     )",
                    [portrait.artist],
                    |row| row.get(0),
                )?;
                if !live {
                    continue;
                }
                kept.insert(portrait.artist);
                let (picture, filled_color) = picture_row(write, portrait)?;
                colored |= filled_color;
                let matched_by = if portrait.by_mbid { "mbid" } else { "name" };
                // Only a portrait that changed takes this revision.
                changed |= 0 < connection.execute(
                    "INSERT INTO artist_image
                       (artist_id, kind, image_id, folder_id, path, matched_by, source,
                         chosen_by, rev)
                     VALUES (?1, 'portrait', ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT (artist_id, kind) DO UPDATE SET
                       image_id = excluded.image_id, folder_id = excluded.folder_id,
                       path = excluded.path, matched_by = excluded.matched_by,
                       source = excluded.source, chosen_by = excluded.chosen_by, rev = excluded.rev
                     WHERE (image_id, folder_id, path, matched_by, source, chosen_by)
                       IS NOT (excluded.image_id, excluded.folder_id, excluded.path,
                               excluded.matched_by, excluded.source, excluded.chosen_by)",
                    (
                        portrait.artist,
                        picture,
                        folder_id,
                        &portrait.path,
                        matched_by,
                        &portrait.source,
                        &portrait.chosen_by,
                        rev,
                    ),
                )?;
            }
            let held: Vec<i64> = connection
                .prepare("SELECT artist_id FROM artist_image WHERE folder_id = ?1")?
                .query_map([folder_id], |row| row.get(0))?
                .collect::<Result<_, _>>()?;
            let mut dropped = 0;
            for artist in held.into_iter().filter(|artist| !kept.contains(artist)) {
                dropped += connection.execute(
                    "DELETE FROM artist_image WHERE folder_id = ?1 AND artist_id = ?2",
                    (folder_id, artist),
                )?;
            }
            counts.dropped = dropped as u64;
            if only_if_changed && !changed && dropped == 0 && !colored {
                return Err(Error::Unchanged);
            }
            if changed || dropped > 0 {
                // `artist_image` writes directly to a projected artist display
                // column; advance both watermarks when caught up so list
                // `catalogRevision` observes the updated portrait.
                write.advance_catalog_and_projection();
                write.touch(InvalidationSet::PORTRAITS);
            }
            Ok(receipt(&counts, rev))
        })
    }

    /// Artist portraits keyed by canonical artist `display_name`.
    /// Any display name shared by more than one canonical artist is omitted so
    /// callers fall back to album art instead of showing the wrong face.
    pub fn artist_portraits_by_name(&self) -> Result<HashMap<String, Id>, Error> {
        self.read_snapshot(|connection| {
            let mut statement = connection.prepare_cached(
                "SELECT a.display_name, p.public_uuid
                 FROM artist a
                 LEFT JOIN artist_image ap ON ap.artist_id = a.id AND ap.kind = 'portrait'
                 LEFT JOIN image p ON p.id = ap.image_id
                 WHERE NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = a.id)
                   AND a.display_name IS NOT NULL",
            )?;
            let mut seen: HashMap<String, Option<Id>> = HashMap::new();
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                let name: String = row.get(0)?;
                let picture: Option<[u8; 16]> = row.get(1)?;
                seen.entry(name)
                    .and_modify(|existing| *existing = None)
                    .or_insert_with(|| picture.map(Id::from_bytes));
            }
            Ok(seen
                .into_iter()
                .filter_map(|(name, id)| id.map(|id| (name, id)))
                .collect())
        })
    }
}

/// The `picture` row of a portrait's bytes, made if the library has none.
/// Returns `(image_id, filled_color)` where `filled_color` is `true` when an
/// existing row's `dominant_color` was filled from `NULL`.
fn picture_row(
    write: &crate::library_store::Write<'_>,
    portrait: &Found,
) -> Result<(i64, bool), Error> {
    let connection = write.connection();
    let packed = portrait.color.map(crate::covers::pack_color);
    if let Some(row) = connection
        .query_row(
            "SELECT id FROM image WHERE content_hash = ?1",
            [&portrait.hash],
            |row| row.get(0),
        )
        .optional()?
    {
        let mut filled = false;
        if let Some(color) = packed {
            filled = 0 < connection.execute(
                "UPDATE image SET dominant_color = ?2, rev = ?3
                 WHERE id = ?1 AND dominant_color IS NULL",
                (row, color, write.rev()),
            )?;
        }
        return Ok((row, filled));
    }
    connection.execute(
        "INSERT INTO image
           (public_uuid, content_hash, dominant_color, mime_type, width, height, size_bytes, rev)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        (
            write.new_id()?.as_bytes(),
            &portrait.hash,
            packed,
            portrait.mime,
            portrait.size.map(|(width, _)| width),
            portrait.size.map(|(_, height)| height),
            portrait.bytes,
            write.rev(),
        ),
    )?;
    Ok((connection.last_insert_rowid(), false))
}

#[cfg(test)]
mod tests {
    use super::safe_name;

    #[test]
    fn a_name_is_made_safe_as_the_picture_folder_makes_it() {
        assert_eq!(safe_name("  AC/DC "), "AC_DC");
        assert_eq!(safe_name("...And You Will Know Us"), "And You Will Know Us");
        assert_eq!(safe_name("What?: \"Yes\" <|> *\\"), "What__ _Yes_ ___ __");
        assert_eq!(safe_name("..."), "_");
        assert_eq!(safe_name("Cafe\u{301}"), "Caf\u{e9}");
        assert_eq!(safe_name(&"x".repeat(130)).chars().count(), 120);
        let cjk = safe_name(&"\u{66f2}".repeat(120));
        assert!(cjk.len() <= 255, "byte len was {}", cjk.len());
        assert_eq!(cjk.chars().count(), 85);
        // 4-byte scalar boundary: 63 * 4 = 252 bytes; 64th does not fit in 255.
        let emoji = safe_name(&"\u{1f3b5}".repeat(80));
        assert_eq!(emoji.len(), 252);
        assert_eq!(emoji.chars().count(), 63);
        // Exact 255-byte boundary: 84 CJK (252 B) + 3 ASCII = 255 B, kept whole.
        let exact = format!("{}abc", "\u{66f2}".repeat(84));
        assert_eq!(safe_name(&exact).len(), 255);
        assert_eq!(safe_name(&exact), exact);
    }
}
