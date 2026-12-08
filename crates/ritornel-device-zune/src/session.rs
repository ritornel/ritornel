//! [`DeviceSession`] implementation for Microsoft Zune MTPZ devices.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io;

use ritornel_device::mounted::on_disk;
use ritornel_device::{
    Authority, CarryUsage, Close, DeviceError, DeviceSession, Digest, Expected, InventoryPage,
    InventoryScope, Logging, Marker, MtpEndpoint, Object, ObjectDbStorage, ObjectKey, ObjectUsage,
    PlayCounterSource, Probe, Progress, Put, Result, RootMarker, SAMPLE_BYTES, Signature, Storage,
    Token, TrackMetadata,
};

use crate::mtpz;
use crate::proto::{
    DEV_PROP_FRIENDLY_NAME, FMT_ABSTRACT_ARTIST, FMT_ABSTRACT_AUDIO_ALBUM, FMT_JPEG, FMT_MP3,
    FMT_UNDEFINED, OP_GET_OBJECT_PROP_LIST, OP_GET_OBJECT_REFERENCES, OP_SEND_OBJECT_PROP_LIST,
    OP_SET_OBJECT_PROP_LIST, OP_SET_OBJECT_REFERENCES, PROP_ARTIST, PROP_DURATION, PROP_GENRE,
    PROP_META_GENRE, PROP_NAME, PROP_OBJECT_FILE_NAME, PROP_OBJECT_SIZE, PROP_PUOID, PROP_RATING,
    PROP_SAMPLE_DATA, PROP_SAMPLE_FORMAT, PROP_TRACK, PROP_USE_COUNT, PROP_ZUNE_ARTIST_ID,
    PROP_ZUNE_OWNERSHIP_TOKEN, PropEntry, PropListBuilder, PropValue, PtpTransport,
    RESP_INVALID_OBJECT_HANDLE, check_response, encode_auint8, encode_u32_array, parse_auint8,
    parse_prop_list, parse_u16_prop, parse_u32_array, parse_u32_prop, parse_u128_prop, probe_eof,
    sanitize_album_filename, sanitize_artist_filename, validate_object_handle,
};

/// Filename of the `0x3000` (`Undefined`) root marker stored at `parent = 0`.
pub(crate) const ROOT_MARKER_FILENAME: &str = "ritornel-root.json";

/// Fallback artist name used when a track or album carries no artist metadata.
const UNKNOWN_ARTIST: &str = "Unknown Artist";

/// Allocation granularity reported in [`Storage::cluster_bytes`].
const ZUNE_CLUSTER_BYTES: u64 = 4096;

/// Maximum bytes requested per `GetPartialObject` call.
const PARTIAL_READ_CHUNK: usize = 1024 * 1024;

/// Maximum length of the root marker JSON object (64 KiB guard).
const MAX_MARKER_BYTES: u64 = 64 * 1024;

/// Computes the non-zero 64-bit high prefix of `0xDA97` for one Ritornel
/// storage root so untokened user objects (`0`), foreign GUIDs, and other
/// roots are never treated as owned by this root.
pub(crate) fn ritornel_root_prefix(root: Token) -> u64 {
    let hash = blake3::keyed_hash(b"ritornel-zune-root-prefix-v2\0\0\0\0", &root.0);
    let bytes: [u8; 8] = hash
        .as_bytes()
        .get(..8)
        .and_then(|s| s.try_into().ok())
        .unwrap_or([0; 8]);
    let prefix = u64::from_be_bytes(bytes);
    if prefix == 0 { 1 } else { prefix }
}

fn ritornel_ownership_token(root: Token, domain: &[u8], payload: &[u8]) -> u128 {
    let prefix = ritornel_root_prefix(root);
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain);
    hasher.update(&root.0);
    hasher.update(payload);
    let digest = hasher.finalize();
    let low_bytes: [u8; 8] = digest
        .as_bytes()
        .get(..8)
        .and_then(|s| s.try_into().ok())
        .unwrap_or([0; 8]);
    (u128::from(prefix) << 64) | u128::from(u64::from_be_bytes(low_bytes))
}

/// Computes the wire 128-bit `0xDA97` ownership token for `album_token` under
/// `root`.
pub(crate) fn ritornel_album_token(root: Token, album_token: Token) -> u128 {
    ritornel_ownership_token(root, b"ritornel-zune-album-token-v2", &album_token.0)
}

/// Computes the wire 128-bit `0xDA97` ownership token for a Zune HD `0xB218`
/// (`AbstractArtist`) object named `artist_name` under `root`.
pub(crate) fn ritornel_artist_token(root: Token, artist_name: &str) -> u128 {
    ritornel_ownership_token(
        root,
        b"ritornel-zune-artist-token-v2",
        artist_name.as_bytes(),
    )
}

fn normalized_artist_name(raw: Option<&str>) -> &str {
    raw.filter(|s| !s.is_empty()).unwrap_or(UNKNOWN_ARTIST)
}

/// Maps any error that arises AFTER the first device mutation in `put()` so the
/// three pre-publish-guaranteed error variants (`NotAuthorized`, `NoSpace`,
/// `Unsupported`) can never escape after `delete_first` or `SendObjectPropList`.
fn post_mutation_error(err: DeviceError) -> DeviceError {
    match err {
        DeviceError::NotAuthorized | DeviceError::NoSpace | DeviceError::Unsupported => {
            DeviceError::Io(io::Error::other(format!(
                "device error after mutation began: {err}"
            )))
        }
        other => other,
    }
}

#[derive(Debug, Clone)]
struct ManagedAlbum {
    token: u128,
    handle: u32,
    name: String,
    artist: String,
    artist_handle: Option<u32>,
    refs: Vec<u32>,
    /// `None`: cover art has not been fetched from the device yet.
    /// `Some(None)`: fetched and confirmed empty.
    /// `Some(Some(d))`: fetched and hashed.
    cover_hash: Option<Option<Digest>>,
}

#[derive(Debug, Clone)]
struct KnownArtist {
    handle: u32,
    name: String,
    token: u128,
    managed: bool,
}

struct AlbumSpec<'a> {
    name: &'a str,
    artist: &'a str,
    artist_handle: Option<u32>,
    cover_bytes: Option<&'a [u8]>,
    desired_cover_hash: Option<Digest>,
}

/// An open MTPZ session with a Microsoft Zune device.
///
/// `inventory()` lists MP3 (`0x3009`) objects across primary storage and
/// ignores `InventoryScope::music_root` (Zune stores all music flat at storage
/// root and groups tracks via `0xBA03` album references).
pub struct ZuneSession {
    transport: Box<dyn PtpTransport>,
    endpoint: MtpEndpoint,
    storage_id: u32,
    /// True when the device advertises `0xB218` (`AbstractArtist`) in
    /// `GetDeviceInfo::playback_formats` (Zune HD firmware), where track and
    /// album artist strings are derived from `0xDAB9` (`ArtistId`) handles.
    supports_abstract_artist: bool,
    /// Object format codes advertised by `GetDeviceInfo::playback_formats`.
    playback_formats: Vec<u16>,
    inventory: Option<Token>,
    /// Session-scoped PTP handle index keyed by persistent unique object ID.
    by_puoid: HashMap<u128, u32>,
    handles_loaded: bool,
    /// Ritornel-managed `0xBA03` albums scoped to a specific `Authority::root`,
    /// loaded before mutating verbs. Untokened albums (`0xDA97 == 0`), foreign
    /// non-zero GUIDs, and albums from other roots are never indexed or touched.
    albums: Option<(Token, Vec<ManagedAlbum>)>,
    /// `0xB218` (`AbstractArtist`) objects on Zune HD scoped to `Authority::root`.
    /// Unmanaged entries (`0xDA97 == 0` or foreign GUIDs) are reused for
    /// read-only linking without ever being mutated or deleted.
    artists: Option<(Token, Vec<KnownArtist>)>,
    /// Set whenever a mutation may have orphaned a managed `0xB218` artist, so
    /// multi-format reference GC runs once in `flush()` / `close()`.
    artist_gc_dirty: Option<Token>,
    closed: bool,
}

impl fmt::Debug for ZuneSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ZuneSession")
            .field("endpoint", &self.endpoint)
            .field("storage_id", &self.storage_id)
            .finish_non_exhaustive()
    }
}

impl Drop for ZuneSession {
    fn drop(&mut self) {
        if !self.closed {
            self.closed = true;
            mtpz::end_handshake(self.transport.as_mut());
            let _ = self.transport.close();
        }
    }
}

impl ZuneSession {
    /// Authenticates via MTPZ on `transport`, resolves primary storage, and
    /// returns a ready session without writing anything to the device.
    pub(crate) fn open_with_transport(
        mut transport: Box<dyn PtpTransport>,
        endpoint: MtpEndpoint,
    ) -> Result<Self> {
        if let Err(err) = mtpz::perform_handshake(transport.as_mut()) {
            let _ = transport.close();
            return Err(err);
        }
        Self::open_after_handshake(transport, endpoint)
    }

    #[cfg(test)]
    pub(crate) fn open_with_test_transport(
        mut transport: Box<dyn PtpTransport>,
        endpoint: MtpEndpoint,
    ) -> Result<Self> {
        if let Err(err) = mtpz::perform_test_handshake(transport.as_mut()) {
            let _ = transport.close();
            return Err(err);
        }
        Self::open_after_handshake(transport, endpoint)
    }

