//! What a scan writes to `library.db` as it records files and sidecars:
//! sources, source items, revisions, audio assets, pictures, and sidecars.
//! See "Scanning and audio hashing" and "Rescans and file moves" in
//! docs/internals/identity.md. Which recording a file is comes after, in
//! `resolver_task`.

use std::collections::HashMap;

use ritornel_domain::payload::{FolderImage, Payload, Picture};
use rusqlite::OptionalExtension;

use ritornel_store::TotalsInvalidationKind;

use crate::library_store::Write;
use crate::{Catalog, Error, Id, InvalidationSet, WriteRequest, Written};

/// The write that records a scan's sidecars. It changes nothing shown.
pub const SIDECARS_METHOD: &str = "scan.sidecars";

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
    /// Its folder's images as last recorded: name, size and time.
    pub(crate) images: Vec<(String, u64, i64)>,
}

/// One thing to record about one file.
#[derive(Debug, Clone)]
pub enum RecordOp {
    /// A path the library has not seen: a new item.
    New(Payload),
    /// The item at this path, read again: a new revision.
    Update { item: i64, payload: Payload },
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

const SOURCE_COLUMNS: &str = "src.id, src.public_id, src.name, src.kind,
    (SELECT s.public_id FROM source r JOIN server s ON s.id = r.server_id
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
    let malformed = Error::Corrupt("a hash that is not hex of its length");
    if text.len() != 2 * len {
        return Err(malformed);
    }
    text.as_bytes()
        .chunks(2)
        .map(|pair| {
            std::str::from_utf8(pair)
                .ok()
                .filter(|pair| pair.bytes().all(|digit| digit.is_ascii_hexdigit()))
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
        })
        .collect::<Option<Vec<u8>>>()
        .ok_or(malformed)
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
}

impl<'a> Recorder<'a> {
    fn new(write: &'a Write<'a>) -> Self {
        Self { write }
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
                   (public_id, hash_scheme, audio_hash, flac_md5, codec, sample_rate_hz, channel_layout,
                    bit_depth, bitrate_kbps, lossless, duration_ms, rev)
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

    fn picture(&self, picture: &Picture) -> Result<i64, Error> {
        let (connection, hash) = (self.write.connection(), unhex(&picture.hash, HASH_BYTES)?);
        let existing: Option<i64> = connection
            .prepare_cached("SELECT id FROM image WHERE content_hash = ?1")?
            .query_row([&hash], |row| row.get(0))
            .optional()?;
        if let Some(row) = existing {
            return Ok(row);
        }
        connection
            .prepare_cached(
                "INSERT INTO image
                  (public_id, content_hash, mime_type, width, height, size_bytes, rev)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?
            .execute((
                self.write.new_id()?.as_bytes(),
                &hash,
                &picture.mime,
                picture.width,
                picture.height,
                signed(picture.size),
                self.write.rev(),
            ))?;
        Ok(connection.last_insert_rowid())
    }

    /// Records the payload as the item's current revision, with its asset and
    /// its pictures, returning `(was_missing, copy_visibility_changed)`. A
    /// payload the item has had before is that revision again, and none is
    /// written twice.
    fn revision(&self, item: i64, payload: &Payload) -> Result<(bool, bool), Error> {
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
                           (source_item_id, revision_no, payload_hash, payload_zstd, audio_asset_id,
                            observed_at_ms, rev, container, scan_error_kind, scan_error_message,
                            opus_output_gain_q8)
                         VALUES (?1, (SELECT coalesce(max(revision_no), 0) + 1 FROM source_item_revision
                                      WHERE source_item_id = ?1), ?2, zstd_compress(?3), ?4, ?5, ?6,
                                 ?7, ?8, ?9, ?10)",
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
                        payload.audio.as_ref().and_then(|audio| audio.opus_output_gain_q8),
                    ))?;
                let revision = connection.last_insert_rowid();
                // Embedded pictures first, then the folder's own.
                let embedded = payload.pictures.iter().map(|picture| (picture, None));
                let folder = payload
                    .folder_images
                    .iter()
                    .map(|image| (&image.picture, Some(&image.name)));
                for (position, (picture, file_name)) in embedded.chain(folder).enumerate() {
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
                            self.picture(picture)?,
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
        let (was_missing, had_asset_id, had_placement): (bool, Option<i64>, bool) = connection
            .prepare_cached(
                "SELECT si.missing_since_ms IS NOT NULL,
                        sir.audio_asset_id,
                        EXISTS (SELECT 1 FROM placement p WHERE p.source_item_id = si.id)
                 FROM source_item si
                 LEFT JOIN source_item_revision sir ON sir.id = si.current_revision_id
                 WHERE si.id = ?1",
            )?
            .query_row([item], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .optional()?
            .unwrap_or((false, None, false));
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
        let prev_asset = if was_missing { None } else { had_asset_id };
        let copy_visibility_changed = had_placement && (prev_asset != asset);
        Ok((was_missing, copy_visibility_changed))
    }

    fn new_item(&self, source: i64, payload: &Payload) -> Result<(), Error> {
        let connection = self.write.connection();
        connection
            .prepare_cached(
                "INSERT INTO source_item
                   (public_id, source_instance_id, item_kind, provider_key, first_seen_at_ms, rev)
                 VALUES (?1, ?2, 'file', ?3, ?4, ?5)",
            )?
            .execute((
                self.write.new_id()?.as_bytes(),
                source,
                &payload.path,
                self.write.now_ms(),
                self.write.rev(),
            ))?;
        let _ = self.revision(connection.last_insert_rowid(), payload)?;
        Ok(())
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
        self.write(request, move |write| {
            let (connection, rev, now_ms) = (write.connection(), write.rev(), write.now_ms());
            let existing: Option<[u8; 16]> = connection
                .query_row(
                    "SELECT src.public_id FROM source r
                     JOIN server s ON s.id = r.server_id
                     JOIN source src ON src.root_id = r.id
                     WHERE s.public_id = ?1 AND r.name = ?2",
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
                "INSERT INTO source (role, public_id, server_id, name, kind, created_at_ms, rev)
                 VALUES ('root', ?1, (SELECT id FROM server WHERE public_id = ?2),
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
                "INSERT INTO source (role, public_id, kind, name, root_id, created_at_ms, rev)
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
                         WHERE src.role = 'items' AND src.public_id = ?1"
                    ),
                    [id.as_bytes()],
                    |row| source(row, hub),
                )
                .optional()?)
        })
    }

    /// Every live item of a source, by its path.
    pub(crate) fn known_items(&self, source: i64) -> Result<HashMap<String, Known>, Error> {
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
                 WHERE si.source_instance_id = ?1 AND si.item_kind = 'file' AND si.retired_at_ms IS NULL",
            )?;
            let rows = statement.query_map([source], |row| {
                #[derive(serde::Deserialize)]
                struct Images {
                    #[serde(default)]
                    folder_images: Vec<FolderImage>,
                }
                let images = row.get::<_, Option<Vec<u8>>>(8)?
                    .and_then(|bytes| serde_json::from_slice::<Images>(&bytes).ok())
                    .map(|images| images.folder_images)
                    .unwrap_or_default();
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
                        images: images
                            .into_iter()
                            .map(|image| (image.name, image.picture.size, image.mtime_ms))
                            .collect(),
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
        self.record_with(request, source, ops, receipt, None)
    }

    pub(crate) fn record_with(
        &self,
        request: WriteRequest,
        source: i64,
        ops: Vec<RecordOp>,
        receipt: String,
        cancel: Option<crate::JobCancel>,
    ) -> Result<Written, Error> {
        let find_names_again = self.find_names_again;
        self.write_guarded(request, cancel, move |write| {
            let recorder = Recorder::new(write);
            let retire = |item: &i64| -> Result<bool, Error> {
                let prev: Option<(Option<i64>, Option<i64>, Option<i64>)> = write
                    .connection()
                    .prepare_cached(
                        "SELECT coalesce(sr.successor_id, p.recording_id),
                                coalesce(sr_rel.successor_id, t.release_id),
                                coalesce(sr_cur.successor_id, si.current_recording_id)
                         FROM source_item si
                         LEFT JOIN placement p ON p.source_item_id = si.id
                         LEFT JOIN entity_successor sr ON sr.entity_id = p.recording_id
                         LEFT JOIN entity_successor st ON st.entity_id = p.track_id
                         LEFT JOIN track t ON t.id = coalesce(st.successor_id, p.track_id)
                         LEFT JOIN entity_successor sr_rel ON sr_rel.entity_id = t.release_id
                         LEFT JOIN entity_successor sr_cur
                           ON sr_cur.entity_id = si.current_recording_id
                         WHERE si.id = ?1",
                    )?
                    .query_row([item], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                    .optional()?;
                let mut had_placement = false;
                if let Some((rec, rel, cur)) = prev {
                    had_placement = rec.is_some();
                    if let Some(r) = rec {
                        write.invalidate_totals(TotalsInvalidationKind::Recording, r)?;
                    }
                    if let Some(c) = cur
                        && Some(c) != rec
                    {
                        write.invalidate_totals(TotalsInvalidationKind::Recording, c)?;
                    }
                    if let Some(rel) = rel {
                        write.invalidate_totals(TotalsInvalidationKind::Release, rel)?;
                    }
                }
                write.connection().execute(
                    "UPDATE source_item SET retired_at_ms = ?2, rev = ?3 WHERE id = ?1",
                    (item, write.now_ms(), write.rev()),
                )?;
                Ok(had_placement)
            };
            let mut retired_placed = false;
            // Paths are let go before any is taken: an item another's file
            // moved onto is retired, and an item that moves is keyed apart
            // until it is recorded at its new path, a key no path has as
            // paths are relative. So files that swapped paths, or moved
            // round a ring, each take another's.
            for op in &ops {
                match op {
                    RecordOp::Displace(item) => {
                        retired_placed |= retire(item)?;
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
            let mut visibility_changed = false;
            for op in &ops {
                match op {
                    RecordOp::New(payload) => recorder.new_item(source, payload)?,
                    RecordOp::Update { item, payload } | RecordOp::Move { item, payload } => {
                        let (was_missing, copy_changed) = recorder.revision(*item, payload)?;
                        reclaimed |= was_missing;
                        visibility_changed |= copy_changed;
                    }
                    RecordOp::Retire { item, payload } => {
                        retired_placed |= retire(item)?;
                        recorder.new_item(source, payload)?;
                    }
                    RecordOp::Displace(_) => {}
                }
            }
            let mut touched = if reclaimed || visibility_changed {
                InvalidationSet::MEMBERSHIP | InvalidationSet::METADATA
            } else if retired_placed {
                InvalidationSet::MEMBERSHIP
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
            }
            if retired_placed || visibility_changed {
                write.invalidate_totals(TotalsInvalidationKind::Reachability, 0)?;
            }
            if !ops.is_empty() {
                write.advance_catalog_revision();
            }
            write.mark_items_only();
            if !touched.is_empty() {
                write.touch(touched);
            } else {
                write.changes_nothing_shown();
            }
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
        self.write_guarded(request, cancel, move |write| {
            let mut update = write.connection().prepare(
                "UPDATE source_item SET missing_since_ms = ?2, rev = ?3
                 WHERE id = ?1 AND missing_since_ms IS NULL",
            )?;
            let mut marked = 0usize;
            for item in &items {
                marked += update.execute((item, write.now_ms(), write.rev()))?;
            }
            drop(update);
            write.mark_items_only();
            if marked > 0 {
                write.advance_catalog_revision();
                write.touch(InvalidationSet::MEMBERSHIP | InvalidationSet::METADATA);
                write.invalidate_totals(TotalsInvalidationKind::Reachability, 0)?;
            } else {
                write.changes_nothing_shown();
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
                 FROM sidecar WHERE current = 1 AND source_instance_id = ?1",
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
        self.write_guarded(request, cancel, move |write| {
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
                             WHERE source_instance_id = ?1 AND rel_path = ?2 AND current = 1
                               AND content_hash <> ?3",
                            )?
                            .execute((source, path, hash.as_bytes(), rev))?;
                        let seen = connection
                            .prepare_cached(
                                "UPDATE sidecar SET current = 1, size_bytes = ?4, mtime_ms = ?5,
                                    missing_since_ms = NULL, rev = ?6
                             WHERE source_instance_id = ?1 AND rel_path = ?2 AND content_hash = ?3",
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
                                   (source_instance_id, rel_path, content_hash, content_zstd,
                                    size_bytes, mtime_ms, observed_at_ms, content_rev, rev, current,
                                    first_seen_at_ms)
                                 SELECT ?1, ?2, ?3, zstd_compress(?4), ?5, ?6, ?7, ?8, ?8, 1,
                                    coalesce(min(first_seen_at_ms), ?7)
                                 FROM sidecar WHERE source_instance_id = ?1 AND rel_path = ?2",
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
            write.mark_non_catalog();
            write.changes_nothing_shown();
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
