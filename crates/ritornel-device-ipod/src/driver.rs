use std::collections::HashMap;
use std::io::Read;
use std::sync::Arc;

use ritornel_device::mounted::{
    APPLE_DOUBLE, Eject, Family, Files, MountedSession, folded, on_disk,
};
use ritornel_device::*;

use crate::art;
use crate::catalog::{self, Track, invalid, number};
use crate::model::{self, Model};

pub(crate) const DB: &str = "iPod_Control/iTunes/iTunesDB";
const COUNTS: &str = "iPod_Control/iTunes/Play Counts";
const MAX_CONTROL: usize = 32 << 20;

pub(crate) struct Ipod(pub(crate) Option<Arc<dyn Eject>>, pub(crate) Model);

fn compatible(volume: &Volume, profile: Model) -> Result<bool> {
    let files = Files::under(&volume.root)?;
    let model = files.text("iPod_Control/Device/SysInfo", 8192)?;
    let Some(model) = model else { return Ok(false) };
    let mut codes = model
        .lines()
        .filter_map(|line| line.strip_prefix("ModelNumStr:"));
    let Some(code) = codes.next() else {
        return Ok(false);
    };
    Ok(model::identify(code.trim()) == Some(profile)
        && codes.next().is_none()
        && files.text(".rockbox/rockbox-info.txt", 1)?.is_none()
        && !files.names("iPod_Control/iTunes")?.iter().any(|name| {
            matches!(
                folded(name).as_str(),
                "ITUNESCDB" | "ITUNESSD" | "ITUNES LIBRARY.ITLP"
            )
        }))
}

impl DeviceDriver for Ipod {
    fn description(&self) -> Description {
        Description {
            family: self.1.family,
            icon: match self.1.family {
                "ipod_mini" | "ipod_mini_2" => "player.ipod_mini",
                "ipod_nano" | "ipod_nano_2" => "player.ipod_nano",
                _ => "player.ipod_video",
            },
            key_kind: ObjectKeyKind::Persistent,
            metadata_mode: MetadataMode::OutOfBand,
            plays: vec!["mp3"],
            cover_px: self.1.frames.map(|pair| pair[1].1).into_iter().collect(),
            play_source: PlaySource::Counters { heart_rating: None },
            max_path_bytes: None,
            write_bps: 5_000_000,
        }
    }

    fn recognises(&self, volume: &Volume) -> bool {
        volume.removable && compatible(volume, self.1).unwrap_or(false)
    }

    fn open(&self, volume: &Volume) -> Result<Box<dyn DeviceSession>> {
        if !self.recognises(volume) {
            return Err(DeviceError::Unsupported);
        }
        Ok(Box::new(Session {
            disk: MountedSession::open(volume, Apple(self.1), self.0.clone())?,
            model: self.1,
            files: Files::under(&volume.root)?,
            tracks: Vec::new(),
            names: HashMap::new(),
            loaded: None,
            next_id: 1,
        }))
    }
}

struct Apple(Model);

fn pending(files: &Files) -> Result<bool> {
    Ok(files.names("iPod_Control/iTunes")?.iter().any(|name| {
        let key = folded(name);
        key == "PLAY COUNTS" || key.starts_with("OTGPLAYLIST") || key.starts_with("PLAYCOUNTS")
    }))
}

impl Family for Apple {
    fn probe(&self, files: &Files) -> Result<Probe> {
        Ok(Probe {
            notes: if pending(files)? {
                vec!["ipod_pending".to_owned()]
            } else {
                Vec::new()
            },
            model: Some(self.0.name.into()),
            firmware: Some("Apple".into()),
            ..Default::default()
        })
    }
}

fn token_number(seed: Token, index: u32) -> u64 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&seed.0);
    hasher.update(&index.to_le_bytes());
    let mut bytes = [0; 8];
    bytes.copy_from_slice(hasher.finalize().as_bytes().split_at(8).0);
    u64::from_le_bytes(bytes).max(3)
}