    fn open_after_handshake(
        mut transport: Box<dyn PtpTransport>,
        endpoint: MtpEndpoint,
    ) -> Result<Self> {
        let (supports_abstract_artist, playback_formats) = match transport.get_device_info() {
            Ok(info) => (info.supports_abstract_artist, info.playback_formats),
            Err(err) => {
                mtpz::end_handshake(transport.as_mut());
                let _ = transport.close();
                return Err(err);
            }
        };
        let storage_id = match transport.get_storage_ids() {
            Ok(ids) => match ids.into_iter().next() {
                Some(id) => id,
                None => {
                    mtpz::end_handshake(transport.as_mut());
                    let _ = transport.close();
                    return Err(DeviceError::Io(io::Error::new(
                        io::ErrorKind::NotFound,
                        "Zune reported no MTP storage",
                    )));
                }
            },
            Err(err) => {
                mtpz::end_handshake(transport.as_mut());
                let _ = transport.close();
                return Err(err);
            }
        };
        Ok(Self {
            transport,
            endpoint,
            storage_id,
            supports_abstract_artist,
            playback_formats,
            inventory: None,
            by_puoid: HashMap::new(),
            handles_loaded: false,
            albums: None,
            artists: None,
            artist_gc_dirty: None,
            closed: false,
        })
    }

    fn delete_object_checked(&mut self, handle: u32) -> Result<()> {
        let handle = validate_object_handle(handle)?;
        self.transport.delete_object(handle)
    }

    fn is_known_handle(&self, handle: u32) -> bool {
        if self.by_puoid.values().any(|&h| h == handle) {
            return true;
        }
        if self
            .albums
            .as_ref()
            .is_some_and(|(_, albums)| albums.iter().any(|a| a.handle == handle))
        {
            return true;
        }
        self.artists
            .as_ref()
            .is_some_and(|(_, artists)| artists.iter().any(|a| a.handle == handle))
    }

    /// Checks that `authority.inventory` matches the inventory completed by
    /// this session.
    fn stands_on(&self, authority: &Authority) -> Result<()> {
        if self.inventory == Some(authority.inventory) {
            Ok(())
        } else {
            Err(DeviceError::NotAuthorized)
        }
    }

    /// Checks both the session's inventory and that the root marker on the
    /// device names `authority.root` and `authority.epoch`.
    fn authorised(&mut self, authority: &Authority) -> Result<()> {
        self.stands_on(authority)?;
        let marker = self
            .read_marker(Marker::Root)?
            .and_then(|text| RootMarker::parse(&text).ok())
            .ok_or(DeviceError::NotAuthorized)?;
        if marker.root != authority.root || marker.epoch != authority.epoch {
            return Err(DeviceError::NotAuthorized);
        }
        Ok(())
    }

    fn persistent_id(key: &ObjectKey) -> Result<u128> {
        match key {
            ObjectKey::Persistent(id) => Ok(*id),
            ObjectKey::Path(_) => Err(DeviceError::Unsupported),
        }
    }

    fn bulk_prop_list(&mut self, format: u16, prop: u16) -> Result<Vec<PropEntry>> {
        let (code, _, data) = self.transport.execute_with_receive(
            OP_GET_OBJECT_PROP_LIST,
            &[
                0xffff_ffff,
                u32::from(format),
                u32::from(prop),
                0,
                0xffff_ffff,
            ],
        )?;
        check_response(code, "GetObjectPropList")?;
        parse_prop_list(&data)
    }

