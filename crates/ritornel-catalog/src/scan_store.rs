//! What a scan writes to `library.db` as it records files and sidecars:
//! sources, source items, revisions, audio assets, pictures, and sidecars.
//! See "Scanning and audio hashing" and "Rescans and file moves" in
//! docs/internals/identity.md. Which recording a file is comes after, in
//! `resolver_task`.

use std::collections::HashMap;

use ritornel_domain::payload::{FolderImage, Payload, Picture};
use ritornel_store::WriteScope;
use rusqlite::OptionalExtension;

use crate::covers::{NewImage, image_row, pack_color};
use crate::library_store::Write;
use crate::scan::BatchPictures;
use crate::{Catalog, Error, Id, InvalidationSet, WriteRequest, Written};

/// The write that records a scan's sidecars. It changes nothing shown.
pub(crate) const SIDECARS_METHOD: &str = "scan.sidecars";

/// A sidecar the library has for a source, as a walk compares it with what
/// it finds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KnownSidecar {
    pub(crate) id: i64,
    pub(crate) size: i64,
    pub(crate) mtime_ms: i64,
    pub(crate) missing: bool,
}

/// One thing to record about one sidecar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SidecarOp {
    /// The file at this path, as read.
    Read {
        path: String,
        size: u64,
        mtime_ms: i64,
        bytes: Vec<u8>,
    },
    /// The sidecar's file is gone, or is no longer one.
    Gone { id: i64 },
}

/// One place items come from: for a scan, a folder that is the whole of one
/// master root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    /// The row's key, which never leaves the server.
    pub row: i64,
    /// The source's ID.
    pub public_id: Id,
    /// Its name, which is its root's name.
    pub name: String,
    /// Its kind: `folder`.
    pub kind: String,
    /// Whether its root is on this server.
    pub on_this_server: bool,
}

/// A live item of a source, as a walk compares it with what it finds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Known {
    pub(crate) id: i64,
    pub(crate) size: i64,
    pub(crate) mtime_ms: i64,
    pub(crate) missing: bool,
    /// The audio hash of its current revision, as hex. `None` if that
    /// read failed.
    pub(crate) audio: Option<String>,
    /// If its current revision has no audio, every audio hash, as hex, its
    /// revisions have had. A file at its path is the item's file read again
    /// only if this holds no audio but the file's: an item with no
    /// recording yet keeps whatever replaces its audio, so an item that had
    /// other audio may have been another song.
    pub(crate) earlier_audio: Vec<String>,
    /// Its current revision has no audio because reading it failed on I/O:
    /// it is read again, whatever its size and time. A scan before
    /// [`UNAVAILABLE`](crate::media::UNAVAILABLE) recorded such reads.
    pub(crate) io_failed: bool,
    /// A previous scan could have taken an embedded picture's size on trust.
    pub(crate) check_embedded: bool,
    /// Names of folder images whose dimensions still need checking.
    pub(crate) unchecked_folder: Vec<String>,
    /// Its folder's images as last recorded.
    pub(crate) folder_images: Vec<FolderImage>,
}

/// One thing to record about one file.
#[derive(Debug, Clone)]
pub enum RecordOp {
    /// A path the library has not seen: a new item.
    New(Payload),
    /// The item at this path, read again: a new revision.
    Update { item: i64, payload: Payload },
    /// The audio file at this path did not change, only its folder's images did.
    UpdateFolderImages {
        item: i64,
        folder_images: Vec<FolderImage>,
        version: u32,
    },
    /// The file of this item is now at the payload's path: the same item,
    /// re-keyed.
    Move { item: i64, payload: Payload },
    /// A different song has taken this item's path: the item is retired
    /// with everything it has, and a new item takes the path.
    Retire { item: i64, payload: Payload },
    /// Another item's file has moved onto this item's path, and this item's
    /// own file is nowhere: the item is retired with everything it has.
    Displace(i64),
}