pub(super) fn library_id(root: Token) -> u64 {
    token_number(root, 0)
}

// Persistent IDs survive a reorder and are never reused after a removal.
// Each inventory has its own random seed. The playlist uses the shorter id.
pub(super) fn identity(seed: Token, id: u32) -> (u64, String) {
    let dbid = token_number(seed, id);
    (dbid, location(id, dbid))
}

fn location(id: u32, dbid: u64) -> String {
    format!("iPod_Control/Music/F{:02}/{:08X}.mp3", id % 20, dbid as u32)
}

struct Change {
    name: String,
    previous: Option<Vec<u8>>,
    data: Vec<u8>,
}

struct Session {
    model: Model,
    disk: MountedSession<Apple>,
    files: Files,
    tracks: Vec<Track>,
    names: HashMap<ObjectKey, ObjectKey>,
    // None invalidates a session. An empty buffer stands for a missing catalog.
    loaded: Option<Vec<u8>>,
    next_id: u32,
}

fn path(name: &str) -> Result<ObjectPath> {
    ObjectPath::new(name).ok_or_else(invalid)
}

pub(super) fn expected(data: &[u8]) -> Expected {
    let digest = Digest(*blake3::hash(data).as_bytes());
    let mut sampled = digest;
    let n = SAMPLE_BYTES as usize;
    if data.len() > 2 * n {
        let mut hasher = blake3::Hasher::new();
        hasher.update(data.split_at(n).0);
        hasher.update(data.split_at(data.len() - n).1);
        sampled = Digest(*hasher.finalize().as_bytes());
    }
    Expected {
        signature: Signature {
            bytes: data.len() as u64,
            sampled,
        },
        digest,
    }
}

struct Internal;
impl Progress for Internal {
    fn cancelled(&self) -> bool {
        false
    }
    fn written(&self, _: u64) {}
}

impl Session {
    fn physical(&self, key: &ObjectKey) -> Result<ObjectKey> {
        self.names.get(key).cloned().ok_or(DeviceError::NotFound)
    }