    /// Enumerates all MP3 (`0x3009`) objects into a fresh local index and swaps
    /// `self.by_puoid` only once complete, rejecting duplicate `PUOID`s.
    fn refresh_mp3_index(&mut self, stopped: &dyn Fn() -> bool) -> Result<Vec<Object>> {
        if stopped() {
            return Err(DeviceError::Cancelled);
        }
        let handles = self
            .transport
            .get_object_handles(self.storage_id, Some(FMT_MP3), None)?;
        if stopped() {
            return Err(DeviceError::Cancelled);
        }
        if handles.is_empty() {
            self.by_puoid.clear();
            self.handles_loaded = true;
            return Ok(Vec::new());
        }
        let mut puoids: HashMap<u32, u128> = HashMap::with_capacity(handles.len());
        for entry in self.bulk_prop_list(FMT_MP3, PROP_PUOID)? {
            if entry.prop == PROP_PUOID
                && let PropValue::U128(id) = entry.value
            {
                puoids.insert(entry.handle, id);
            }
        }
        if stopped() {
            return Err(DeviceError::Cancelled);
        }
        let mut sizes: HashMap<u32, u64> = HashMap::with_capacity(handles.len());
        for entry in self.bulk_prop_list(FMT_MP3, PROP_OBJECT_SIZE)? {
            if entry.prop != PROP_OBJECT_SIZE {
                continue;
            }
            let size = match entry.value {
                PropValue::U64(n) => Some(n),
                PropValue::U32(n) => Some(u64::from(n)),
                _ => None,
            };
            if let Some(size) = size {
                sizes.insert(entry.handle, size);
            }
        }
        if stopped() {
            return Err(DeviceError::Cancelled);
        }
        let mut names: HashMap<u32, String> = HashMap::with_capacity(handles.len());
        for entry in self.bulk_prop_list(FMT_MP3, PROP_OBJECT_FILE_NAME)? {
            if entry.prop == PROP_OBJECT_FILE_NAME
                && let PropValue::Str(name) = entry.value
            {
                names.insert(entry.handle, name);
            }
        }

        let mut next_by_puoid: HashMap<u128, u32> = HashMap::with_capacity(handles.len());
        let mut objects = Vec::with_capacity(handles.len());
        for handle in handles {
            if stopped() {
                return Err(DeviceError::Cancelled);
            }
            let handle = validate_object_handle(handle)?;
            let puoid = match puoids.get(&handle).copied() {
                Some(id) => id,
                None => {
                    let raw = self.transport.get_object_prop_value(handle, PROP_PUOID)?;
                    parse_u128_prop(&raw)?
                }
            };
            if next_by_puoid.insert(puoid, handle).is_some() {
                return Err(DeviceError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("duplicate PUOID {puoid:032x} reported by device"),
                )));
            }
            let (size, filename) = match (sizes.get(&handle).copied(), names.remove(&handle)) {
                (Some(size), Some(name)) if size > 0 => (size, name),
                _ => {
                    // Guard against firmware reporting 0 in bulk ObjectSize.
                    let info = self.transport.get_object_info(handle)?;
                    (info.size, info.filename)
                }
            };
            objects.push(Object {
                key: ObjectKey::Persistent(puoid),
                path: filename,
                bytes: size,
                modified_ms: None,
            });
        }
        if stopped() {
            return Err(DeviceError::Cancelled);
        }
        objects.sort_by(|a, b| a.key.cmp(&b.key));
        self.by_puoid = next_by_puoid;
        self.handles_loaded = true;
        Ok(objects)
    }

    fn ensure_handles_loaded(&mut self) -> Result<()> {
        if !self.handles_loaded {
            let _ = self.refresh_mp3_index(&|| false)?;
        }
        Ok(())
    }

    fn handle_for(&mut self, key: &ObjectKey) -> Result<(u128, u32)> {
        let puoid = Self::persistent_id(key)?;
        self.ensure_handles_loaded()?;
        let handle = self
            .by_puoid
            .get(&puoid)
            .copied()
            .ok_or(DeviceError::NotFound)?;
        Ok((puoid, handle))
    }

    fn read_partial_exact(
        &mut self,
        handle: u32,
        mut offset: u64,
        mut remaining: usize,
        mut sink: impl FnMut(&[u8]),
    ) -> Result<()> {
        while remaining > 0 {
            let off32 = u32::try_from(offset).map_err(|_| DeviceError::Unsupported)?;
            let want = remaining.min(PARTIAL_READ_CHUNK);
            let want32 = u32::try_from(want).unwrap_or(u32::MAX);
            let chunk = self.transport.get_partial_object(handle, off32, want32)?;
            if chunk.is_empty() {
                break;
            }
            let take = chunk.len().min(remaining);
            let bytes = chunk.get(..take).unwrap_or_default();
            sink(bytes);
            offset = offset.saturating_add(take as u64);
            remaining -= take;
            if chunk.len() < want {
                break;
            }
        }
        Ok(())
    }

    fn signature_of_handle(&mut self, handle: u32, bytes: u64) -> Result<Signature> {
        let mut hasher = blake3::Hasher::new();
        if bytes <= 2 * SAMPLE_BYTES {
            let len = usize::try_from(bytes).map_err(|_| DeviceError::Unsupported)?;
            let mut got = 0u64;
            self.read_partial_exact(handle, 0, len, |chunk| {
                hasher.update(chunk);
                got = got.saturating_add(chunk.len() as u64);
            })?;
            if got != bytes {
                return Err(DeviceError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "short read while computing object signature",
                )));
            }
        } else {
            let sample = usize::try_from(SAMPLE_BYTES).unwrap_or(1 << 20);
            let mut got = 0u64;
            self.read_partial_exact(handle, 0, sample, |chunk| {
                hasher.update(chunk);
                got = got.saturating_add(chunk.len() as u64);
            })?;
            if got != SAMPLE_BYTES {
                return Err(DeviceError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "short head read while computing object signature",
                )));
            }
            let tail_start = bytes - SAMPLE_BYTES;
            let mut got_tail = 0u64;
            self.read_partial_exact(handle, tail_start, sample, |chunk| {
                hasher.update(chunk);
                got_tail = got_tail.saturating_add(chunk.len() as u64);
            })?;
            if got_tail != SAMPLE_BYTES {
                return Err(DeviceError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "short tail read while computing object signature",
                )));
            }
        }
        Ok(Signature {
            bytes,
            sampled: Digest(*hasher.finalize().as_bytes()),
        })
    }

    fn whole_of_handle(&mut self, handle: u32, bytes: u64) -> Result<Expected> {
        let len = usize::try_from(bytes).map_err(|_| DeviceError::Unsupported)?;
        let mut full = blake3::Hasher::new();
        let mut sampled = blake3::Hasher::new();
        let two_ends = bytes > 2 * SAMPLE_BYTES;
        let tail_start = bytes.saturating_sub(SAMPLE_BYTES);
        let mut pos = 0u64;
        self.read_partial_exact(handle, 0, len, |chunk| {
            full.update(chunk);
            if two_ends {
                let end = pos.saturating_add(chunk.len() as u64);
                // Overlap with [0, SAMPLE_BYTES).
                if pos < SAMPLE_BYTES {
                    let head_len = usize::try_from(end.min(SAMPLE_BYTES) - pos).unwrap_or(0);
                    if let Some(head) = chunk.get(..head_len) {
                        sampled.update(head);
                    }
                }
                // Overlap with [tail_start, bytes).
                if end > tail_start {
                    let start_in_chunk =
                        usize::try_from(tail_start.saturating_sub(pos)).unwrap_or(0);
                    if let Some(tail) = chunk.get(start_in_chunk..) {
                        sampled.update(tail);
                    }
                }
            }
            pos = pos.saturating_add(chunk.len() as u64);
        })?;
        if pos != bytes {
            return Err(DeviceError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "short read while hashing whole object",
            )));
        }
        let digest = Digest(*full.finalize().as_bytes());
        let sampled_digest = if two_ends {
            Digest(*sampled.finalize().as_bytes())
        } else {
            digest
        };
        Ok(Expected {
            signature: Signature {
                bytes,
                sampled: sampled_digest,
            },
            digest,
        })
    }

    /// Finds every `0x3000` object at `parent = 0` whose filename is
    /// [`ROOT_MARKER_FILENAME`], returning `(handle, size)` sorted ascending by
    /// handle. Includes oversized candidates so readers distinguish unreadable
    /// markers from absence and `write_marker` can clean them up.
    fn marker_handles(&mut self) -> Result<Vec<(u32, u64)>> {
        let handles =
            self.transport
                .get_object_handles(self.storage_id, Some(FMT_UNDEFINED), Some(0))?;
        let mut found = Vec::new();
        for handle in handles {
            let Ok(handle) = validate_object_handle(handle) else {
                continue;
            };
            let info = match self.transport.get_object_info(handle) {
                Ok(info) => info,
                Err(DeviceError::NotFound) => continue,
                Err(err) => return Err(err),
            };
            if info.parent == 0 && info.filename == ROOT_MARKER_FILENAME {
                found.push((handle, info.size));
            }
        }
        found.sort_unstable_by_key(|&(h, _)| h);
        Ok(found)
    }

    fn ensure_artists_loaded(&mut self, root: Token) -> Result<()> {
        if !self.supports_abstract_artist {
            return Ok(());
        }
        if self.artists.as_ref().is_some_and(|(r, _)| *r == root) {
            return Ok(());
        }
        let prefix = ritornel_root_prefix(root);
        let handles =
            self.transport
                .get_object_handles(self.storage_id, Some(FMT_ABSTRACT_ARTIST), None)?;
        let mut list = Vec::new();
        if handles.is_empty() {
            self.artists = Some((root, list));
            return Ok(());
        }

        let mut tokens: HashMap<u32, u128> = HashMap::new();
        for entry in self.bulk_prop_list(FMT_ABSTRACT_ARTIST, PROP_ZUNE_OWNERSHIP_TOKEN)? {
            if entry.prop != PROP_ZUNE_OWNERSHIP_TOKEN {
                continue;
            }
            if let PropValue::U128(token) = entry.value
                && let Some(prev) = tokens.insert(entry.handle, token)
                && prev != token
            {
                return Err(DeviceError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "conflicting artist token properties reported by device",
                )));
            }
        }
        let mut names: HashMap<u32, String> = HashMap::new();
        for entry in self.bulk_prop_list(FMT_ABSTRACT_ARTIST, PROP_NAME)? {
            if entry.prop == PROP_NAME
                && let PropValue::Str(name) = entry.value
            {
                names.insert(entry.handle, name);
            }
        }

        for handle in handles {
            let handle = validate_object_handle(handle)?;
            let token = tokens.get(&handle).copied().unwrap_or(0);
            let managed = (token >> 64) as u64 == prefix;
            // Index managed artists (owned by this root's 64-bit prefix) and
            // unmanaged artists (untokened or foreign-GUID) so linking can
            // reuse existing artists by name without creating duplicates; only
            // `managed` artists are ever deleted by GC.
            list.push(KnownArtist {
                handle,
                name: names.remove(&handle).unwrap_or_default(),
                token,
                managed,
            });
        }
        self.artists = Some((root, list));
        Ok(())
    }

    fn cached_artist_handle(&self, root: Token, name: &str) -> Option<u32> {
        let (_, artists) = self.artists.as_ref().filter(|(r, _)| *r == root)?;
        let wire_token = ritornel_artist_token(root, name);
        // Match managed artists by their 128-bit cryptographic ownership token
        // alone so wire truncation/trimming or omitted bulk Name never creates
        // duplicates. Unmanaged artists (preferring untokened built-in/user
        // artists over foreign-GUID entries) are reused read-only by name.
        artists
            .iter()
            .find(|a| a.managed && a.token == wire_token)
            .or_else(|| {
                artists
                    .iter()
                    .find(|a| !a.managed && a.token == 0 && a.name == name)
            })
            .or_else(|| artists.iter().find(|a| !a.managed && a.name == name))
            .map(|a| a.handle)
    }

    fn artist_extra_bytes(
        &self,
        root: Token,
        meta: Option<&TrackMetadata>,
        cluster_bytes: u64,
    ) -> u64 {
        if !self.supports_abstract_artist {
            return 0;
        }
        let Some(meta) = meta else {
            return 0;
        };
        let track_artist = normalized_artist_name(meta.artist.as_deref());
        let album_artist = meta.album_token.map(|_| {
            normalized_artist_name(
                meta.album_artist
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .or(meta.artist.as_deref()),
            )
        });
        let mut needed = 0u64;
        if self.cached_artist_handle(root, track_artist).is_none() {
            needed = needed.saturating_add(cluster_bytes);
        }
        if let Some(album_artist) = album_artist
            && album_artist != track_artist
            && self.cached_artist_handle(root, album_artist).is_none()
        {
            needed = needed.saturating_add(cluster_bytes);
        }
        needed
    }

    fn resolve_or_create_artist(
        &mut self,
        root: Token,
        raw_name: Option<&str>,
    ) -> Result<Option<u32>> {
        if !self.supports_abstract_artist {
            return Ok(None);
        }
        self.ensure_artists_loaded(root)?;
        let name = normalized_artist_name(raw_name);
        if let Some(handle) = self.cached_artist_handle(root, name) {
            return Ok(Some(handle));
        }
        let wire_token = ritornel_artist_token(root, name);
        let mut opl = PropListBuilder::new();
        opl.push_u128(0, PROP_ZUNE_OWNERSHIP_TOKEN, wire_token);
        opl.push_str(0, PROP_OBJECT_FILE_NAME, &sanitize_artist_filename(name));
        opl.push_str(0, PROP_NAME, name);
        let (code, params) = self.transport.execute_with_send(
            OP_SEND_OBJECT_PROP_LIST,
            &[self.storage_id, 0, u32::from(FMT_ABSTRACT_ARTIST), 0, 0],
            &opl.finish(),
        )?;
        check_response(code, "SendObjectPropList(0xB218)")?;
        let artist_handle = validate_object_handle(params.get(2).copied().ok_or_else(|| {
            DeviceError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "SendObjectPropList(0xB218) returned no object handle",
            ))
        })?)?;
        if self.is_known_handle(artist_handle) {
            return Err(DeviceError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "SendObjectPropList(0xB218) returned an already-known object handle",
            )));
        }
        if let Err(err) = self.transport.send_object_bytes(&[]) {
            let _ = self.delete_object_checked(artist_handle);
            return Err(err);
        }
        if let Some((_, artists)) = &mut self.artists {
            artists.push(KnownArtist {
                handle: artist_handle,
                name: name.to_owned(),
                token: wire_token,
                managed: true,
            });
        }
        Ok(Some(artist_handle))
    }

    fn artist_ref_formats(&self) -> Vec<u16> {
        let mut formats = Vec::new();
        for &fmt in &self.playback_formats {
            // Skip folders (0x3001), undefined/marker files (0x3000), artist
            // objects themselves (0xB218), and still images (0x3800..=0x38FF).
            if fmt == FMT_UNDEFINED
                || fmt == 0x3001
                || fmt == FMT_ABSTRACT_ARTIST
                || (0x3800..=0x38ff).contains(&fmt)
            {
                continue;
            }
            formats.push(fmt);
        }
        for required in [FMT_MP3, FMT_ABSTRACT_AUDIO_ALBUM] {
            if !formats.contains(&required) {
                formats.push(required);
            }
        }
        formats.sort_unstable();
        formats.dedup();
        formats
    }

    fn collect_artist_refs_for_format(
        &mut self,
        format: u16,
        referenced: &mut HashSet<u32>,
    ) -> Result<()> {
        let handles = match self
            .transport
            .get_object_handles(self.storage_id, Some(format), None)
        {
            Ok(handles) => handles,
            Err(DeviceError::Unsupported) => return Ok(()),
            Err(err) => return Err(err),
        };
        if handles.is_empty() {
            return Ok(());
        }
        let mut seen: HashMap<u32, u32> = HashMap::with_capacity(handles.len());
        match self.bulk_prop_list(format, PROP_ZUNE_ARTIST_ID) {
            Ok(entries) => {
                for entry in entries {
                    if entry.prop == PROP_ZUNE_ARTIST_ID
                        && let PropValue::U32(artist_handle) = entry.value
                    {
                        seen.insert(entry.handle, artist_handle);
                    }
                }
            }
            Err(DeviceError::Unsupported) => {}
            Err(err) => return Err(err),
        }
        for handle in handles {
            let handle = validate_object_handle(handle)?;
            let artist_handle = match seen.get(&handle).copied() {
                Some(id) => id,
                None => match self
                    .transport
                    .get_object_prop_value(handle, PROP_ZUNE_ARTIST_ID)
                {
                    Ok(raw) => parse_u32_prop(&raw)?,
                    Err(DeviceError::NotFound) => continue,
                    Err(DeviceError::Unsupported) => return Ok(()),
                    Err(err) => return Err(err),
                },
            };
            if artist_handle != 0 {
                referenced.insert(artist_handle);
            }
        }
        Ok(())
    }

    /// Best-effort cleanup of Ritornel-managed `0xB218` artist objects on Zune
    /// HD that are no longer referenced by any audio, video, or album object.
    fn gc_unused_managed_artists(&mut self, root: Token) {
        if !self.supports_abstract_artist {
            return;
        }
        if self.ensure_artists_loaded(root).is_err() {
            self.artists = None;
            return;
        }
        let managed_handles: Vec<u32> = self
            .artists
            .as_ref()
            .map(|(_, artists)| {
                artists
                    .iter()
                    .filter(|a| a.managed)
                    .map(|a| a.handle)
                    .collect()
            })
            .unwrap_or_default();
        if managed_handles.is_empty() {
            return;
        }
        let mut referenced = HashSet::new();
        for format in self.artist_ref_formats() {
            if self
                .collect_artist_refs_for_format(format, &mut referenced)
                .is_err()
            {
                self.artists = None;
                return;
            }
        }
        for artist_handle in managed_handles {
            if referenced.contains(&artist_handle) {
                continue;
            }
            match self.delete_object_checked(artist_handle) {
                Ok(()) | Err(DeviceError::NotFound) => {
                    if let Some((_, artists)) = &mut self.artists {
                        artists.retain(|a| a.handle != artist_handle);
                    }
                }
                Err(_) => {
                    self.artists = None;
                    return;
                }
            }
        }
    }

    fn ensure_albums_loaded(&mut self, root: Token) -> Result<()> {
        if self.albums.as_ref().is_some_and(|(r, _)| *r == root) {
            return Ok(());
        }
        let prefix = ritornel_root_prefix(root);
        let handles = self.transport.get_object_handles(
            self.storage_id,
            Some(FMT_ABSTRACT_AUDIO_ALBUM),
            None,
        )?;
        let mut list = Vec::new();
        if handles.is_empty() {
            self.albums = Some((root, list));
            return Ok(());
        }

        let mut tokens: HashMap<u32, u128> = HashMap::new();
        for entry in self.bulk_prop_list(FMT_ABSTRACT_AUDIO_ALBUM, PROP_ZUNE_OWNERSHIP_TOKEN)? {
            if entry.prop != PROP_ZUNE_OWNERSHIP_TOKEN {
                continue;
            }
            if let PropValue::U128(token) = entry.value
                && let Some(prev) = tokens.insert(entry.handle, token)
                && prev != token
            {
                return Err(DeviceError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "conflicting album token properties reported by device",
                )));
            }
        }
        let mut names: HashMap<u32, String> = HashMap::new();
        for entry in self.bulk_prop_list(FMT_ABSTRACT_AUDIO_ALBUM, PROP_NAME)? {
            if entry.prop == PROP_NAME
                && let PropValue::Str(name) = entry.value
            {
                names.insert(entry.handle, name);
            }
        }
        let mut artists: HashMap<u32, String> = HashMap::new();
        for entry in self.bulk_prop_list(FMT_ABSTRACT_AUDIO_ALBUM, PROP_ARTIST)? {
            if entry.prop == PROP_ARTIST
                && let PropValue::Str(artist) = entry.value
            {
                artists.insert(entry.handle, artist);
            }
        }
        let mut artist_handles: HashMap<u32, u32> = HashMap::new();
        if self.supports_abstract_artist {
            for entry in self.bulk_prop_list(FMT_ABSTRACT_AUDIO_ALBUM, PROP_ZUNE_ARTIST_ID)? {
                if entry.prop == PROP_ZUNE_ARTIST_ID
                    && let PropValue::U32(artist_handle) = entry.value
                {
                    artist_handles.insert(entry.handle, artist_handle);
                }
            }
        }

        for handle in handles {
            let handle = validate_object_handle(handle)?;
            let token = tokens.get(&handle).copied().unwrap_or(0);
            // Only albums stamped with this Ritornel root's 64-bit prefix are
            // indexed or touched. Untokened user albums (0), foreign non-zero
            // GUIDs, and albums from other roots/epochs are skipped.
            if (token >> 64) as u64 != prefix {
                continue;
            }
            let (code, _, data) = self
                .transport
                .execute_with_receive(OP_GET_OBJECT_REFERENCES, &[handle])?;
            if code == RESP_INVALID_OBJECT_HANDLE {
                continue;
            }
            check_response(code, "GetObjectReferences")?;
            let refs = parse_u32_array(&data)?;
            list.push(ManagedAlbum {
                token,
                handle,
                name: names.remove(&handle).unwrap_or_default(),
                artist: artists.remove(&handle).unwrap_or_default(),
                artist_handle: artist_handles.remove(&handle),
                refs,
                // Cover art is fetched lazily only when this album is modified.
                cover_hash: None,
            });
        }
        self.albums = Some((root, list));
        Ok(())
    }

    fn set_object_references(&mut self, album_handle: u32, refs: &[u32]) -> Result<()> {
        let album_handle = validate_object_handle(album_handle)?;
        let payload = encode_u32_array(refs);
        let (code, _) = self.transport.execute_with_send(
            OP_SET_OBJECT_REFERENCES,
            &[album_handle],
            &payload,
        )?;
        check_response(code, "SetObjectReferences")
    }

    fn fetch_album_cover_hash(&mut self, album_handle: u32) -> Result<Option<Digest>> {
        let raw = self
            .transport
            .get_object_prop_value(album_handle, PROP_SAMPLE_DATA)?;
        let jpeg = parse_auint8(&raw)?;
        if jpeg.is_empty() {
            Ok(None)
        } else {
            Ok(Some(Digest(*blake3::hash(&jpeg).as_bytes())))
        }
    }

    fn detach_track_from_managed_albums(
        &mut self,
        root: Token,
        track_handle: u32,
        keep_handle: Option<u32>,
    ) -> Result<()> {
        self.ensure_albums_loaded(root)?;
        let affected: Vec<(u32, Vec<u32>)> = self
            .albums
            .as_ref()
            .map(|(_, albums)| {
                albums
                    .iter()
                    .filter(|album| {
                        Some(album.handle) != keep_handle && album.refs.contains(&track_handle)
                    })
                    .map(|album| {
                        let next_refs: Vec<u32> = album
                            .refs
                            .iter()
                            .copied()
                            .filter(|h| *h != track_handle)
                            .collect();
                        (album.handle, next_refs)
                    })
                    .collect()
            })
            .unwrap_or_default();

        for (album_handle, next_refs) in affected {
            match self.set_object_references(album_handle, &next_refs) {
                Ok(()) | Err(DeviceError::NotFound) => {}
                Err(err) => {
                    self.albums = None;
                    return Err(err);
                }
            }
            if next_refs.is_empty() {
                // Zune auto-GCs empty 0xBA03 albums on session close; delete
                // proactively and ignore NotFound if already collected.
                match self.delete_object_checked(album_handle) {
                    Ok(()) | Err(DeviceError::NotFound) => {}
                    Err(err) => {
                        self.albums = None;
                        return Err(err);
                    }
                }
                if let Some((_, albums)) = &mut self.albums {
                    albums.retain(|a| a.handle != album_handle);
                }
            } else if let Some(album) = self
                .albums
                .as_mut()
                .and_then(|(_, albums)| albums.iter_mut().find(|a| a.handle == album_handle))
            {
                album.refs = next_refs;
            }
        }
        Ok(())
    }

    fn create_managed_album(
        &mut self,
        wire_token: u128,
        track_handle: u32,
        spec: &AlbumSpec<'_>,
    ) -> Result<u32> {
        let mut opl = PropListBuilder::new();
        opl.push_u128(0, PROP_ZUNE_OWNERSHIP_TOKEN, wire_token);
        opl.push_str(
            0,
            PROP_OBJECT_FILE_NAME,
            &sanitize_album_filename(spec.name),
        );
        opl.push_str(0, PROP_NAME, spec.name);
        if self.supports_abstract_artist {
            if let Some(artist_handle) = spec.artist_handle {
                opl.push_u32(0, PROP_ZUNE_ARTIST_ID, artist_handle);
            }
        } else {
            opl.push_str(0, PROP_ARTIST, spec.artist);
        }
        if spec.cover_bytes.is_some() {
            opl.push_u16(0, PROP_SAMPLE_FORMAT, FMT_JPEG);
        }
        let (code, params) = self.transport.execute_with_send(
            OP_SEND_OBJECT_PROP_LIST,
            &[
                self.storage_id,
                0,
                u32::from(FMT_ABSTRACT_AUDIO_ALBUM),
                0,
                0,
            ],
            &opl.finish(),
        )?;
        check_response(code, "SendObjectPropList(0xBA03)")?;
        let album_handle = validate_object_handle(params.get(2).copied().ok_or_else(|| {
            DeviceError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "SendObjectPropList(0xBA03) returned no object handle",
            ))
        })?)?;
        if self.is_known_handle(album_handle) {
            return Err(DeviceError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "SendObjectPropList(0xBA03) returned an already-known object handle",
            )));
        }

        let finish = (|| -> Result<()> {
            self.transport.send_object_bytes(&[])?;
            if let Some(jpeg) = spec.cover_bytes {
                self.transport.set_object_prop_value(
                    album_handle,
                    PROP_SAMPLE_DATA,
                    &encode_auint8(jpeg),
                )?;
            }
            self.set_object_references(album_handle, &[track_handle])?;
            Ok(())
        })();

        if let Err(err) = finish {
            let _ = self.delete_object_checked(album_handle);
            return Err(err);
        }

        if let Some((_, albums)) = &mut self.albums {
            albums.push(ManagedAlbum {
                token: wire_token,
                handle: album_handle,
                name: spec.name.to_owned(),
                artist: spec.artist.to_owned(),
                artist_handle: spec.artist_handle,
                refs: vec![track_handle],
                cover_hash: Some(spec.desired_cover_hash),
            });
        }
        Ok(album_handle)
    }

    fn update_existing_managed_album(
        &mut self,
        album_handle: u32,
        track_handle: u32,
        spec: &AlbumSpec<'_>,
    ) -> Result<()> {
        let snapshot = self
            .albums
            .as_ref()
            .and_then(|(_, albums)| albums.iter().find(|a| a.handle == album_handle))
            .cloned()
            .ok_or(DeviceError::NotFound)?;

        let mut touched_device = false;

        // 1. Add track reference first so the track is linked before any
        //    cosmetic update or detachment from an old album.
        if !snapshot.refs.contains(&track_handle) {
            let mut next_refs = snapshot.refs.clone();
            next_refs.push(track_handle);
            self.set_object_references(album_handle, &next_refs)?;
            touched_device = true;
            if let Some(entry) = self
                .albums
                .as_mut()
                .and_then(|(_, albums)| albums.iter_mut().find(|a| a.handle == album_handle))
            {
                entry.refs = next_refs;
            }
        }

        // 2. Update album title / artist if changed.
        let artist_changed = if self.supports_abstract_artist {
            snapshot.artist_handle != spec.artist_handle
        } else {
            snapshot.artist != spec.artist
        };
        if snapshot.name != spec.name || artist_changed {
            let mut opl = PropListBuilder::new();
            opl.push_str(album_handle, PROP_NAME, spec.name);
            if self.supports_abstract_artist {
                if let Some(artist_handle) = spec.artist_handle {
                    opl.push_u32(album_handle, PROP_ZUNE_ARTIST_ID, artist_handle);
                }
            } else {
                opl.push_str(album_handle, PROP_ARTIST, spec.artist);
            }
            let (code, _) =
                self.transport
                    .execute_with_send(OP_SET_OBJECT_PROP_LIST, &[], &opl.finish())?;
            check_response(code, "SetObjectPropList(0xBA03)")?;
            touched_device = true;
            if let Some(entry) = self
                .albums
                .as_mut()
                .and_then(|(_, albums)| albums.iter_mut().find(|a| a.handle == album_handle))
            {
                entry.name = spec.name.to_owned();
                entry.artist = spec.artist.to_owned();
                entry.artist_handle = spec.artist_handle;
            }
        }

        // 3. Lazy-load current cover hash if not yet fetched, then update if different.
        let current_cover =
            match snapshot.cover_hash {
                Some(known) => known,
                None => {
                    let fetched = self.fetch_album_cover_hash(album_handle)?;
                    touched_device = true;
                    if let Some(entry) = self.albums.as_mut().and_then(|(_, albums)| {
                        albums.iter_mut().find(|a| a.handle == album_handle)
                    }) {
                        entry.cover_hash = Some(fetched);
                    }
                    fetched
                }
            };
        if current_cover != spec.desired_cover_hash {
            if let Some(jpeg) = spec.cover_bytes {
                if current_cover.is_none() {
                    self.transport.set_object_prop_value(
                        album_handle,
                        PROP_SAMPLE_FORMAT,
                        &FMT_JPEG.to_le_bytes(),
                    )?;
                }
                self.transport.set_object_prop_value(
                    album_handle,
                    PROP_SAMPLE_DATA,
                    &encode_auint8(jpeg),
                )?;
            } else {
                self.transport.set_object_prop_value(
                    album_handle,
                    PROP_SAMPLE_DATA,
                    &encode_auint8(&[]),
                )?;
            }
            touched_device = true;
            if let Some(entry) = self
                .albums
                .as_mut()
                .and_then(|(_, albums)| albums.iter_mut().find(|a| a.handle == album_handle))
            {
                entry.cover_hash = Some(spec.desired_cover_hash);
            }
        }
        if !touched_device {
            let _ = self.transport.get_object_info(album_handle)?;
        }
        Ok(())
    }

    fn primary_managed_album(
        &self,
        wire_token: u128,
        track_handle: Option<u32>,
    ) -> Option<(u32, Option<Option<Digest>>)> {
        self.albums.as_ref().and_then(|(_, albums)| {
            albums
                .iter()
                .filter(|a| a.token == wire_token)
                .max_by_key(|a| {
                    (
                        track_handle.is_some_and(|h| a.refs.contains(&h)),
                        !a.refs.is_empty(),
                        a.handle,
                    )
                })
                .map(|a| (a.handle, a.cover_hash))
        })
    }

    fn album_extra_bytes(
        &self,
        root: Token,
        meta: Option<&TrackMetadata>,
        cluster_bytes: u64,
    ) -> u64 {
        let Some(token) = meta.and_then(|m| m.album_token) else {
            return 0;
        };
        let wire = ritornel_album_token(root, token);
        let exists = self
            .albums
            .as_ref()
            .is_some_and(|(_, albums)| albums.iter().any(|a| a.token == wire));
        if exists { 0 } else { cluster_bytes }
    }

    /// Checks whether the device has enough free room (preserving
    /// `authority.reserve_bytes`) for the audio payload plus any new `0xBA03`
    /// album object, new Zune HD `0xB218` artist object(s), and new or changed
    /// `0xDC86` cover art.
    ///
    /// `target_track_handle` is passed by `retag` so cover-budget inspection
    /// resolves the exact same primary album handle that `sync_album_for_track`
    /// will update when duplicate managed albums share a token.
    ///
    /// When `require_reserve_when_empty` is `false` (used by `retag`), pure
    /// in-place metadata updates whose total storage budget is zero are allowed
    /// even when free space is already below `authority.reserve_bytes`.
    fn check_write_budget(
        &mut self,
        authority: &Authority,
        expected_audio_bytes: u64,
        meta: Option<&TrackMetadata>,
        freed_object_bytes: Option<u64>,
        require_reserve_when_empty: bool,
        target_track_handle: Option<u32>,
    ) -> Result<()> {
        let room = self.storage()?;
        let freed = freed_object_bytes.map_or(0, |b| on_disk(b, room.cluster_bytes));
        let audio_bytes = on_disk(expected_audio_bytes, room.cluster_bytes);
        let album_bytes = self.album_extra_bytes(authority.root, meta, room.cluster_bytes);
        let artist_bytes = self.artist_extra_bytes(authority.root, meta, room.cluster_bytes);

        let available = u128::from(room.free_bytes) + u128::from(freed);
        let reserve = u128::from(authority.reserve_bytes);
        let base_bytes =
            u128::from(audio_bytes) + u128::from(album_bytes) + u128::from(artist_bytes);
        if (base_bytes > 0 || require_reserve_when_empty) && available < base_bytes + reserve {
            return Err(DeviceError::NoSpace);
        }

        let available_for_cover = available
            .saturating_sub(base_bytes + reserve)
            .min(u128::from(u64::MAX)) as u64;
        let cover_bytes = self.album_cover_extra_bytes(
            authority.root,
            meta,
            room.cluster_bytes,
            available_for_cover,
            target_track_handle,
        )?;
        let total_bytes = base_bytes + u128::from(cover_bytes);
        if (total_bytes > 0 || require_reserve_when_empty) && available < total_bytes + reserve {
            return Err(DeviceError::NoSpace);
        }

        Ok(())
    }

    /// Returns the extra bytes needed if `meta`'s cover art must be written to
    /// its managed `0xBA03` album (0 when the primary album already holds the
    /// exact cover bytes, avoiding premature `NoSpace` rejections).
    fn album_cover_extra_bytes(
        &mut self,
        root: Token,
        meta: Option<&TrackMetadata>,
        cluster_bytes: u64,
        available_for_cover: u64,
        target_track_handle: Option<u32>,
    ) -> Result<u64> {
        let Some(meta) = meta else {
            return Ok(0);
        };
        let Some(jpeg) = meta.cover_jpeg.as_deref().filter(|b| !b.is_empty()) else {
            return Ok(0);
        };
        let Some(token) = meta.album_token else {
            return Ok(0);
        };
        let cover_bytes = on_disk(jpeg.len() as u64, cluster_bytes);
        if available_for_cover >= cover_bytes {
            return Ok(cover_bytes);
        }
        // Only fetch cover art lazily when space is tight enough to matter.
        let wire = ritornel_album_token(root, token);
        let desired = Some(Digest(*blake3::hash(jpeg).as_bytes()));
        let unchanged =
            match self.primary_managed_album(wire, target_track_handle) {
                Some((_, Some(known))) => known == desired,
                Some((album_handle, None)) => {
                    let fetched = self.fetch_album_cover_hash(album_handle)?;
                    if let Some(entry) = self.albums.as_mut().and_then(|(_, albums)| {
                        albums.iter_mut().find(|a| a.handle == album_handle)
                    }) {
                        entry.cover_hash = Some(fetched);
                    }
                    fetched == desired
                }
                None => false,
            };
        Ok(if unchanged { 0 } else { cover_bytes })
    }

    fn verify_carried_usage(&mut self, handle: u32, carry: CarryUsage) -> Result<()> {
        let actual_count = parse_u32_prop(
            &self
                .transport
                .get_object_prop_value(handle, PROP_USE_COUNT)?,
        )?;
        if actual_count != carry.play_count {
            self.transport.set_object_prop_value(
                handle,
                PROP_USE_COUNT,
                &carry.play_count.to_le_bytes(),
            )?;
            let reread = parse_u32_prop(
                &self
                    .transport
                    .get_object_prop_value(handle, PROP_USE_COUNT)?,
            )?;
            if reread != carry.play_count {
                return Err(DeviceError::Io(io::Error::other(format!(
                    "device did not retain carried UseCount (wanted {}, read {})",
                    carry.play_count, reread
                ))));
            }
        }
        let actual_rating =
            parse_u16_prop(&self.transport.get_object_prop_value(handle, PROP_RATING)?)?;
        if actual_rating != carry.rating {
            self.transport.set_object_prop_value(
                handle,
                PROP_RATING,
                &carry.rating.to_le_bytes(),
            )?;
            let reread =
                parse_u16_prop(&self.transport.get_object_prop_value(handle, PROP_RATING)?)?;
            if reread != carry.rating {
                return Err(DeviceError::Io(io::Error::other(format!(
                    "device did not retain carried Rating (wanted {}, read {})",
                    carry.rating, reread
                ))));
            }
        }
        Ok(())
    }

    fn ensure_room_for_album_recreation(
        &mut self,
        reserve_bytes: u64,
        cover_bytes: Option<&[u8]>,
    ) -> Result<()> {
        let room = self.storage()?;
        let cover_on_disk =
            cover_bytes.map_or(0, |jpeg| on_disk(jpeg.len() as u64, room.cluster_bytes));
        let needed =
            u128::from(room.cluster_bytes) + u128::from(cover_on_disk) + u128::from(reserve_bytes);
        if u128::from(room.free_bytes) < needed {
            return Err(DeviceError::NoSpace);
        }
        Ok(())
    }

    fn sync_album_for_track(
        &mut self,
        root: Token,
        reserve_bytes: u64,
        track_handle: u32,
        meta: &TrackMetadata,
    ) -> Result<()> {
        let Some(token) = meta.album_token else {
            return self.detach_track_from_managed_albums(root, track_handle, None);
        };
        self.ensure_albums_loaded(root)?;
        let wire_token = ritornel_album_token(root, token);
        let album_name = meta
            .album
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("Unknown Album");
        let album_artist = normalized_artist_name(
            meta.album_artist
                .as_deref()
                .filter(|s| !s.is_empty())
                .or(meta.artist.as_deref()),
        );
        let artist_handle = self.resolve_or_create_artist(root, Some(album_artist))?;
        let cover_bytes = meta.cover_jpeg.as_deref().filter(|b| !b.is_empty());
        let desired_cover_hash = cover_bytes.map(|b| Digest(*blake3::hash(b).as_bytes()));
        let spec = AlbumSpec {
            name: album_name,
            artist: album_artist,
            artist_handle,
            cover_bytes,
            desired_cover_hash,
        };

        // Pick the primary managed album handle for this token (preferring one
        // that already holds track references if duplicate handles ever exist).
        let existing_handle = self
            .primary_managed_album(wire_token, Some(track_handle))
            .map(|(handle, _)| handle);

        // Link to the destination album FIRST so an error never leaves the
        // track detached from its previous album.
        let target_handle = match existing_handle {
            Some(album_handle) => {
                match self.update_existing_managed_album(album_handle, track_handle, &spec) {
                    Ok(()) => album_handle,
                    Err(DeviceError::NotFound) => {
                        // Firmware collected this album out from under us; evict
                        // the stale cache entry and re-check room before recreating.
                        if let Some((_, albums)) = &mut self.albums {
                            albums.retain(|a| a.handle != album_handle);
                        }
                        if let Err(err) =
                            self.ensure_room_for_album_recreation(reserve_bytes, spec.cover_bytes)
                        {
                            self.albums = None;
                            return Err(err);
                        }
                        self.create_managed_album(wire_token, track_handle, &spec)?
                    }
                    Err(err) => {
                        self.albums = None;
                        return Err(err);
                    }
                }
            }
            None => self.create_managed_album(wire_token, track_handle, &spec)?,
        };

        // Now detach from any other managed album handles (including any old
        // album or duplicate handle for the same token).
        self.detach_track_from_managed_albums(root, track_handle, Some(target_handle))
    }

    fn append_track_props(
        &self,
        opl: &mut PropListBuilder,
        handle: u32,
        meta: &TrackMetadata,
        track_artist_handle: Option<u32>,
        include_carry: bool,
        clear_missing: bool,
    ) {
        // Zune derives AlbumName (0xDC9A) and AlbumArtist (0xDC9B) from the
        // linked 0xBA03 album object and rejects writes to them on MP3s;
        // OriginalReleaseDate (0xDC99) is not supported on Zune audio.
        // On Zune HD (`supports_abstract_artist`), Artist (0xDC46) is derived
        // from the `0xB218` handle written to ArtistId (0xDAB9).
        let push_opt_str = |opl: &mut PropListBuilder, prop: u16, value: Option<&str>| {
            if let Some(text) = value {
                opl.push_str(handle, prop, text);
            } else if clear_missing {
                opl.push_str(handle, prop, "");
            }
        };
        push_opt_str(opl, PROP_NAME, meta.title.as_deref());
        if self.supports_abstract_artist {
            if let Some(artist_handle) = track_artist_handle {
                opl.push_u32(handle, PROP_ZUNE_ARTIST_ID, artist_handle);
            }
        } else {
            push_opt_str(opl, PROP_ARTIST, meta.artist.as_deref());
        }
        if let Some(track) = meta.track.and_then(|t| u16::try_from(t).ok()) {
            opl.push_u16(handle, PROP_TRACK, track);
        } else if clear_missing {
            opl.push_u16(handle, PROP_TRACK, 0);
        }
        push_opt_str(opl, PROP_GENRE, meta.genre.as_deref());
        if let Some(duration_ms) = meta.duration_ms {
            opl.push_u32(handle, PROP_DURATION, duration_ms);
        }
        if include_carry && let Some(carry) = meta.carry {
            opl.push_u32(handle, PROP_USE_COUNT, carry.play_count);
            opl.push_u16(handle, PROP_RATING, carry.rating);
        }
    }

    /// Verifies `handle` matches `expected`, deletes the MP3 first so a failed
    /// delete leaves its album and cover intact, and then best-effort tidies
    /// managed album references.
    fn delete_verified_handle(
        &mut self,
        root: Token,
        puoid: u128,
        handle: u32,
        expected: Signature,
    ) -> Result<()> {
        let info = match self.transport.get_object_info(handle) {
            Ok(info) => info,
            Err(DeviceError::NotFound) => return Err(DeviceError::Conflict(None)),
            Err(err) => return Err(err),
        };
        let found = self.signature_of_handle(handle, info.size)?;
        if found != expected {
            return Err(DeviceError::Conflict(Some(found)));
        }
        self.delete_already_verified_handle(root, puoid, handle)
    }

    fn delete_already_verified_handle(
        &mut self,
        root: Token,
        puoid: u128,
        handle: u32,
    ) -> Result<()> {
        self.delete_object_checked(handle)?;
        self.by_puoid.remove(&puoid);
        if self
            .detach_track_from_managed_albums(root, handle, None)
            .is_err()
        {
            self.albums = None;
        }
        if self.supports_abstract_artist {
            self.artist_gc_dirty = Some(root);
        }
        Ok(())
    }

    fn rollback_new_handle(&mut self, root: Token, handle: u32) {
        if self.is_known_handle(handle) {
            return;
        }
        let _ = self.delete_object_checked(handle);
        if self
            .detach_track_from_managed_albums(root, handle, None)
            .is_err()
        {
            self.albums = None;
        }
        self.gc_unused_managed_artists(root);
    }
}