const SOURCE_COLUMNS: &str = "src.id, src.public_uuid, src.name, src.kind,
    (SELECT s.public_uuid FROM source r JOIN server s ON s.id = r.server_id
     WHERE r.id = src.root_id)";

fn source(row: &rusqlite::Row<'_>, hub: Id) -> rusqlite::Result<Source> {
    Ok(Source {
        row: row.get(0)?,
        public_id: Id::from_bytes(row.get(1)?),
        name: row.get(2)?,
        kind: row.get(3)?,
        on_this_server: row.get::<_, Option<[u8; 16]>>(4)?.map(Id::from_bytes) == Some(hub),
    })
}

/// The bytes a hash of `len` bytes, written as hex, stands for. Anything
/// but exactly `2 * len` hex digits is not a hash this program wrote.
fn unhex(text: &str, len: usize) -> Result<Vec<u8>, Error> {
    Some(text)
        .filter(|text| text.len() == 2 * len)
        .and_then(ritornel_contract::hex::decode)
        .ok_or(Error::Corrupt("a hash that is not hex of its length"))
}

/// The length of an audio hash and a picture's, in bytes: BLAKE3's.
const HASH_BYTES: usize = 32;

/// The length of a FLAC's MD5, in bytes.
const MD5_BYTES: usize = 16;

fn signed(number: u64) -> i64 {
    i64::try_from(number).unwrap_or(i64::MAX)
}

/// The rows a recording writes through.
struct Recorder<'a> {
    write: &'a Write<'a>,
    pictures: &'a BatchPictures,
}

impl<'a> Recorder<'a> {
    fn new(write: &'a Write<'a>, pictures: &'a BatchPictures) -> Self {
        Self { write, pictures }
    }

    /// The asset with this audio, made if the library has not seen it.
    fn asset(&self, payload: &Payload) -> Result<Option<i64>, Error> {
        let Some(audio) = &payload.audio else {
            return Ok(None);
        };
        let (connection, hash) = (self.write.connection(), unhex(&audio.hash, HASH_BYTES)?);
        let existing: Option<i64> = connection
            .prepare_cached(
                "SELECT id FROM audio_asset WHERE hash_scheme = ?1 AND audio_hash = ?2",
            )?
            .query_row((audio.hash_scheme, &hash), |row| row.get(0))
            .optional()?;
        if let Some(row) = existing {
            return Ok(Some(row));
        }
        let layout = match audio.channels {
            Some(1) => "mono".to_owned(),
            Some(2) => "stereo".to_owned(),
            Some(count) => format!("{count}ch"),
            None => "unknown".to_owned(),
        };
        let bitrate = (!audio.lossless() && audio.duration_ms > 0)
            .then(|| signed(audio.payload_bytes.saturating_mul(8) / audio.duration_ms));
        connection
            .prepare_cached(
                "INSERT INTO audio_asset
                   (public_uuid, hash_scheme, audio_hash, flac_md5, codec, sample_rate_hz,
                    channel_layout, bit_depth, bitrate_kbps, lossless, duration_ms, rev)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )?
            .execute((
                self.write.new_id()?.as_bytes(),
                audio.hash_scheme,
                &hash,
                audio
                    .flac_md5
                    .as_deref()
                    .map(|md5| unhex(md5, MD5_BYTES))
                    .transpose()?,
                &audio.codec,
                audio.sample_rate.unwrap_or(0),
                layout,
                audio.bits,
                bitrate,
                audio.lossless(),
                signed(audio.duration_ms),
                self.write.rev(),
            ))?;
        Ok(Some(connection.last_insert_rowid()))
    }