    fn read(&self, name: &str) -> Result<Option<Vec<u8>>> {
        match self.files.read(&path(name)?, 0, MAX_CONTROL + 1) {
            Ok(data) if data.len() <= MAX_CONTROL => Ok(Some(data)),
            Ok(_) => Err(DeviceError::Unsupported),
            Err(DeviceError::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn unchanged(&self) -> Result<()> {
        let before = self.loaded.as_deref().ok_or(DeviceError::NotAuthorized)?;
        let expected = (!before.is_empty()).then_some(before);
        if self.read(DB)?.as_deref() != expected {
            return Err(DeviceError::Conflict(None));
        }
        Ok(())
    }

    // The player keeps its library ID across a new sync epoch. The marker
    // controls write authority independently of the on-disk catalog format.
    fn library(&self, auth: &Authority) -> Result<u64> {
        match self.loaded.as_deref().ok_or(DeviceError::NotAuthorized)? {
            [] => Ok(library_id(auth.root)),
            db => catalog::read64(db, 24),
        }
    }

    fn writable(&self) -> Result<()> {
        self.unchanged()?;
        if pending(&self.files)? {
            return Err(DeviceError::Busy);
        }
        Ok(())
    }

    fn publish(
        &mut self,
        auth: &Authority,
        name: &str,
        old: Option<&[u8]>,
        data: &[u8],
    ) -> Result<()> {
        if data.len() > MAX_CONTROL {
            return Err(DeviceError::Unsupported);
        }
        let p = path(name)?;
        let key = ObjectKey::Path(p.clone());
        let replaces = old.map(|bytes| Replaces {
            key: &key,
            signature: expected(bytes).signature,
            delete_first: false,
        });
        let put = Put {
            path: &p,
            expected: expected(data),
            replaces,
            reader: &mut &data[..],
            metadata: None,
        };
        self.disk.put(auth, put, &Internal)?;
        if self.read(name)?.as_deref() != Some(data) {
            return Err(DeviceError::DigestMismatch);
        }
        Ok(())
    }

    // Prepare the whole set before the first write. An interrupted append can
    // leave unused frames, but never moves a frame the current library needs.
    fn artwork(&self, dbid: u64, cover: Option<&[u8]>) -> Result<Vec<Change>> {
        let Some(cover) = cover else {
            return Ok(Vec::new());
        };
        let formats = self.model.frames.ok_or(DeviceError::Unsupported)?;
        let mut offsets = [0; 2];
        let mut updates = Vec::new();
        for ((offset, (format, _)), frame) in offsets
            .iter_mut()
            .zip(formats)
            .zip(art::encode(formats, cover)?)
        {
            let name = art::path(format);
            let previous = self.read(&name)?;
            let bytes = previous.as_deref().unwrap_or_default();
            if !bytes.len().is_multiple_of(frame.len()) {
                return Err(invalid());
            }
            if let Some(index) = bytes.chunks_exact(frame.len()).position(|b| b == frame) {
                *offset = number(index * frame.len())?;
            } else {
                *offset = number(bytes.len())?;
                let data = [bytes, &frame].concat();
                updates.push(Change {
                    name,
                    previous,
                    data,
                });
            }
        }
        let previous = self.read(art::DB)?;
        let data = art::update(
            formats,
            previous.as_deref(),
            dbid,
            number(cover.len())?,
            offsets,
        )?;
        updates.push(Change {
            name: art::DB.to_owned(),
            previous,
            data,
        });
        Ok(updates)
    }

    fn check_room(
        &mut self,
        auth: &Authority,
        audio: u64,
        art: &[Change],
        db: &[u8],
    ) -> Result<()> {
        let room = self.disk.storage()?;
        let mut needed = on_disk(audio, room.cluster_bytes).saturating_add(auth.reserve_bytes);
        for file in art.iter().map(|f| f.data.as_slice()).chain([db]) {
            if file.len() > MAX_CONTROL {
                return Err(DeviceError::Unsupported);
            }
            needed = needed.saturating_add(on_disk(file.len() as u64, room.cluster_bytes));
        }
        if needed > room.free_bytes {
            return Err(DeviceError::NoSpace);
        }
        Ok(())
    }

    fn commit(
        &mut self,
        auth: &Authority,
        tracks: Vec<Track>,
        data: Vec<u8>,
        updates: Vec<Change>,
    ) -> Result<()> {
        for change in updates {
            self.publish(auth, &change.name, change.previous.as_deref(), &change.data)?;
        }
        self.writable()?;
        let old = self.loaded.take().ok_or(DeviceError::NotAuthorized)?;
        self.publish(auth, DB, (!old.is_empty()).then_some(old.as_slice()), &data)?;
        self.loaded = Some(data);
        self.tracks = tracks;
        Ok(())
    }

    fn verified(&mut self, key: &ObjectKey, signature: Signature) -> Result<ObjectKey> {
        let old = self.physical(key)?;
        let actual = self.disk.signature(&old)?;
        if actual != signature {
            return Err(DeviceError::Conflict(Some(actual)));
        }
        Ok(old)
    }

    fn add(
        &mut self,
        auth: &Authority,
        put: Put<'_>,
        rate: u32,
        progress: &dyn Progress,
    ) -> Result<Object> {
        let meta = put.metadata.ok_or(DeviceError::Unsupported)?;
        let size = put
            .expected
            .signature
            .bytes
            .try_into()
            .map_err(|_| invalid())?;
        let id = self.next_id;
        let (dbid, name) = identity(auth.inventory, id);
        let track = Track::mp3(id, dbid, path(&name)?, meta, size, rate)?;
        let key = track.key();
        if self.names.contains_key(&key) {
            return Err(DeviceError::Conflict(None));
        }
        let mut tracks = self.tracks.clone();
        let old = if let Some(old) = put.replaces {
            let physical = self.verified(old.key, old.signature)?;
            tracks.retain(|t| t.key() != *old.key);
            Some((old, physical))
        } else {
            None
        };
        let dest = track.path.clone();
        tracks.push(track);
        let db = catalog::music(&tracks, self.library(auth)?)?;
        let art = self.artwork(dbid, meta.cover_jpeg.as_deref())?;
        // The first audio file must never appear on a disk with no catalog.
        // On a cut the empty database can be reopened and retried just like
        // any other interrupted append. Unindexed files are never adopted.
        let first = self.loaded.as_deref() == Some(&[]);
        let mut room = *auth;
        let empty = if first {
            let bytes = catalog::music(&[], self.library(auth)?)?;
            let clusters = self.disk.storage()?.cluster_bytes;
            room.reserve_bytes = room
                .reserve_bytes
                .saturating_add(on_disk(bytes.len() as u64, clusters));
            Some(bytes)
        } else {
            None
        };
        self.check_room(&room, put.expected.signature.bytes, &art, &db)?;
        if let Some(empty) = empty {
            self.writable()?;
            self.publish(auth, DB, None, &empty)?;
            self.loaded = Some(empty);
        }
        self.next_id = id.checked_add(1).ok_or_else(invalid)?;
        // Keep the old audio until both the new file and the catalog are
        // verified. Refuse low-space replacements instead of deleting first.
        let mut object = self.disk.put(
            auth,
            Put {
                path: &dest,
                reader: &mut *put.reader,
                metadata: None,
                replaces: None,
                expected: put.expected,
            },
            progress,
        )?;
        // A stop after publishing the audio still finishes its catalog entry.
        if let Err(error) = self.commit(auth, tracks, db, art) {
            self.loaded = None;
            return Err(error);
        }
        self.names.insert(key.clone(), object.key);
        object.key = key;
        if let Some((old, physical)) = old {
            self.names.remove(old.key);
            self.disk.delete(auth, &physical, old.signature)?;
        }
        Ok(object)
    }
}

impl ObjectDbStorage for Session {
    fn retag(
        &mut self,
        auth: &Authority,
        key: &ObjectKey,
        signature: Signature,
        meta: &TrackMetadata,
    ) -> Result<()> {
        self.writable()?;
        self.verified(key, signature)?;
        let mut tracks = self.tracks.clone();
        let old = tracks
            .iter_mut()
            .find(|t| t.key() == *key)
            .ok_or(DeviceError::NotFound)?;
        let rate = catalog::read32(&old.raw, 60)? >> 16;
        let size = catalog::read32(&old.raw, 36)?;
        let mut meta = meta.clone();
        meta.duration_ms = Some(catalog::read32(&old.raw, 40)?);
        meta.carry = Some(CarryUsage {
            play_count: catalog::read32(&old.raw, 80)?,
            rating: u16::from(*old.raw.get(31).ok_or_else(invalid)?),
        });
        let updates = self.artwork(old.dbid, meta.cover_jpeg.as_deref())?;
        *old = Track::mp3(old.id, old.dbid, old.path.clone(), &meta, size, rate)?;
        let db = catalog::music(&tracks, self.library(auth)?)?;
        self.check_room(auth, 0, &updates, &db)?;
        self.commit(auth, tracks, db, updates)
    }
}

/// Skip the hub's ID3 tag, then read the first MPEG Layer III frame.
fn sample_rate(data: &[u8]) -> Option<u32> {
    let mut start = 0;
    if data.starts_with(b"ID3") {
        let size = data.get(6..10)?;
        if size.iter().any(|&b| b > 127) {
            return None;
        }
        start = 10 + size.iter().fold(0usize, |n, &b| (n << 7) | usize::from(b));
    }
    let frames = data.get(start..)?;
    let skipped = frames.iter().position(|&byte| byte != 0)?;
    let [first, second, third, _] = frames.get(skipped..skipped + 4)? else {
        return None;
    };
    if *first != 255 || second & 0xe6 != 0xe2 || third >> 4 == 15 {
        return None;
    }
    let divisor = match (second >> 3) & 3 {
        3 => 1, // MPEG-1
        2 => 2, // MPEG-2
        0 => 4, // MPEG-2.5
        _ => return None,
    };
    let rate = [44100, 48000, 32000].get(usize::from((third >> 2) & 3))?;
    Some(rate / divisor)
}

impl PlayCounterSource for Session {
    fn read_usage(&mut self) -> Result<Vec<ObjectUsage>> {
        self.unchanged()?;
        let counts = self.read(COUNTS)?;
        let result = catalog::usage(&self.tracks, counts.as_deref())?;
        self.unchanged()?;
        Ok(result)
    }
}

impl DeviceSession for Session {
    fn probe(&mut self) -> Result<Probe> {
        self.disk.probe()
    }
    fn inventory(
        &mut self,
        scope: &InventoryScope,
        cursor: Option<u64>,
        stop: &dyn Fn() -> bool,
    ) -> Result<InventoryPage> {
        if cursor.is_some() {
            return Err(invalid());
        }
        self.loaded = None;
        self.names.clear();
        let before = self.read(DB)?;
        self.tracks = if let Some(db) = &before {
            // Forget removes the marker and leaves all the music. Recognise
            // only our complete two-section layout, including our master
            // playlist and per-track paths. Without the marker the hub must
            // explicitly begin a new epoch; old objects then remain unmanaged.
            let library = catalog::read64(db, 24)?;
            let tracks = catalog::tracks(db)?;
            if library < 3 || catalog::music(&tracks, library)? != *db {
                return Err(DeviceError::Unsupported);
            }
            tracks
        } else {
            Vec::new()
        };
        let inside = InventoryScope {
            inventory: scope.inventory,
            music_root: Some(path("iPod_Control")?),
        };
        let mut files = HashMap::new();
        let mut next = None;
        loop {
            let page = self.disk.inventory(&inside, next, stop)?;
            for obj in page.objects {
                // FAT preserves the original spelling of existing directories.
                // Never pick between aliases of one catalog path.
                if files.insert(folded(&obj.path), obj).is_some() {
                    return Err(DeviceError::Conflict(None));
                }
            }
            next = page.next;
            if next.is_none() {
                break;
            }
        }
        let mut objects = Vec::new();
        self.next_id = 1;
        for track in &self.tracks {
            if track.id < self.next_id || track.path.as_str() != location(track.id, track.dbid) {
                return Err(invalid());
            }
            self.next_id = track.id.checked_add(1).ok_or_else(invalid)?;
            let mut object = files
                .remove(&folded(track.path.as_str()))
                .ok_or_else(invalid)?;
            self.names.insert(track.key(), object.key.clone());
            object.key = track.key();
            objects.push(object);
        }
        // A catalog missing from a non-empty player is not a blank player.
        // Unindexed files left beside our own catalog are never reclaimed.
        if before.is_none() {
            for (name, object) in files {
                if !name.starts_with("IPOD_CONTROL/MUSIC/")
                    && !name.starts_with("IPOD_CONTROL/ARTWORK/")
                {
                    continue;
                }
                // On FAT, macOS can leave metadata beside even an empty Fxx
                // directory. Recognise its signature and leave the file alone.
                if name
                    .rsplit('/')
                    .next()
                    .is_some_and(|part| part.starts_with("._"))
                    && self.disk.read_range(&object.key, 0, APPLE_DOUBLE.len())? == APPLE_DOUBLE
                {
                    continue;
                }
                return Err(DeviceError::Conflict(None));
            }
        }
        self.loaded = Some(before.unwrap_or_default());
        self.unchanged()?;
        Ok(InventoryPage {
            objects,
            next: None,
        })
    }

    fn stat(&mut self, keys: &[ObjectKey]) -> Result<Vec<Option<Object>>> {
        keys.iter()
            .map(|key| {
                let Some(physical) = self.names.get(key) else {
                    return Ok(None);
                };
                let found = self
                    .disk
                    .stat(std::slice::from_ref(physical))?
                    .pop()
                    .flatten();
                Ok(found.map(|obj| Object {
                    key: key.clone(),
                    ..obj
                }))
            })
            .collect()
    }
    fn read_range(&mut self, key: &ObjectKey, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.disk.read_range(&self.physical(key)?, offset, len)
    }
    fn signature(&mut self, key: &ObjectKey) -> Result<Signature> {
        self.disk.signature(&self.physical(key)?)
    }
    fn whole(&mut self, key: &ObjectKey) -> Result<Expected> {
        self.disk.whole(&self.physical(key)?)
    }
    fn storage(&mut self) -> Result<Storage> {
        self.disk.storage()
    }
    fn read_marker(&mut self, marker: Marker) -> Result<Option<String>> {
        self.disk.read_marker(marker)
    }
    fn put(&mut self, auth: &Authority, put: Put<'_>, progress: &dyn Progress) -> Result<Object> {
        self.writable()?;
        // Inspect before publishing. Replay the prefix so the mounted writer
        // hashes and copies the exact stream the hub prepared.
        let mut prefix = Vec::new();
        (&mut *put.reader).take(64 << 10).read_to_end(&mut prefix)?;
        let rate = sample_rate(&prefix).ok_or(DeviceError::Unsupported)?;
        let mut reader = prefix.as_slice().chain(put.reader);
        let replay = Put {
            reader: &mut reader,
            ..put
        };
        self.add(auth, replay, rate, progress)
    }
    fn object_db(&mut self) -> Option<&mut dyn ObjectDbStorage> {
        Some(self)
    }
    fn delete(&mut self, auth: &Authority, key: &ObjectKey, signature: Signature) -> Result<()> {
        self.writable()?;
        let old = self.verified(key, signature)?;
        let mut tracks = self.tracks.clone();
        tracks.retain(|t| t.key() != *key);
        let db = catalog::music(&tracks, self.library(auth)?)?;
        self.check_room(auth, 0, &[], &db)?;
        self.commit(auth, tracks, db, Vec::new())?;
        self.names.remove(key);
        self.disk.delete(auth, &old, signature)
    }
    fn write_marker(&mut self, auth: &Authority, marker: Marker, text: &str) -> Result<()> {
        self.writable()?;
        let next = RootMarker::parse(text).map_err(|_| DeviceError::NotAuthorized)?;
        // Only adoption (no finished run) may change a binding. A finish
        // must still own the exact target, root and epoch it began with.
        if next.run.is_some() {
            let current = self
                .disk
                .read_marker(marker)?
                .and_then(|m| RootMarker::parse(&m).ok())
                .ok_or(DeviceError::NotAuthorized)?;
            if (current.target, current.root, current.epoch) != (next.target, next.root, next.epoch)
            {
                return Err(DeviceError::NotAuthorized);
            }
        }
        self.disk.write_marker(auth, marker, text)
    }
    fn remove_marker(&mut self, auth: &Authority, marker: Marker) -> Result<()> {
        self.disk.remove_marker(auth, marker)
    }
    fn clear_partial(&mut self, auth: &Authority) -> Result<()> {
        self.disk.clear_partial(auth)
    }
    fn flush(&mut self) -> Result<()> {
        self.disk.flush()
    }
    fn close(self: Box<Self>, how: Close) -> Result<()> {
        Box::new(self.disk).close(how)
    }
    fn play_counters(&mut self) -> Option<&mut dyn PlayCounterSource> {
        Some(self)
    }
}