impl DeviceSession for ZuneSession {
    fn probe(&mut self) -> Result<Probe> {
        let info = self.transport.get_device_info()?;
        let friendly = self
            .transport
            .get_device_prop_string(DEV_PROP_FRIENDLY_NAME)?
            .filter(|s| !s.trim().is_empty());
        let storage = self.transport.get_storage_info(self.storage_id)?;
        let mut raw = vec![
            (
                "usb.vendor_id".to_owned(),
                format!("0x{:04x}", self.endpoint.vendor_id),
            ),
            (
                "usb.product_id".to_owned(),
                format!("0x{:04x}", self.endpoint.product_id),
            ),
        ];
        if let Some(serial) = &self.endpoint.serial {
            raw.push(("usb.serial".to_owned(), serial.clone()));
        }
        if let Some(vendor) = &self.endpoint.vendor {
            raw.push(("usb.vendor".to_owned(), vendor.clone()));
        }
        if let Some(product) = &self.endpoint.product {
            raw.push(("usb.product".to_owned(), product.clone()));
        }
        if let Some(speed) = &self.endpoint.speed {
            raw.push(("usb.speed".to_owned(), speed.clone()));
        }
        for (name, val) in [
            ("device.manufacturer", &info.manufacturer),
            ("device.model", &info.model),
            ("device.version", &info.device_version),
            ("device.serial", &info.serial_number),
            ("storage.description", &storage.description),
            ("storage.volume_id", &storage.volume_identifier),
        ] {
            if !val.is_empty() {
                raw.push((name.to_owned(), val.clone()));
            }
        }
        if let Some(name) = friendly {
            raw.push(("device.friendly_name".to_owned(), name));
        }

        let model = (!info.model.trim().is_empty()).then_some(info.model);
        let firmware = (!info.device_version.trim().is_empty()).then_some(info.device_version);
        Ok(Probe {
            model,
            firmware,
            mode: Some("mtpz".to_owned()),
            logging: Logging::On,
            log_clock: None,
            clock: None,
            notes: Vec::new(),
            raw,
        })
    }