    fn picture(&self, picture: &Picture, verified: bool) -> Result<i64, Error> {
        let color = self.pictures.colors.get(&picture.hash).copied();
        let image = NewImage {
            hash: ritornel_contract::hex::decode_array(&picture.hash)
                .ok_or(Error::Corrupt("a hash that is not hex of its length"))?,
            mime: picture.mime.clone(),
            width: picture.width,
            height: picture.height,
            bytes: signed(picture.size),
            color: color.map(pack_color),
        };
        let row = image_row(self.write, &image)?;
        // An earlier scan may have recorded the tag's claims for these exact
        // bytes. Correct the shared row only from a picture we checked.
        if verified {
            self.write
                .connection()
                .prepare_cached(
                    "UPDATE image SET mime_type = ?2, width = ?3, height = ?4, rev = ?5
                     WHERE id = ?1 AND (mime_type <> ?2 OR width IS NOT ?3 OR height IS NOT ?4)",
                )?
                .execute((
                    row,
                    &image.mime,
                    image.width,
                    image.height,
                    self.write.rev(),
                ))?;
        }
        Ok(row)
    }

    /// Records the payload as the item's current revision, with its asset and
    /// its pictures. A payload the item has had before is that revision again,
    /// and none is written twice.
    fn revision(&self, item: i64, payload: &Payload, read_audio: bool) -> Result<bool, Error> {
        let (connection, rev) = (self.write.connection(), self.write.rev());
        let asset = self.asset(payload)?;
        let json = serde_json::to_string(payload)?;
        let hash = blake3::hash(json.as_bytes());
        let existing: Option<i64> = connection
            .prepare_cached("SELECT id FROM source_item_revision WHERE source_item_id = ?1 AND payload_hash = ?2")?
            .query_row((item, hash.as_bytes()), |row| row.get(0))
            .optional()?;
        let revision = match existing {
            Some(row) => row,
            None => {
                connection
                    .prepare_cached(
                        "INSERT INTO source_item_revision
                           (source_item_id, revision_number, payload_hash, payload_zstd,
                            audio_asset_id, observed_at_ms, rev, container, scan_error_kind,
                            scan_error_message, opus_output_gain_q8)
                         VALUES (?1, (SELECT coalesce(max(revision_number), 0) + 1
                                      FROM source_item_revision WHERE source_item_id = ?1),
                                 ?2, zstd_compress(?3), ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    )?
                    .execute((
                        item,
                        hash.as_bytes(),
                        &json,
                        asset,
                        self.write.now_ms(),
                        rev,
                        &payload.container,
                        payload.error.as_ref().map(|error| &error.kind),
                        payload.error.as_ref().map(|error| &error.message),
                        payload
                            .audio
                            .as_ref()
                            .and_then(|audio| audio.opus_output_gain_q8),
                    ))?;
                let revision = connection.last_insert_rowid();
                // Embedded pictures first, then the folder's own.
                let embedded = payload.pictures.iter().map(|picture| (picture, None));
                let folder = payload
                    .folder_images
                    .iter()
                    .filter(|image| crate::local_art::eligible(image))
                    .map(|image| (&image.picture, Some(&image.name)));
                for (position, (picture, file_name)) in embedded.chain(folder).enumerate() {
                    let verified = file_name.map_or(read_audio, |name| {
                        self.pictures.reads.verified(&payload.path, name)
                    });
                    let kind = if file_name.is_some() {
                        "folder_image"
                    } else {
                        "embedded"
                    };
                    connection
                        .prepare_cached(
                            "INSERT INTO revision_image
                                 (revision_id, image_id, position, source_kind, file_name,
                                  picture_type, rev)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        )?
                        .execute((
                            revision,
                            self.picture(picture, verified)?,
                            signed(position as u64),
                            kind,
                            file_name,
                            picture.kind.filter(|_| file_name.is_none()),
                            rev,
                        ))?;
                }
                revision
            }
        };
        crate::replay_gain::keep(
            &mut *connection.prepare_cached(crate::replay_gain::KEEP)?,
            revision,
            crate::replay_gain::from_payload(payload),
            rev,
        )?;
        let was_missing: bool = connection
            .prepare_cached("SELECT missing_since_ms IS NOT NULL FROM source_item WHERE id = ?1")?
            .query_row([item], |row| row.get(0))
            .optional()?
            .unwrap_or(false);
        connection
            .prepare_cached(
                "UPDATE source_item
                 SET current_revision_id = ?2, provider_key = ?3, size_bytes = ?4, mtime_ms = ?5,
                     missing_since_ms = NULL, rev = ?6
                 WHERE id = ?1",
            )?
            .execute((
                item,
                revision,
                &payload.path,
                signed(payload.size),
                payload.mtime_ms,
                rev,
            ))?;
        Ok(was_missing)
    }

    fn new_item(&self, source: i64, payload: &Payload) -> Result<(), Error> {
        let connection = self.write.connection();
        connection
            .prepare_cached(
                "INSERT INTO source_item
                   (public_uuid, source_id, item_kind, provider_key, first_seen_at_ms, rev)
                 VALUES (?1, ?2, 'file', ?3, ?4, ?5)",
            )?
            .execute((
                self.write.new_id()?.as_bytes(),
                source,
                &payload.path,
                self.write.now_ms(),
                self.write.rev(),
            ))?;
        let _ = self.revision(connection.last_insert_rowid(), payload, true)?;
        Ok(())
    }

    /// Updates `folder_images` on an unchanged item's current payload without
    /// re-reading or rehashing its audio file.
    fn update_folder_images(
        &self,
        item: i64,
        folder_images: Vec<FolderImage>,
        version: u32,
    ) -> Result<bool, Error> {
        let raw: Option<Vec<u8>> = self
            .write
            .connection()
            .prepare_cached(
                "SELECT zstd_decompress(sr.payload_zstd)
                 FROM source_item si
                 JOIN source_item_revision sr ON sr.id = si.current_revision_id
                 WHERE si.id = ?1",
            )?
            .query_row([item], ritornel_store::sql_row::scalar)
            .optional()?;
        let raw = raw.ok_or(Error::Corrupt("a source item with no current revision"))?;
        let mut payload: Payload = serde_json::from_slice(&raw)?;
        payload.v = version;
        payload.folder_images = folder_images;
        self.revision(item, &payload, false)
    }
}

test_helper! {
    /// The versions the library's bindings were made by, kept as a setting that
    /// follows the library.
    const VERSIONS_SETTING: &str = "identity.versions";
}

impl Catalog {
    /// Adds a source: a named master root on this server and the folder
    /// that is the whole of it. The root's path is not here: it is in this
    /// server's `server.db`. A name the library already has on this server
    /// is refused with [`Error::SourceExists`]. `receipt` is given the new
    /// source and the revision it was added at, and returns the result to
    /// store and to answer with.
    pub fn add_source<R>(
        &self,
        request: WriteRequest,
        name: &str,
        receipt: R,
    ) -> Result<Written, Error>
    where
        R: FnOnce(&Source, i64) -> String + Send + 'static,
    {
        let (name, hub) = (name.to_owned(), self.hub());
        let scoped = request
            .scoped(WriteScope::NonCatalog, InvalidationSet::MEMBERSHIP)
            .search_when_marked();
        self.write(scoped, move |write| {
            let (connection, rev, now_ms) = (write.connection(), write.rev(), write.now_ms());
            let existing: Option<[u8; 16]> = connection
                .query_row(
                    "SELECT src.public_uuid FROM source r
                     JOIN server s ON s.id = r.server_id
                     JOIN source src ON src.root_id = r.id
                     WHERE s.public_uuid = ?1 AND r.name = ?2",
                    (hub.as_bytes(), &name),
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(source) = existing {
                return Err(Error::SourceExists {
                    source: Id::from_bytes(source),
                });
            }
            let root: i64 = connection.query_row(
                "INSERT INTO source (role, public_uuid, server_id, name, kind, created_at_ms, rev)
                 VALUES ('root', ?1, (SELECT id FROM server WHERE public_uuid = ?2),
                         ?3, 'master', ?4, ?5) RETURNING id",
                (
                    write.new_id()?.as_bytes(),
                    hub.as_bytes(),
                    &name,
                    now_ms,
                    rev,
                ),
                |row| row.get(0),
            )?;
            let public_id = write.new_id()?;
            connection.execute(
                "INSERT INTO source (role, public_uuid, kind, name, root_id, created_at_ms, rev)
                 VALUES ('items', ?1, 'folder', ?2, ?3, ?4, ?5)",
                (public_id.as_bytes(), &name, root, now_ms, rev),
            )?;
            let added = Source {
                row: connection.last_insert_rowid(),
                public_id,
                name,
                kind: "folder".to_owned(),
                on_this_server: true,
            };
            Ok(receipt(&added, rev))
        })
    }

    /// Every source, in the order they were added.
    pub fn sources(&self) -> Result<Vec<Source>, Error> {
        let hub = self.hub();
        self.read(|connection| {
            let mut statement = connection.prepare(&format!(
                "SELECT {SOURCE_COLUMNS} FROM source src WHERE src.role = 'items' ORDER BY src.id"
            ))?;
            let rows = statement.query_map([], |row| source(row, hub))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
    }

    /// The source with this ID.
    pub fn source(&self, id: Id) -> Result<Option<Source>, Error> {
        let hub = self.hub();
        self.read(|connection| {
            Ok(connection
                .query_row(
                    &format!(
                        "SELECT {SOURCE_COLUMNS} FROM source src
                         WHERE src.role = 'items' AND src.public_uuid = ?1"
                    ),
                    [id.as_bytes()],
                    |row| source(row, hub),
                )
                .optional()?)
        })
    }

    /// The files with audio that have a recording, and those that wait for one:
    /// what a first scan shows albums by. `None` once the library holds a track that
    /// another service named, which the end of a scan matches, or anything that a
    /// person chose. A play heard here or on a player names its file, and is neither.
    pub(crate) fn first_files(&self) -> Result<Option<(usize, usize)>, Error> {
        let count = |files: i64| usize::try_from(files).unwrap_or(usize::MAX);
        self.read(|connection| {
            Ok(connection.query_row(
                "SELECT count(si.current_recording_id) AS shown,
                        count(*) - count(si.current_recording_id) AS waiting,
                        EXISTS (SELECT 1 FROM curation_decision WHERE decision_origin = 'actor')
                        OR EXISTS (SELECT 1 FROM source_item WHERE item_kind <> 'file')
                        OR EXISTS (SELECT 1 FROM listener_rating)
                        OR EXISTS (SELECT 1 FROM sync_rule) AS is_used
                 FROM source_item si
                 JOIN source_item_revision sr ON sr.id = si.current_revision_id
                 WHERE si.item_kind = 'file' AND si.retired_at_ms IS NULL
                   AND sr.audio_asset_id IS NOT NULL",
                [],
                |row| {
                    let (shown, waiting) = (count(row.get("shown")?), count(row.get("waiting")?));
                    let is_used: bool = row.get("is_used")?;
                    Ok((!is_used).then_some((shown, waiting)))
                },
            )?)
        })
    }

    /// Every live item of a source, by its path.
    pub(crate) fn known_items(
        &self,
        source: i64,
        colored: &HashMap<String, (u32, u32)>,
    ) -> Result<HashMap<String, Known>, Error> {
        self.read(|connection| {
            // `hex(NULL)` is '', not NULL, so a revision with no audio is
            // tested for before its hash is read.
            let mut statement = connection.prepare(
                "SELECT si.provider_key, si.id, si.size_bytes, si.mtime_ms, si.missing_since_ms IS NOT NULL,
                        CASE WHEN aa.audio_hash IS NOT NULL THEN lower(hex(aa.audio_hash)) END,
                        CASE WHEN aa.audio_hash IS NULL THEN
                          (SELECT group_concat(DISTINCT lower(hex(ea.audio_hash)))
                           FROM source_item_revision er
                           JOIN audio_asset ea ON ea.id = er.audio_asset_id
                           WHERE er.source_item_id = si.id)
                        END,
                        aa.audio_hash IS NULL
                          AND sr.scan_error_kind IN ('io', 'unavailable'),
                        zstd_decompress(sr.payload_zstd)
                 FROM source_item si
                 LEFT JOIN source_item_revision sr ON sr.id = si.current_revision_id
                 LEFT JOIN audio_asset aa ON aa.id = sr.audio_asset_id
                 WHERE si.source_id = ?1 AND si.item_kind = 'file' AND si.retired_at_ms IS NULL",
            )?;
            let rows = statement.query_map([source], |row| {
                #[derive(Default, serde::Deserialize)]
                #[serde(default)]
                struct Images {
                    v: u32,
                    pictures: Vec<Picture>,
                    folder_images: Vec<FolderImage>,
                }
                let images = row.get::<_, Option<Vec<u8>>>(8)?
                    .and_then(|bytes| serde_json::from_slice::<Images>(&bytes).ok())
                    .unwrap_or_default();
                // A stored colour proves that the bytes have decoded before.
                let unchecked = |pic: &Picture| images.v < 2 && !colored.contains_key(&pic.hash);
                let unchecked_folder = images.folder_images.iter()
                    .filter(|img| unchecked(&img.picture))
                    .map(|img| img.name.clone())
                    .collect();
                Ok((
                    row.get(0)?,
                    Known {
                        id: row.get(1)?,
                        size: row.get::<_, Option<i64>>(2)?.unwrap_or(-1),
                        mtime_ms: row.get::<_, Option<i64>>(3)?.unwrap_or(-1),
                        missing: row.get(4)?,
                        audio: row.get(5)?,
                        earlier_audio: row
                            .get::<_, Option<String>>(6)?
                            .map(|hashes| hashes.split(',').map(str::to_owned).collect())
                            .unwrap_or_default(),
                        io_failed: row.get::<_, Option<bool>>(7)?.unwrap_or(false),
                        check_embedded: images.pictures.iter().any(unchecked),
                        unchecked_folder,
                        folder_images: images.folder_images,
                    },
                ))
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
    }

    /// The asset with this audio hash, given as hex, if the library has it.
    pub(crate) fn asset_of(&self, scheme: u32, hash: &str) -> Result<Option<i64>, Error> {
        let hash = unhex(hash, HASH_BYTES)?;
        self.read(|connection| {
            Ok(connection
                .query_row(
                    "SELECT id FROM audio_asset WHERE hash_scheme = ?1 AND audio_hash = ?2",
                    (scheme, &hash),
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    /// Stored colour proves the picture decoded. Seed its dimensions too,
    /// since a header alone may not tell us its size.
    pub(crate) fn colored_image_hashes(&self) -> Result<HashMap<String, (u32, u32)>, Error> {
        let types = crate::media::COVER_TYPES;
        self.read(|connection| {
            let mut statement = connection.prepare(&format!(
                "SELECT lower(hex(content_hash)) AS hash, width, height FROM image
                 WHERE dominant_color IS NOT NULL AND width > 0 AND height > 0
                   AND lower(mime_type) IN ({types})"
            ))?;
            let rows = statement.query_map([], |row| {
                Ok((row.get("hash")?, (row.get("width")?, row.get("height")?)))
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
    }

    /// Records what a scan read, in one transaction, with `receipt` as the
    /// write's stored result.
    #[cfg(feature = "test-helpers")]
    pub fn record(
        &self,
        request: WriteRequest,
        source: i64,
        ops: Vec<RecordOp>,
        receipt: String,
    ) -> Result<Written, Error> {
        self.record_with(
            request,
            source,
            ops,
            BatchPictures::default(),
            receipt,
            None,
        )
    }

    pub(crate) fn record_with(
        &self,
        request: WriteRequest,
        source: i64,
        ops: Vec<RecordOp>,
        pictures: BatchPictures,
        receipt: String,
        cancel: Option<crate::JobCancel>,
    ) -> Result<Written, Error> {
        let find_names_again = self.find_names_again;
        let scoped = request
            .scoped(WriteScope::ItemsOnly, InvalidationSet::NONE)
            .search_when_marked();
        self.write_guarded(scoped, cancel, move |write| {
            let recorder = Recorder::new(write, &pictures);
            let retire = |item: &i64| {
                write.connection().execute(
                    "UPDATE source_item SET retired_at_ms = ?2, rev = ?3 WHERE id = ?1",
                    (item, write.now_ms(), write.rev()),
                )
            };
            // Paths are let go before any is taken: an item another's file
            // moved onto is retired, and an item that moves is keyed apart
            // until it is recorded at its new path, a key no path has as
            // paths are relative. So files that swapped paths, or moved
            // round a ring, each take another's.
            for op in &ops {
                match op {
                    RecordOp::Displace(item) => {
                        retire(item)?;
                    }
                    RecordOp::Move { item, .. } => {
                        write.connection().execute(
                            "UPDATE source_item SET provider_key = '/' || id WHERE id = ?1",
                            [item],
                        )?;
                    }
                    _ => {}
                }
            }
            let mut reclaimed = false;
            for op in &ops {
                match op {
                    RecordOp::New(payload) => recorder.new_item(source, payload)?,
                    RecordOp::Update { item, payload } | RecordOp::Move { item, payload } => {
                        reclaimed |= recorder.revision(*item, payload, true)?;
                    }
                    RecordOp::UpdateFolderImages {
                        item,
                        folder_images,
                        version,
                    } => {
                        reclaimed |= recorder.update_folder_images(
                            *item,
                            folder_images.clone(),
                            *version,
                        )?;
                    }
                    RecordOp::Retire { item, payload } => {
                        retire(item)?;
                        recorder.new_item(source, payload)?;
                    }
                    RecordOp::Displace(_) => {}
                }
            }
            let mut touched = if reclaimed {
                InvalidationSet::MEMBERSHIP | InvalidationSet::METADATA
            } else {
                InvalidationSet::NONE
            };
            // A file retired can leave an artist or a record without one,
            // which a name heard was found to be: it is found again now,
            // before the resolve that follows, which a scan cut off may not
            // reach.
            if ops
                .iter()
                .any(|op| matches!(op, RecordOp::Displace(_) | RecordOp::Retire { .. }))
                && find_names_again(write.connection(), write.rev())?
            {
                touched |= InvalidationSet::STATS;
                write.invalidate_search();
            }
            if !ops.is_empty() {
                write.advance_catalog_revision();
            }
            write.touch(touched);
            Ok(receipt)
        })
    }

    /// Marks items whose files a scan of a reachable root no longer finds,
    /// with `receipt` as the write's stored result. An item keeps everything
    /// it has, and reclaims it if the file returns.
    pub(crate) fn mark_missing(
        &self,
        request: WriteRequest,
        items: Vec<i64>,
        receipt: String,
        cancel: Option<crate::JobCancel>,
    ) -> Result<Written, Error> {
        let scoped = request
            .scoped(WriteScope::ItemsOnly, InvalidationSet::NONE)
            .search_when_marked();
        self.write_guarded(scoped, cancel, move |write| {
            let mut update = write.connection().prepare(
                "UPDATE source_item SET missing_since_ms = ?2, rev = ?3
                 WHERE id = ?1 AND missing_since_ms IS NULL",
            )?;
            let mut marked = 0usize;
            for item in &items {
                marked += update.execute((item, write.now_ms(), write.rev()))?;
            }
            drop(update);
            if marked > 0 {
                write.advance_catalog_revision();
                write.touch(InvalidationSet::MEMBERSHIP | InvalidationSet::METADATA);
            }
            Ok(receipt)
        })
    }

    /// Every sidecar the library has for a source, by its relative path.
    pub(crate) fn known_sidecars(
        &self,
        source: i64,
    ) -> Result<HashMap<String, KnownSidecar>, Error> {
        self.read(|connection| {
            let mut statement = connection.prepare(
                "SELECT rel_path, id, size_bytes, mtime_ms, missing_since_ms IS NOT NULL
                 FROM sidecar WHERE current = 1 AND source_id = ?1",
            )?;
            let known = statement.query_map([source], |row| {
                Ok((
                    row.get(0)?,
                    KnownSidecar {
                        id: row.get(1)?,
                        size: row.get(2)?,
                        mtime_ms: row.get(3)?,
                        missing: row.get(4)?,
                    },
                ))
            })?;
            Ok(known.collect::<Result<_, _>>()?)
        })
    }

    /// Records what a scan found of a source's sidecars, in one transaction.
    pub(crate) fn record_sidecars(
        &self,
        request: WriteRequest,
        source: i64,
        ops: Vec<SidecarOp>,
        receipt: String,
        cancel: Option<crate::JobCancel>,
    ) -> Result<Written, Error> {
        let scoped = request
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE)
            .search_when_marked();
        self.write_guarded(scoped, cancel, move |write| {
            let (connection, rev, now_ms) = (write.connection(), write.rev(), write.now_ms());
            for op in &ops {
                match op {
                    SidecarOp::Gone { id } => {
                        connection
                            .prepare_cached(
                                "UPDATE sidecar SET missing_since_ms = ?2, rev = ?3
                                 WHERE id = ?1 AND current = 1 AND missing_since_ms IS NULL",
                            )?
                            .execute((id, now_ms, rev))?;
                    }
                    SidecarOp::Read {
                        path,
                        size,
                        mtime_ms,
                        bytes,
                    } => {
                        let hash = blake3::hash(bytes);
                        // A returning version uses its original evidence ID.
                        connection
                            .prepare_cached(
                                "UPDATE sidecar SET current = 0, rev = ?4
                             WHERE source_id = ?1 AND rel_path = ?2 AND current = 1
                               AND content_hash <> ?3",
                            )?
                            .execute((source, path, hash.as_bytes(), rev))?;
                        let seen = connection
                            .prepare_cached(
                                "UPDATE sidecar SET current = 1, size_bytes = ?4, mtime_ms = ?5,
                                    missing_since_ms = NULL, rev = ?6
                             WHERE source_id = ?1 AND rel_path = ?2 AND content_hash = ?3",
                            )?
                            .execute((
                                source,
                                path,
                                hash.as_bytes(),
                                signed(*size),
                                mtime_ms,
                                rev,
                            ))?;
                        if seen == 0 {
                            connection
                                .prepare_cached(
                                    "INSERT INTO sidecar
                                   (source_id, rel_path, content_hash, content_zstd,
                                    size_bytes, mtime_ms, observed_at_ms, content_rev, rev, current,
                                    first_seen_at_ms)
                                 SELECT ?1, ?2, ?3, zstd_compress(?4), ?5, ?6, ?7, ?8, ?8, 1,
                                    coalesce(min(first_seen_at_ms), ?7)
                                 FROM sidecar WHERE source_id = ?1 AND rel_path = ?2",
                                )?
                                .execute((
                                    source,
                                    path,
                                    hash.as_bytes(),
                                    bytes,
                                    signed(*size),
                                    mtime_ms,
                                    now_ms,
                                    rev,
                                ))?;
                        }
                    }
                }
            }
            Ok(receipt)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hash_is_exactly_its_length_in_hex_or_corrupt() {
        assert_eq!(unhex("00ff7a", 3).unwrap(), [0x00, 0xff, 0x7a]);
        assert_eq!(unhex("00FF7A", 3).unwrap(), [0x00, 0xff, 0x7a]);
        assert_eq!(
            unhex(&"ab".repeat(HASH_BYTES), HASH_BYTES).unwrap(),
            [0xab; 32]
        );
        for malformed in [
            "", "00ff7", "00ff7a00", "00 ff7a", "00ff7g", "0xff7a", "+0ff7a", "00ffé",
        ] {
            assert!(
                matches!(unhex(malformed, 3), Err(Error::Corrupt(_))),
                "{malformed:?}"
            );
        }
    }
}