    fn inventory(
        &mut self,
        scope: &InventoryScope,
        cursor: Option<u64>,
        stopped: &dyn Fn() -> bool,
    ) -> Result<InventoryPage> {
        if cursor.is_some() {
            return Ok(InventoryPage::default());
        }
        // Invalidate any prior inventory authority and cached album/artist
        // state BEFORE starting enumeration, as required by
        // `DeviceSession::inventory`.
        self.inventory = None;
        self.albums = None;
        self.artists = None;
        self.artist_gc_dirty = None;
        let objects = self.refresh_mp3_index(stopped)?;
        self.inventory = Some(scope.inventory);
        Ok(InventoryPage {
            objects,
            next: None,
        })
    }

    fn stat(&mut self, keys: &[ObjectKey]) -> Result<Vec<Option<Object>>> {
        self.ensure_handles_loaded()?;
        // `stat` promises an independent check against the device; refresh the
        // handle index once per batch if any requested key is absent from cache.
        let mut refreshed = false;
        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            let puoid = Self::persistent_id(key)?;
            let mut handle = self.by_puoid.get(&puoid).copied();
            if handle.is_none() && !refreshed {
                let _ = self.refresh_mp3_index(&|| false)?;
                refreshed = true;
                handle = self.by_puoid.get(&puoid).copied();
            }
            let Some(handle) = handle else {
                out.push(None);
                continue;
            };
            match self.transport.get_object_info(handle) {
                Ok(info) => {
                    out.push(Some(Object {
                        key: key.clone(),
                        path: info.filename,
                        bytes: info.size,
                        modified_ms: None,
                    }));
                }
                Err(DeviceError::NotFound) => {
                    self.by_puoid.remove(&puoid);
                    out.push(None);
                }
                Err(err) => return Err(err),
            }
        }
        Ok(out)
    }

    fn read_range(&mut self, key: &ObjectKey, offset: u64, len: usize) -> Result<Vec<u8>> {
        let (_, handle) = self.handle_for(key)?;
        if len == 0 {
            return Ok(Vec::new());
        }
        let info = self.transport.get_object_info(handle)?;
        if offset >= info.size {
            return Ok(Vec::new());
        }
        let available = usize::try_from(info.size - offset).unwrap_or(usize::MAX);
        let want = len.min(available);
        let mut out = Vec::with_capacity(want.min(PARTIAL_READ_CHUNK));
        self.read_partial_exact(handle, offset, want, |chunk| out.extend_from_slice(chunk))?;
        Ok(out)
    }

    fn signature(&mut self, key: &ObjectKey) -> Result<Signature> {
        let (_, handle) = self.handle_for(key)?;
        let info = self.transport.get_object_info(handle)?;
        self.signature_of_handle(handle, info.size)
    }

    fn whole(&mut self, key: &ObjectKey) -> Result<Expected> {
        let (_, handle) = self.handle_for(key)?;
        let info = self.transport.get_object_info(handle)?;
        self.whole_of_handle(handle, info.size)
    }

    fn storage(&mut self) -> Result<Storage> {
        let info = self.transport.get_storage_info(self.storage_id)?;
        Ok(Storage {
            total_bytes: info.max_capacity,
            free_bytes: info.free_space_bytes,
            cluster_bytes: ZUNE_CLUSTER_BYTES,
        })
    }

    fn read_marker(&mut self, marker: Marker) -> Result<Option<String>> {
        match marker {
            Marker::Root => {
                let handles = self.marker_handles()?;
                if handles.is_empty() {
                    return Ok(None);
                }
                let mut best_valid: Option<((u64, bool, u32), String)> = None;
                let mut first_raw_utf8: Option<String> = None;
                let mut saw_unreadable = false;
                for (handle, size) in handles {
                    if size > MAX_MARKER_BYTES {
                        saw_unreadable = true;
                        continue;
                    }
                    let bytes = match self.transport.get_object(handle) {
                        Ok(bytes) => bytes,
                        Err(DeviceError::NotFound) => continue,
                        Err(err) => return Err(err),
                    };
                    if bytes.len() as u64 > MAX_MARKER_BYTES {
                        saw_unreadable = true;
                        continue;
                    }
                    let Ok(text) = String::from_utf8(bytes) else {
                        saw_unreadable = true;
                        continue;
                    };
                    if let Ok(parsed) = RootMarker::parse(&text) {
                        let rank = (parsed.epoch, parsed.run.is_some(), handle);
                        if best_valid
                            .as_ref()
                            .is_none_or(|(best_rank, _)| rank > *best_rank)
                        {
                            best_valid = Some((rank, text));
                        }
                    } else if first_raw_utf8.is_none() {
                        first_raw_utf8 = Some(text);
                    }
                }
                if let Some((_, text)) = best_valid {
                    Ok(Some(text))
                } else if let Some(raw) = first_raw_utf8 {
                    Ok(Some(raw))
                } else if saw_unreadable {
                    // Present on the device but oversized or non-UTF-8: return
                    // unparseable text rather than reporting the marker absent.
                    Ok(Some(String::new()))
                } else {
                    Ok(None)
                }
            }
        }
    }

    fn put(
        &mut self,
        authority: &Authority,
        put: Put<'_>,
        progress: &dyn Progress,
    ) -> Result<Object> {
        // Strictly pre-publish checks: NotAuthorized, NoSpace, Unsupported,
        // Conflict (on old target), pre-transfer Cancelled, and 0-byte
        // DigestMismatch leave the device completely untouched.
        self.authorised(authority)?;
        let expected_bytes = put.expected.signature.bytes;
        if expected_bytes > u64::from(u32::MAX) {
            return Err(DeviceError::NoSpace);
        }
        if put.metadata.is_some() || put.replaces.is_some() {
            self.ensure_albums_loaded(authority.root)?;
            self.ensure_artists_loaded(authority.root)?;
        }

        let freed_bytes = put
            .replaces
            .filter(|old| old.delete_first)
            .map(|old| old.signature.bytes);
        self.check_write_budget(
            authority,
            expected_bytes,
            put.metadata,
            freed_bytes,
            true,
            None,
        )?;
        if progress.cancelled() {
            return Err(DeviceError::Cancelled);
        }

        // Verify replacement target exists and matches before mutating.
        let replaced = match put.replaces {
            Some(old) => {
                let puoid = Self::persistent_id(old.key)?;
                self.ensure_handles_loaded()?;
                let handle = self
                    .by_puoid
                    .get(&puoid)
                    .copied()
                    .ok_or(DeviceError::Conflict(None))?;
                let info = match self.transport.get_object_info(handle) {
                    Ok(info) => info,
                    Err(DeviceError::NotFound) => return Err(DeviceError::Conflict(None)),
                    Err(err) => return Err(err),
                };
                let found = self.signature_of_handle(handle, info.size)?;
                if found != old.signature {
                    return Err(DeviceError::Conflict(Some(found)));
                }
                Some((puoid, handle, old))
            }
            None => None,
        };

        // Empty uploads carry no data chunks, so verify EOF and the empty
        // BLAKE3 digest once up front before touching USB. Non-empty uploads
        // stream chunk by chunk in O(1) memory and verify length + digest
        // before releasing the final chunk.
        if expected_bytes == 0 {
            probe_eof(put.reader, progress)?;
            if Digest(*blake3::hash(&[]).as_bytes()) != put.expected.digest {
                return Err(DeviceError::DigestMismatch);
            }
        }
        // Recheck cancellation after replacement signature / EOF probes so a
        // cancel arriving during preflight never triggers `delete_first`.
        if progress.cancelled() {
            return Err(DeviceError::Cancelled);
        }

        // From this point on, device mutation begins. Never return the three
        // pre-publish-guaranteed variants (`NotAuthorized`, `NoSpace`,
        // `Unsupported`) so crash recovery always inspects the device.
        let mutate = (|| -> Result<Object> {
            // If space requires deleting the replaced object first, delete it
            // now (its signature was already verified above). Defer artist GC
            // until after the replacement links so a shared artist stays warm.
            if let Some((old_puoid, old_handle, old)) = replaced
                && old.delete_first
            {
                self.delete_already_verified_handle(authority.root, old_puoid, old_handle)?;
            }

            let track_artist_handle = match put.metadata {
                Some(meta) => {
                    self.resolve_or_create_artist(authority.root, meta.artist.as_deref())?
                }
                None => None,
            };

            // Create the new MP3 object via SendObjectPropList + SendObject.
            let mut opl = PropListBuilder::new();
            opl.push_str(0, PROP_OBJECT_FILE_NAME, put.path.as_str());
            opl.push_u16(0, PROP_META_GENRE, 0x0001);
            if let Some(meta) = put.metadata {
                self.append_track_props(&mut opl, 0, meta, track_artist_handle, true, false);
            }
            let size_hi = (expected_bytes >> 32) as u32;
            let size_lo = expected_bytes as u32;
            let created = (|| -> Result<u32> {
                let (code, params) = self.transport.execute_with_send(
                    OP_SEND_OBJECT_PROP_LIST,
                    &[self.storage_id, 0, u32::from(FMT_MP3), size_hi, size_lo],
                    &opl.finish(),
                )?;
                check_response(code, "SendObjectPropList(MP3)")?;
                let new_handle =
                    validate_object_handle(params.get(2).copied().ok_or_else(|| {
                        DeviceError::Io(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "SendObjectPropList(MP3) returned no object handle",
                        ))
                    })?)?;
                if self.is_known_handle(new_handle) {
                    return Err(DeviceError::Io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "SendObjectPropList(MP3) returned an already-known object handle",
                    )));
                }
                Ok(new_handle)
            })();
            let new_handle = match created {
                Ok(h) => h,
                Err(err) => {
                    self.gc_unused_managed_artists(authority.root);
                    return Err(err);
                }
            };

            let send_res = if expected_bytes == 0 {
                if progress.cancelled() {
                    Err(DeviceError::Cancelled)
                } else {
                    // EOF and empty digest were already verified in preflight;
                    // finish the zero-length SendObject without reading the source again.
                    self.transport.send_object_bytes(&[]).map(|()| {
                        progress.written(0);
                    })
                }
            } else {
                self.transport.send_object_stream(
                    put.reader,
                    expected_bytes,
                    put.expected.digest,
                    progress,
                )
            };
            if let Err(err) = send_res {
                self.rollback_new_handle(authority.root, new_handle);
                return Err(err);
            }

            // Verify readback PUOID, size, and sampled signature, and link the
            // 0xBA03 album + 0xDC86 cover art INSIDE put() so a committed
            // baseline is always complete on the device.
            let verified = (|| -> Result<(u128, String, u64)> {
                let raw_puoid = self
                    .transport
                    .get_object_prop_value(new_handle, PROP_PUOID)?;
                let puoid = parse_u128_prop(&raw_puoid)?;
                let info = self.transport.get_object_info(new_handle)?;
                if info.size != expected_bytes {
                    return Err(DeviceError::DigestMismatch);
                }
                let found_sig = self.signature_of_handle(new_handle, info.size)?;
                if found_sig != put.expected.signature {
                    return Err(DeviceError::DigestMismatch);
                }
                if let Some(meta) = put.metadata {
                    if let Some(carry) = meta.carry {
                        self.verify_carried_usage(new_handle, carry)?;
                    }
                    self.sync_album_for_track(
                        authority.root,
                        authority.reserve_bytes,
                        new_handle,
                        meta,
                    )?;
                }
                Ok((puoid, info.filename, info.size))
            })();

            let (puoid, filename, size) = match verified {
                Ok(ok) => ok,
                Err(err) => {
                    self.rollback_new_handle(authority.root, new_handle);
                    return Err(err);
                }
            };

            self.by_puoid.insert(puoid, new_handle);

            // Now that the new object and its album link are verified on the
            // device, remove the replaced object if we did not delete it first.
            // Any newly unreferenced managed artists are collected in `flush()` /
            // `close()`.
            if let Some((old_puoid, old_handle, old)) = replaced
                && !old.delete_first
            {
                self.delete_verified_handle(authority.root, old_puoid, old_handle, old.signature)?;
            }

            Ok(Object {
                key: ObjectKey::Persistent(puoid),
                path: filename,
                bytes: size,
                modified_ms: None,
            })
        })();

        mutate.map_err(post_mutation_error)
    }

    fn delete(
        &mut self,
        authority: &Authority,
        key: &ObjectKey,
        signature: Signature,
    ) -> Result<()> {
        self.authorised(authority)?;
        self.ensure_albums_loaded(authority.root)?;
        self.ensure_artists_loaded(authority.root)?;
        let (puoid, handle) = match self.handle_for(key) {
            Ok(found) => found,
            Err(DeviceError::NotFound) => return Err(DeviceError::Conflict(None)),
            Err(err) => return Err(err),
        };
        self.delete_verified_handle(authority.root, puoid, handle, signature)
    }

    fn write_marker(&mut self, authority: &Authority, marker: Marker, text: &str) -> Result<()> {
        self.stands_on(authority)?;
        let parsed = RootMarker::parse(text).map_err(|_| DeviceError::NotAuthorized)?;
        if parsed.root != authority.root || parsed.epoch != authority.epoch {
            return Err(DeviceError::NotAuthorized);
        }
        match marker {
            Marker::Root => {
                let bytes = text.as_bytes();
                if bytes.len() as u64 > MAX_MARKER_BYTES {
                    return Err(DeviceError::NoSpace);
                }
                let len32 = u32::try_from(bytes.len()).map_err(|_| DeviceError::NoSpace)?;
                let old_handles = self.marker_handles()?;
                // Write new marker object first, verify readback, then delete old copies.
                let new_handle = validate_object_handle(self.transport.send_object_info(
                    self.storage_id,
                    0,
                    FMT_UNDEFINED,
                    len32,
                    ROOT_MARKER_FILENAME,
                )?)?;
                if let Err(err) = self.transport.send_object_bytes(bytes) {
                    let _ = self.delete_object_checked(new_handle);
                    return Err(err);
                }
                let readback = match self.transport.get_object(new_handle) {
                    Ok(readback) => readback,
                    Err(err) => {
                        let _ = self.delete_object_checked(new_handle);
                        return Err(err);
                    }
                };
                if readback != bytes {
                    let _ = self.delete_object_checked(new_handle);
                    return Err(DeviceError::DigestMismatch);
                }
                for (old, _) in old_handles {
                    if old != new_handle {
                        match self.delete_object_checked(old) {
                            Ok(()) | Err(DeviceError::NotFound) => {}
                            Err(err) => return Err(err),
                        }
                    }
                }
                Ok(())
            }
        }
    }

    fn remove_marker(&mut self, authority: &Authority, marker: Marker) -> Result<()> {
        self.stands_on(authority)?;
        match marker {
            Marker::Root => {
                let handles = self.marker_handles()?;
                if handles.is_empty() {
                    return Ok(());
                }
                let mut best_valid: Option<((u64, bool, u32), RootMarker)> = None;
                let mut owned_handles: Vec<u32> = Vec::new();
                for (handle, size) in handles {
                    if size > MAX_MARKER_BYTES {
                        continue;
                    }
                    let bytes = match self.transport.get_object(handle) {
                        Ok(bytes) => bytes,
                        Err(DeviceError::NotFound) => continue,
                        Err(err) => return Err(err),
                    };
                    if bytes.len() as u64 > MAX_MARKER_BYTES {
                        continue;
                    }
                    let Ok(text) = String::from_utf8(bytes) else {
                        continue;
                    };
                    let Ok(parsed) = RootMarker::parse(&text) else {
                        continue;
                    };
                    let rank = (parsed.epoch, parsed.run.is_some(), handle);
                    if best_valid
                        .as_ref()
                        .is_none_or(|(best_rank, _)| rank > *best_rank)
                    {
                        best_valid = Some((rank, parsed));
                    }
                    if parsed.root == authority.root && parsed.epoch <= authority.epoch {
                        owned_handles.push(handle);
                    }
                }
                let Some((_, current)) = best_valid else {
                    return Err(DeviceError::NotAuthorized);
                };
                if current.root != authority.root || current.epoch != authority.epoch {
                    return Err(DeviceError::NotAuthorized);
                }
                for handle in owned_handles {
                    match self.delete_object_checked(handle) {
                        Ok(()) | Err(DeviceError::NotFound) => {}
                        Err(err) => return Err(err),
                    }
                }
                Ok(())
            }
        }
    }

    /// Zune MTPZ writes do not use host staging files; interrupted uploads are
    /// either rolled back on error or settled via `inventory()` on reconnect.
    fn clear_partial(&mut self, authority: &Authority) -> Result<()> {
        self.authorised(authority)
    }

    fn flush(&mut self) -> Result<()> {
        if let Some(root) = self.artist_gc_dirty.take() {
            self.gc_unused_managed_artists(root);
        }
        Ok(())
    }

    fn close(mut self: Box<Self>, _how: Close) -> Result<()> {
        if let Some(root) = self.artist_gc_dirty.take() {
            self.gc_unused_managed_artists(root);
        }
        self.closed = true;
        mtpz::end_handshake(self.transport.as_mut());
        self.transport.close()
    }

    fn object_db(&mut self) -> Option<&mut dyn ObjectDbStorage> {
        Some(self)
    }

    fn play_counters(&mut self) -> Option<&mut dyn PlayCounterSource> {
        Some(self)
    }
}

impl ObjectDbStorage for ZuneSession {
    fn retag(
        &mut self,
        authority: &Authority,
        key: &ObjectKey,
        signature: Signature,
        metadata: &TrackMetadata,
    ) -> Result<()> {
        self.authorised(authority)?;
        let (_, handle) = match self.handle_for(key) {
            Ok(found) => found,
            Err(DeviceError::NotFound) => return Err(DeviceError::Conflict(None)),
            Err(err) => return Err(err),
        };
        let info = match self.transport.get_object_info(handle) {
            Ok(info) => info,
            Err(DeviceError::NotFound) => return Err(DeviceError::Conflict(None)),
            Err(err) => return Err(err),
        };
        let found = self.signature_of_handle(handle, info.size)?;
        if found != signature {
            return Err(DeviceError::Conflict(Some(found)));
        }
        self.ensure_albums_loaded(authority.root)?;
        self.ensure_artists_loaded(authority.root)?;
        self.check_write_budget(authority, 0, Some(metadata), None, false, Some(handle))?;
        // Device mutation begins here: mark artist GC dirty and never return
        // pre-publish error variants once mutation has started.
        if self.supports_abstract_artist {
            self.artist_gc_dirty = Some(authority.root);
        }
        let mutate = (|| -> Result<()> {
            let track_artist_handle =
                self.resolve_or_create_artist(authority.root, metadata.artist.as_deref())?;
            let mut opl = PropListBuilder::new();
            self.append_track_props(&mut opl, handle, metadata, track_artist_handle, false, true);
            let (code, _) =
                self.transport
                    .execute_with_send(OP_SET_OBJECT_PROP_LIST, &[], &opl.finish())?;
            check_response(code, "SetObjectPropList(MP3)")?;
            self.sync_album_for_track(authority.root, authority.reserve_bytes, handle, metadata)?;
            Ok(())
        })();
        mutate.map_err(post_mutation_error)
    }
}

impl PlayCounterSource for ZuneSession {
    fn read_usage(&mut self) -> Result<Vec<ObjectUsage>> {
        self.ensure_handles_loaded()?;
        if self.by_puoid.is_empty() {
            return Ok(Vec::new());
        }
        let mut counts: HashMap<u32, u32> = HashMap::new();
        for entry in self.bulk_prop_list(FMT_MP3, PROP_USE_COUNT)? {
            if entry.prop == PROP_USE_COUNT
                && let PropValue::U32(count) = entry.value
            {
                counts.insert(entry.handle, count);
            }
        }
        let mut ratings: HashMap<u32, u16> = HashMap::new();
        for entry in self.bulk_prop_list(FMT_MP3, PROP_RATING)? {
            if entry.prop == PROP_RATING
                && let PropValue::U16(rating) = entry.value
            {
                ratings.insert(entry.handle, rating);
            }
        }
        let pairs: Vec<(u128, u32)> = self.by_puoid.iter().map(|(&p, &h)| (p, h)).collect();
        let mut usage = Vec::with_capacity(pairs.len());
        for (puoid, handle) in pairs {
            let play_count = match counts.get(&handle).copied() {
                Some(count) => count,
                None => match self.transport.get_object_prop_value(handle, PROP_USE_COUNT) {
                    Ok(raw) => parse_u32_prop(&raw)?,
                    Err(DeviceError::NotFound) => continue,
                    Err(err) => return Err(err),
                },
            };
            let rating = match ratings.get(&handle).copied() {
                Some(rating) => rating,
                None => match self.transport.get_object_prop_value(handle, PROP_RATING) {
                    Ok(raw) => parse_u16_prop(&raw)?,
                    Err(DeviceError::NotFound) => continue,
                    Err(err) => return Err(err),
                },
            };
            usage.push(ObjectUsage {
                key: ObjectKey::Persistent(puoid),
                play_count,
                rating,
            });
        }
        usage.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(usage)
    }
}
